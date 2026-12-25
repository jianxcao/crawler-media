//! Unified `axum` server binding either Unix Domain Socket (`0600`) or standalone TCP.

use std::future::Future;
use std::path::Path;

use axum::Router;

use crate::env::ListenTarget;

#[derive(Debug, thiserror::Error)]
pub enum SdkServerError {
    #[error("failed to bind listener: {0}")]
    Bind(#[source] std::io::Error),
    #[error("failed to set socket permissions: {0}")]
    Permissions(#[source] std::io::Error),
    #[error("server error: {0}")]
    Serve(#[source] std::io::Error),
}

/// Serve `router` on `target` until `SIGTERM` or `SIGINT` triggers graceful drain.
pub async fn serve(target: &ListenTarget, router: Router) -> Result<(), SdkServerError> {
    serve_with_shutdown(target, router, default_shutdown_signal()).await
}

/// Serve `router` on `target` until `shutdown` resolves.
pub async fn serve_with_shutdown<F>(
    target: &ListenTarget,
    router: Router,
    shutdown: F,
) -> Result<(), SdkServerError>
where
    F: Future<Output = ()> + Send + 'static,
{
    match target {
        ListenTarget::Unix(sock_path) => {
            prepare_unix_socket(sock_path)?;
            let listener =
                tokio::net::UnixListener::bind(sock_path).map_err(SdkServerError::Bind)?;
            set_socket_mode_0600(sock_path)?;
            let res = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await
                .map_err(SdkServerError::Serve);
            let _ = std::fs::remove_file(sock_path);
            res
        }
        ListenTarget::Tcp(addr) => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(SdkServerError::Bind)?;
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown)
                .await
                .map_err(SdkServerError::Serve)
        }
    }
}

fn prepare_unix_socket(sock_path: &Path) -> Result<(), SdkServerError> {
    if let Some(parent) = sock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(SdkServerError::Bind)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(sock_path) {
        if meta.is_dir() {
            return Err(SdkServerError::Bind(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "socket path is a directory",
            )));
        }
        std::fs::remove_file(sock_path).map_err(SdkServerError::Bind)?;
    }
    Ok(())
}

fn set_socket_mode_0600(sock_path: &Path) -> Result<(), SdkServerError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))
            .map_err(SdkServerError::Permissions)?;
    }
    Ok(())
}

async fn default_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
