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

    /// Instances kept open for clients. One that finds none is told the pipe is busy, and the
    /// accept loop may take a while to come round on a loaded machine.
    const WAITING: usize = 8;

    /// How long to retry a busy pipe: the keeper is alive but has not come round to accepting.
    /// Callers bound the whole exchange themselves.
    const BUSY_WAIT: Duration = Duration::from_secs(15);

    pub(crate) struct Listener {
        endpoint: String,
        waiting: tokio::task::JoinSet<io::Result<NamedPipeServer>>,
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
        let mut listener = Listener {
            endpoint: endpoint.to_owned(),
            waiting: Default::default(),
        };
        for i in 0..WAITING {
            listener.listen(i == 0)?;
        }
        Ok(listener)
    }

    impl Listener {
        fn listen(&mut self, first: bool) -> io::Result<()> {
            let pipe = server(&self.endpoint, first)?;
            self.waiting.spawn(async move {
                pipe.connect().await?;
                Ok(pipe)
            });
            Ok(())
        }

        pub(crate) async fn accept(&mut self) -> io::Result<Stream> {
            let pipe = self
                .waiting
                .join_next()
                .await
                .expect("the listener always keeps instances waiting")
                .map_err(io::Error::other)??;
            self.listen(false)?;
            Ok(Stream::Server(pipe))
        }
    }

    pub(crate) async fn connect(endpoint: &str) -> io::Result<Stream> {
        connect_within(endpoint, BUSY_WAIT).await
    }

    async fn connect_within(endpoint: &str, wait: Duration) -> io::Result<Stream> {
        if !endpoint.starts_with(r"\\.\pipe\") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a local named pipe",
            ));
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(Stream::Client(client)),
                // The listener replaces an instance only when it accepts.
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
        let mut taken = vec![];
        let busy = loop {
            match ClientOptions::new().open(&endpoint) {
                Ok(client) => taken.push(client),
                Err(err) => break err,
            }
        };
        assert_eq!(busy.raw_os_error(), Some(ERROR_PIPE_BUSY as i32));
        let retry = connect_within(&endpoint, Duration::from_millis(200));
        let expired = tokio::time::timeout(Duration::from_secs(5), retry)
            .await
            .expect("busy retries must stop at the connection deadline");
        assert!(matches!(expired, Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)));

        // join! polls the retry first, before accept can create a spare instance.
        let (second, accepted) = tokio::join!(biased; connect(&endpoint), listener.accept());
        assert!(second.is_ok());
        assert!(accepted.is_ok());
        assert!(listener.accept().await.is_ok());
    }

    #[cfg(test)]
    #[tokio::test]
    async fn hot_ipc_listener_takes_a_burst_without_turning_clients_away() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!(
            r"\\.\pipe\minar-hot-burst-{}",
            dir.path().file_name().unwrap().to_string_lossy()
        );
        let mut listener = bind(&endpoint).unwrap();
        // One command polls status, stdout and stderr over separate connections, and several run at once.
        let clients: Vec<_> = (0..6)
            .map(|i| {
                ClientOptions::new()
                    .open(&endpoint)
                    .unwrap_or_else(|e| panic!("client {i}: {e}"))
            })
            .collect();
        for _ in &clients {
            tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("every waiting client is accepted")
                .unwrap();
        }
    }

    #[cfg(test)]
    #[tokio::test]
    async fn hot_ipc_connect_outlasts_a_keeper_that_is_slow_to_accept() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!(
            r"\\.\pipe\minar-hot-slow-{}",
            dir.path().file_name().unwrap().to_string_lossy()
        );
        let mut listener = bind(&endpoint).unwrap();
        let mut taken = vec![];
        while let Ok(client) = ClientOptions::new().open(&endpoint) {
            taken.push(client);
        }
        let (late, accepted) = tokio::join!(connect(&endpoint), async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            listener.accept().await
        });
        assert!(accepted.is_ok());
        assert!(late.is_ok(), "{:?}", late.err());
    }
}

#[cfg(windows)]
pub(crate) use windows::{bind, connect, Listener, Stream};
