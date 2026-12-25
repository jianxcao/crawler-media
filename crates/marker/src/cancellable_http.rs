//! Deadline- and cancellation-aware HTTP transport for `ureq`.
//!
//! Performs cancellable DNS resolution, non-blocking TCP connection setup, and
//! short read/write poll slices so an active HTTP request (DNS, TCP connect,
//! headers, or streaming body, plain HTTP or HTTPS via Rustls) observes
//! `WorkControl::cancel()` and `deadline_at` promptly and closes its socket
//! synchronously before the caller releases any `MediaReadPermit`.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};
#[cfg(unix)]
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use ureq::Agent;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, LazyBuffers, NextTimeout, RustlsConnector, Transport,
};

use crate::cancellable_dns::CancellableResolver;

pub(crate) const CANCEL_POLL_SLICE: Duration = Duration::from_millis(20);

/// Test-only handle that models an in-progress OS TCP handshake backed by a real pipe fd.
#[cfg(unix)]
pub struct PendingTcpHandshake {
    read_fd: RawFd,
    on_close: Option<Box<dyn FnOnce() + Send>>,
}

#[cfg(unix)]
impl PendingTcpHandshake {
    /// Create a connected pipe pair: the connector waits on `read_fd` until either
    /// the test writes a byte to the returned release pipe or the connector closes `read_fd`.
    pub fn new(on_close: impl FnOnce() + Send + 'static) -> (Self, PendingTcpHandshakeRelease) {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` points to a valid 2-element `c_int` array for `pipe`.
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert_eq!(rc, 0, "pipe failed: {}", io::Error::last_os_error());
        (
            Self {
                read_fd: fds[0],
                on_close: Some(Box::new(on_close)),
            },
            PendingTcpHandshakeRelease { write_fd: fds[1] },
        )
    }
}

#[cfg(unix)]
impl Drop for PendingTcpHandshake {
    fn drop(&mut self) {
        if self.read_fd >= 0 {
            // SAFETY: `read_fd` is owned exclusively by `PendingTcpHandshake` and closed once.
            unsafe {
                libc::close(self.read_fd);
            }
            self.read_fd = -1;
        }
        if let Some(cb) = self.on_close.take() {
            cb();
        }
    }
}

#[cfg(unix)]
pub struct PendingTcpHandshakeRelease {
    write_fd: RawFd,
}

#[cfg(unix)]
impl PendingTcpHandshakeRelease {
    pub fn release(&mut self) {
        if self.write_fd >= 0 {
            let byte = [1u8; 1];
            // SAFETY: `write_fd` is a valid pipe write fd owned by this guard.
            let _ = unsafe { libc::write(self.write_fd, byte.as_ptr().cast(), 1) };
            // SAFETY: `write_fd` is closed once on release/drop.
            unsafe {
                libc::close(self.write_fd);
            }
            self.write_fd = -1;
        }
    }
}

#[cfg(unix)]
impl Drop for PendingTcpHandshakeRelease {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(unix)]
pub type TcpConnectHook = Arc<dyn Fn(SocketAddr) -> Option<PendingTcpHandshake> + Send + Sync>;

#[cfg(unix)]
static TCP_CONNECT_TEST_HOOK: RwLock<Option<TcpConnectHook>> = RwLock::new(None);

#[cfg(unix)]
pub fn set_tcp_connect_hook_for_test(hook: Option<TcpConnectHook>) {
    *TCP_CONNECT_TEST_HOOK
        .write()
        .unwrap_or_else(|e| e.into_inner()) = hook;
}

#[cfg(unix)]
fn take_pending_handshake_for_test(addr: SocketAddr) -> Option<PendingTcpHandshake> {
    let hook = TCP_CONNECT_TEST_HOOK
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()?;
    hook(addr)
}

