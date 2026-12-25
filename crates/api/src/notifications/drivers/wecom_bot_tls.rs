//! Safe-Rust async TLS stream wrapper over `tokio::net::TcpStream` and `rustls`
//! using cached `webpki-roots` so `wss://` needs no extra `tokio-rustls` dependency.

use std::io::{self, Read, Write};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

pub(super) enum MaybeTlsWsStream {
    Plain(TcpStream),
    Tls(Box<AsyncTlsStream>),
}

impl AsyncRead for MaybeTlsWsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsWsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

pub(super) struct AsyncTlsStream {
    tcp: TcpStream,
    conn: ClientConnection,
}

impl AsyncTlsStream {
    pub(super) async fn connect(tcp: TcpStream, host: &str) -> Result<Self, String> {
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| format!("invalid TLS server name '{host}'"))?;
        let config = client_config()?;
        let conn = ClientConnection::new(config, server_name)
            .map_err(|err| format!("TLS init failed: {err}"))?;
        let mut stream = Self { tcp, conn };
        stream.complete_handshake().await?;
        Ok(stream)
    }

    async fn complete_handshake(&mut self) -> Result<(), String> {
        while self.conn.is_handshaking() {
            self.flush()
                .await
                .map_err(|err| format!("TLS handshake write failed: {err}"))?;
            if !self.conn.is_handshaking() {
                break;
            }
            let n = std::future::poll_fn(|cx| self.poll_read_tls(cx))
                .await
                .map_err(|err| format!("TLS handshake read failed: {err}"))?;
            if n == 0 {
                return Err("TLS handshake aborted: unexpected EOF".to_string());
            }
        }
        self.flush()
            .await
            .map_err(|err| format!("TLS handshake flush failed: {err}"))
    }

    fn poll_flush_tls(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.conn.wants_write() {
            let mut writer = SyncWriteBridge {
                tcp: &mut self.tcp,
                cx,
            };
            match self.conn.write_tls(&mut writer) {
                Ok(0) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "TLS write returned 0 bytes",
                    )));
                }
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_read_tls(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let mut reader = SyncReadBridge {
            tcp: &mut self.tcp,
            cx,
        };
        match self.conn.read_tls(&mut reader) {
            Ok(0) => Poll::Ready(Ok(0)),
            Ok(n) => {
                if let Err(err) = self.conn.process_new_packets() {
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
                }
                Poll::Ready(Ok(n))
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
            Err(err) => Poll::Ready(Err(err)),
        }
    }
}

impl AsyncRead for AsyncTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            match this.conn.reader().read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if this.conn.wants_write()
                        && let Poll::Ready(Err(err)) = this.poll_flush_tls(cx)
                    {
                        return Poll::Ready(Err(err));
                    }
                    match this.poll_read_tls(cx) {
                        Poll::Ready(Ok(0)) => {
                            // Try draining any final buffered plaintext after EOF.
                            match this.conn.reader().read(buf.initialize_unfilled()) {
                                Ok(n) => {
                                    buf.advance(n);
                                    return Poll::Ready(Ok(()));
                                }
                                Err(eof_err) if eof_err.kind() == io::ErrorKind::WouldBlock => {
                                    return Poll::Ready(Err(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "TLS stream ended with incomplete record",
                                    )));
                                }
                                Err(eof_err) => return Poll::Ready(Err(eof_err)),
                            }
                        }
                        Poll::Ready(Ok(_)) => continue,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Pending => return Poll::Pending,
                    }
                }
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }
}

impl AsyncWrite for AsyncTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.conn.wants_write() {
            match this.poll_flush_tls(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        }
        let written = this.conn.writer().write(buf)?;
        match this.poll_flush_tls(cx) {
            Poll::Ready(Ok(())) | Poll::Pending => Poll::Ready(Ok(written)),
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_flush_tls(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.tcp).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.conn.send_close_notify();
        match this.poll_flush_tls(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.tcp).poll_shutdown(cx),
            other => other,
        }
    }
}

struct SyncReadBridge<'a, 'b> {
    tcp: &'a mut TcpStream,
    cx: &'a mut Context<'b>,
}

impl Read for SyncReadBridge<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read_buf = ReadBuf::new(buf);
        match Pin::new(&mut *self.tcp).poll_read(self.cx, &mut read_buf) {
            Poll::Ready(Ok(())) => Ok(read_buf.filled().len()),
            Poll::Ready(Err(err)) => Err(err),
            Poll::Pending => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }
}

struct SyncWriteBridge<'a, 'b> {
    tcp: &'a mut TcpStream,
    cx: &'a mut Context<'b>,
}

impl Write for SyncWriteBridge<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match Pin::new(&mut *self.tcp).poll_write(self.cx, buf) {
            Poll::Ready(res) => res,
            Poll::Pending => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match Pin::new(&mut *self.tcp).poll_flush(self.cx) {
            Poll::Ready(res) => res,
            Poll::Pending => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        }
    }
}

fn client_config() -> Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|err| format!("TLS protocol config failed: {err}"))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(cfg))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn truncated_tls_eof_returns_unexpected_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            // Drain ClientHello so closing sends a clean TCP FIN rather than RST on macOS.
            let mut client_hello = [0u8; 2048];
            let _ = sock.read(&mut client_hello).await;
            // Send an incomplete TLS 1.2 handshake record (header claims 32 bytes, only 2 follow) and close.
            sock.write_all(&[0x16, 0x03, 0x03, 0x00, 0x20, 0x02, 0x00])
                .await
                .expect("write partial record");
            let _ = sock.shutdown().await;
        });

        let tcp = TcpStream::connect(addr).await.expect("connect");
        let config = client_config().expect("tls config");
        let server_name = ServerName::try_from("example.com".to_string()).expect("server name");
        let conn = ClientConnection::new(config, server_name).expect("conn");
        let mut tls = AsyncTlsStream { tcp, conn };
        let mut buf = [0u8; 64];
        let err = tls.read(&mut buf).await.expect_err("expected EOF error");
        assert_eq!(
            err.kind(),
            io::ErrorKind::UnexpectedEof,
            "expected UnexpectedEof on truncated TLS EOF, got {err:?}"
        );
        let _ = server.await;
    }
}
