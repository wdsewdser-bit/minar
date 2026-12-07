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
    };
    use tokio::{
        io::{AsyncRead, AsyncWrite, ReadBuf},
        net::windows::named_pipe::{
            ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
        },
    };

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
        Ok(Stream::Client(ClientOptions::new().open(endpoint)?))
    }
}

#[cfg(windows)]
pub(crate) use windows::{bind, connect, Listener, Stream};