pub(crate) fn build_cancellable_agent(
    deadline_at: Instant,
    control: crate::WorkControl,
    max_redirects: u32,
) -> Agent {
    let rem = deadline_at
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let config = ureq::config::Config::builder()
        .proxy(None)
        .max_redirects(max_redirects)
        .max_idle_connections(0)
        .max_idle_connections_per_host(0)
        .http_status_as_error(false)
        .timeout_global(Some(rem))
        .build();
    let connector = CancellableTcpConnector {
        deadline_at,
        control: control.clone(),
    }
    .chain(RustlsConnector::default());
    let resolver = CancellableResolver::new(deadline_at, control);
    Agent::with_parts(config, connector, resolver)
}

#[derive(Debug)]
struct CancellableTcpConnector {
    deadline_at: Instant,
    control: crate::WorkControl,
}

#[derive(Debug)]
struct CancellableTcpTransport {
    stream: TcpStream,
    buffers: LazyBuffers,
    deadline_at: Instant,
    control: crate::WorkControl,
    timeout_read: Option<Duration>,
    timeout_write: Option<Duration>,
}

enum ConnectAttemptError {
    Cancelled,
    Timeout,
    Io(io::Error),
}

pub(crate) fn cancelled_err() -> ureq::Error {
    ureq::Error::Io(io::Error::other("capture cancelled"))
}

pub(crate) fn effective_remaining(
    deadline_at: Instant,
    control: &crate::WorkControl,
    timeout: NextTimeout,
) -> Result<Duration, ureq::Error> {
    if control.is_cancelled() {
        return Err(cancelled_err());
    }
    if !timeout.after.is_not_happening() && timeout.after.is_zero() {
        return Err(ureq::Error::Timeout(timeout.reason));
    }
    let now = Instant::now();
    if now >= deadline_at {
        return Err(ureq::Error::Timeout(timeout.reason));
    }
    let mut rem = deadline_at
        .saturating_duration_since(now)
        .max(Duration::from_nanos(1));
    if !timeout.after.is_not_happening() {
        rem = rem.min(*timeout.after);
    }
    Ok(rem)
}

fn set_socket_timeout(
    next: Duration,
    prev: &mut Option<Duration>,
    stream: &TcpStream,
    setter: fn(&TcpStream, Option<Duration>) -> io::Result<()>,
) -> io::Result<()> {
    if *prev != Some(next) {
        if let Err(err) = setter(stream, Some(next))
            && err.kind() != io::ErrorKind::InvalidInput
        {
            return Err(err);
        }
        *prev = Some(next);
    }
    Ok(())
}

#[cfg(unix)]
struct OwnedSocketFd(RawFd);

#[cfg(unix)]
impl OwnedSocketFd {
    fn new(fd: RawFd) -> io::Result<Self> {
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(fd))
        }
    }

    fn as_raw_fd(&self) -> RawFd {
        self.0
    }

    fn into_raw_fd(mut self) -> RawFd {
        let fd = self.0;
        self.0 = -1;
        fd
    }
}

#[cfg(unix)]
impl Drop for OwnedSocketFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an exclusively-owned socket descriptor that has not been transferred.
            unsafe {
                libc::close(self.0);
            }
            self.0 = -1;
        }
    }
}

#[cfg(unix)]
fn set_cloexec_and_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a valid open socket descriptor.
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if fd_flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is valid and `fd_flags | FD_CLOEXEC` is a valid descriptor flag mask.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    set_nonblocking(fd, true)
}

