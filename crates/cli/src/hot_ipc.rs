//! Local keeper transport. The regular serve path never opens this endpoint.

use std::io;

#[cfg(unix)]
pub(crate) use tokio::net::UnixStream as Stream;
#[cfg(unix)]
pub(crate) struct Listener {
    inner: tokio::net::UnixListener,
    path: std::path::PathBuf,
}

#[cfg(unix)]
pub(crate) fn bind(endpoint: &str) -> io::Result<Listener> {
    use std::os::unix::fs::PermissionsExt;
    let listener = Listener {
        inner: tokio::net::UnixListener::bind(endpoint)?,
        path: endpoint.into(),
    };
    std::fs::set_permissions(endpoint, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(unix)]
impl Listener {
    pub(crate) async fn accept(&mut self) -> io::Result<Stream> {
        self.inner.accept().await.map(|(stream, _)| stream)
    }
}

#[cfg(unix)]
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
pub(crate) async fn connect(endpoint: &str) -> io::Result<Stream> {
    tokio::net::UnixStream::connect(endpoint).await
}

#[cfg(windows)]
mod windows {
    use super::io;
    use std::{
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };
    use tokio::{
        io::{AsyncRead, AsyncWrite, ReadBuf},
        net::windows::named_pipe::{
            ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
        },
    };

    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

    pub(crate) enum Stream {
        Client(NamedPipeClient),
        Server(NamedPipeServer),
    }

    macro_rules! pipe_io {
        ($this:ident.$method:ident($($args:expr),*)) => {
            match $this.get_mut() {
                Stream::Client(s) => Pin::new(s).$method($($args),*),
                Stream::Server(s) => Pin::new(s).$method($($args),*),
            }
        };
    }

    impl AsyncRead for Stream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            pipe_io!(self.poll_read(cx, buf))
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            pipe_io!(self.poll_write(cx, buf))
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            pipe_io!(self.poll_flush(cx))
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            pipe_io!(self.poll_shutdown(cx))
        }
    }

    pub(crate) struct Listener {
        endpoint: String,
        next: NamedPipeServer,
    }

    fn server(endpoint: &str, first: bool) -> io::Result<NamedPipeServer> {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create(endpoint)
    }

    pub(crate) fn bind(endpoint: &str) -> io::Result<Listener> {
        if !endpoint.starts_with(r"\\.\pipe\") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a local named pipe",
            ));
        }
        Ok(Listener {
            endpoint: endpoint.to_owned(),
            next: server(endpoint, true)?,
        })
    }

    impl Listener {
        pub(crate) async fn accept(&mut self) -> io::Result<Stream> {
            self.next.connect().await?;
            let next = server(&self.endpoint, false)?;
            Ok(Stream::Server(std::mem::replace(&mut self.next, next)))
        }
    }

    pub(crate) async fn connect(endpoint: &str) -> io::Result<Stream> {
        if !endpoint.starts_with(r"\\.\pipe\") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a local named pipe",
            ));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(Stream::Client(client)),
                // The listener creates the next instance when it accepts.
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(err);
                    }
                    tokio::time::sleep_until((now + Duration::from_millis(10)).min(deadline)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    #[cfg(test)]
    #[tokio::test]
    async fn hot_ipc_connect_retries_busy_pipe_until_accept() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!(
            r"\\.\pipe\minar-hot-busy-{}",
            dir.path().file_name().unwrap().to_string_lossy()
        );
        let mut listener = bind(&endpoint).unwrap();
        let _first = connect(&endpoint).await.unwrap();
        let busy = ClientOptions::new().open(&endpoint).unwrap_err();
        assert_eq!(busy.raw_os_error(), Some(ERROR_PIPE_BUSY as i32));
        let expired = tokio::time::timeout(Duration::from_secs(5), connect(&endpoint))
            .await
            .expect("busy retries must stop at the connection deadline");
        assert!(matches!(expired, Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)));

        // join! polls the retry first, before accept can create a spare instance.
        let (second, accepted) = tokio::join!(biased; connect(&endpoint), listener.accept());
        assert!(second.is_ok());
        assert!(accepted.is_ok());
        assert!(listener.accept().await.is_ok());
    }
}

#[cfg(windows)]
pub(crate) use windows::{bind, connect, Listener, Stream};