#[cfg(unix)]
fn set_nonblocking(fd: RawFd, nonblocking: bool) -> io::Result<()> {
    // SAFETY: `fd` is a valid open socket descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let next = if nonblocking {
        flags | libc::O_NONBLOCK
    } else {
        flags & !libc::O_NONBLOCK
    };
    // SAFETY: `fd` is valid and `next` updates only `O_NONBLOCK`.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, next) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn start_nonblocking_connect(fd: RawFd, addr: &SocketAddr) -> io::Result<bool> {
    let rc = match addr {
        SocketAddr::V4(v4) => {
            // SAFETY: `sockaddr_in` is a C POD struct where all-zero is a valid initial representation.
            let mut raw: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "ios",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            ))]
            {
                raw.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            raw.sin_family = libc::AF_INET as libc::sa_family_t;
            raw.sin_port = v4.port().to_be();
            raw.sin_addr = libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.ip().octets()),
            };
            // SAFETY: `fd` is a valid AF_INET socket and `raw` is a properly initialized `sockaddr_in`.
            unsafe {
                libc::connect(
                    fd,
                    (&raw as *const libc::sockaddr_in).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            // SAFETY: `sockaddr_in6` is a C POD struct where all-zero is a valid initial representation.
            let mut raw: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            #[cfg(any(
                target_os = "macos",
                target_os = "freebsd",
                target_os = "ios",
                target_os = "openbsd",
                target_os = "netbsd",
                target_os = "dragonfly"
            ))]
            {
                raw.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
            }
            raw.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            raw.sin6_port = v6.port().to_be();
            raw.sin6_flowinfo = v6.flowinfo();
            raw.sin6_addr = libc::in6_addr {
                s6_addr: v6.ip().octets(),
            };
            raw.sin6_scope_id = v6.scope_id();
            // SAFETY: `fd` is a valid AF_INET6 socket and `raw` is a properly initialized `sockaddr_in6`.
            unsafe {
                libc::connect(
                    fd,
                    (&raw as *const libc::sockaddr_in6).cast::<libc::sockaddr>(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EINPROGRESS) || err.kind() == io::ErrorKind::Interrupted {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(unix)]
fn wait_fd_ready(
    fd: RawFd,
    events: libc::c_short,
    deadline_at: Instant,
    control: &crate::WorkControl,
    timeout: NextTimeout,
) -> Result<(), ConnectAttemptError> {
    loop {
        let rem = match effective_remaining(deadline_at, control, timeout) {
            Ok(rem) => rem,
            Err(ureq::Error::Timeout(_)) => return Err(ConnectAttemptError::Timeout),
            Err(_) => return Err(ConnectAttemptError::Cancelled),
        };
        let slice = rem.min(CANCEL_POLL_SLICE);
        let poll_ms = i32::try_from(slice.as_millis().max(1)).unwrap_or(i32::MAX);
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: `pfd` points to a valid `pollfd` struct for the duration of `poll`.
        let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(ConnectAttemptError::Io(err));
        }
        if rc > 0 {
            return Ok(());
        }
    }
}

#[cfg(unix)]
fn socket_so_error(fd: RawFd) -> io::Result<i32> {
    let mut err_val: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `err_val` and `len` are valid writable pointers matching `SOL_SOCKET`/`SO_ERROR`.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut err_val as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(err_val)
    }
}

#[cfg(unix)]
fn connect_tcp_cancellable(
    addr: &SocketAddr,
    deadline_at: Instant,
    control: &crate::WorkControl,
    timeout: NextTimeout,
) -> Result<TcpStream, ConnectAttemptError> {
    if let Some(pending) = take_pending_handshake_for_test(*addr) {
        wait_fd_ready(pending.read_fd, libc::POLLIN, deadline_at, control, timeout)?;
        drop(pending);
        return Err(ConnectAttemptError::Io(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "simulated handshake did not establish stream",
        )));
    }
    let domain = match addr {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    // SAFETY: `socket()` is invoked with valid POSIX domain/type/protocol constants.
    let owned = OwnedSocketFd::new(unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) })
        .map_err(ConnectAttemptError::Io)?;
    set_cloexec_and_nonblocking(owned.as_raw_fd()).map_err(ConnectAttemptError::Io)?;
    let connected_now =
        start_nonblocking_connect(owned.as_raw_fd(), addr).map_err(ConnectAttemptError::Io)?;
    if !connected_now {
        wait_fd_ready(
            owned.as_raw_fd(),
            libc::POLLOUT,
            deadline_at,
            control,
            timeout,
        )?;
        let so_err = socket_so_error(owned.as_raw_fd()).map_err(ConnectAttemptError::Io)?;
        if so_err != 0 {
            return Err(ConnectAttemptError::Io(io::Error::from_raw_os_error(
                so_err,
            )));
        }
    }
    if control.is_cancelled() {
        return Err(ConnectAttemptError::Cancelled);
    }
    set_nonblocking(owned.as_raw_fd(), false).map_err(ConnectAttemptError::Io)?;
    // SAFETY: `owned` holds a valid, exclusively-owned connected TCP socket fd transferred once.
    let stream = unsafe { TcpStream::from_raw_fd(owned.into_raw_fd()) };
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

#[cfg(not(unix))]
fn connect_tcp_cancellable(
    addr: &SocketAddr,
    deadline_at: Instant,
    control: &crate::WorkControl,
    timeout: NextTimeout,
) -> Result<TcpStream, ConnectAttemptError> {
    let rem = match effective_remaining(deadline_at, control, timeout) {
        Ok(rem) => rem,
        Err(ureq::Error::Timeout(_)) => return Err(ConnectAttemptError::Timeout),
        Err(_) => return Err(ConnectAttemptError::Cancelled),
    };
    let stream = TcpStream::connect_timeout(addr, rem).map_err(ConnectAttemptError::Io)?;
    if control.is_cancelled() {
        return Err(ConnectAttemptError::Cancelled);
    }
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

impl Connector for CancellableTcpConnector {
    type Out = CancellableTcpTransport;

    fn connect(
        &self,
        details: &ConnectionDetails,
        _chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let mut last_err: Option<io::Error> = None;
        for addr in details.addrs.iter() {
            let _ = effective_remaining(self.deadline_at, &self.control, details.timeout)?;
            match connect_tcp_cancellable(addr, self.deadline_at, &self.control, details.timeout) {
                Ok(stream) => {
                    let cfg = details.config;
                    let buffers =
                        LazyBuffers::new(cfg.input_buffer_size(), cfg.output_buffer_size());
                    return Ok(Some(CancellableTcpTransport {
                        stream,
                        buffers,
                        deadline_at: self.deadline_at,
                        control: self.control.clone(),
                        timeout_read: None,
                        timeout_write: None,
                    }));
                }
                Err(ConnectAttemptError::Cancelled) => return Err(cancelled_err()),
                Err(ConnectAttemptError::Timeout) => {
                    return Err(ureq::Error::Timeout(details.timeout.reason));
                }
                Err(ConnectAttemptError::Io(err)) => {
                    if self.control.is_cancelled() {
                        return Err(cancelled_err());
                    }
                    if Instant::now() >= self.deadline_at {
                        return Err(ureq::Error::Timeout(details.timeout.reason));
                    }
                    last_err = Some(err);
                }
            }
        }
        match last_err {
            Some(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                Err(ureq::Error::Timeout(details.timeout.reason))
            }
            Some(err) => Err(ureq::Error::Io(err)),
            None => Err(ureq::Error::ConnectionFailed),
        }
    }
}

impl Transport for CancellableTcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let mut sent = 0usize;
        while sent < amount {
            let rem = effective_remaining(self.deadline_at, &self.control, timeout)?;
            let slice = rem.min(CANCEL_POLL_SLICE);
            set_socket_timeout(
                slice,
                &mut self.timeout_write,
                &self.stream,
                TcpStream::set_write_timeout,
            )?;
            let output = &self.buffers.output()[sent..amount];
            match self.stream.write(output) {
                Ok(0) => {
                    return Err(ureq::Error::Io(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write whole HTTP request",
                    )));
                }
                Ok(n) => sent += n,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        loop {
            let rem = effective_remaining(self.deadline_at, &self.control, timeout)?;
            let slice = rem.min(CANCEL_POLL_SLICE);
            set_socket_timeout(
                slice,
                &mut self.timeout_read,
                &self.stream,
                TcpStream::set_read_timeout,
            )?;
            let input = self.buffers.input_append_buf();
            match self.stream.read(input) {
                Ok(n) => {
                    self.buffers.input_appended(n);
                    return Ok(n > 0);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        false
    }
}
