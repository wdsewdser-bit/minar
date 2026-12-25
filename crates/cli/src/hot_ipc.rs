//! Local keeper transport. The regular serve path never opens this endpoint.

use std::io;

#[cfg(unix)]
mod unix {
    use super::io;
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, PermissionsExt},
        path::{Path, PathBuf},
        time::Duration,
    };
    use tokio::net::{UnixListener, UnixSocket};

    pub(crate) use tokio::net::UnixStream as Stream;

    /// The system stores the path in a fixed array that ends with a zero.
    const PATH_MAX: usize = size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path) - 1;

    /// Clients that may wait until the accept loop comes round.
    const WAITING: u32 = 1024;

    pub(crate) struct Listener {
        // Goes first: a keeper that starts now must not lose the file it has just made.
        _file: SocketFile,
        inner: UnixListener,
    }

    struct SocketFile(PathBuf);

    impl Drop for SocketFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    pub(crate) fn bind(endpoint: &str) -> io::Result<Listener> {
        let path = Path::new(endpoint);
        let listening = match listen(path) {
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => remove_stale(path).and_then(|()| listen(path)),
            result => result,
        };
        listening.map_err(|err| io::Error::new(err.kind(), format!("cannot listen on {endpoint}: {err}")))
    }

    fn listen(path: &Path) -> io::Result<Listener> {
        let length = path.as_os_str().len();
        if length > PATH_MAX {
            let reason =
                format!("the path of a socket has at most {PATH_MAX} bytes on this system, this one has {length}");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, reason));
        }
        let socket = UnixSocket::new_stream()?;
        socket.bind(path)?;
        let file = SocketFile(path.into());
        // Whoever connects can start programs. Nobody can before the socket listens, so the file is private in time.
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(Listener { _file: file, inner: socket.listen(WAITING)? })
    }

    /// A keeper that was killed leaves its file behind. Nobody answers there, and only then the file may go.
    fn remove_stale(path: &Path) -> io::Result<()> {
        if !fs::symlink_metadata(path)?.file_type().is_socket() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "a file that is not a socket is in the way"));
        }
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => Err(io::Error::new(io::ErrorKind::AddrInUse, "a keeper is running there already")),
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path),
            Err(err) => Err(err),
        }
    }

    impl Listener {
        pub(crate) async fn accept(&mut self) -> io::Result<Stream> {
            loop {
                match self.inner.accept().await {
                    Ok((stream, _)) => return Ok(stream),
                    // Too many open files: the client stays in the queue, and what is running must not end over this.
                    Err(err) if matches!(err.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }

    pub(crate) async fn connect(endpoint: &str) -> io::Result<Stream> {
        Stream::connect(endpoint).await
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn endpoint(dir: &tempfile::TempDir) -> String {
            dir.path().join("keeper.sock").to_string_lossy().into_owned()
        }

        async fn assert_answers(listener: &mut Listener, endpoint: &str) {
            let (client, accepted) = tokio::join!(connect(endpoint), listener.accept());
            client.expect("connect");
            accepted.expect("accept");
        }

        #[tokio::test]
        async fn hot_ipc_listener_takes_the_place_of_a_keeper_that_was_killed() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = endpoint(&dir);
            // The listener of the standard library leaves the file behind, like a killed process.
            drop(std::os::unix::net::UnixListener::bind(&endpoint).unwrap());
            assert!(Path::new(&endpoint).exists());

            let mut listener = bind(&endpoint).expect("the stale file is replaced");
            assert_answers(&mut listener, &endpoint).await;
            drop(listener);
            assert!(!Path::new(&endpoint).exists());
        }

        #[tokio::test]
        async fn hot_ipc_listener_leaves_a_running_keeper_alone() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = endpoint(&dir);
            let mut running = bind(&endpoint).unwrap();

            let refused = bind(&endpoint).err().expect("the endpoint is taken");
            assert_eq!(refused.kind(), io::ErrorKind::AddrInUse);
            assert!(refused.to_string().contains("a keeper is running there already"), "{refused}");
            // The attempt left a connection in the queue.
            running.accept().await.unwrap();
            assert_answers(&mut running, &endpoint).await;
        }

        #[tokio::test]
        async fn hot_ipc_listener_does_not_delete_a_file_that_is_no_socket() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = endpoint(&dir);
            fs::write(&endpoint, "notes").unwrap();

            let refused = bind(&endpoint).err().expect("the path is taken");
            assert!(refused.to_string().contains("not a socket"), "{refused}");
            assert_eq!(fs::read_to_string(&endpoint).unwrap(), "notes");
        }

        #[tokio::test]
        async fn hot_ipc_socket_is_private() {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = endpoint(&dir);
            let _listener = bind(&endpoint).unwrap();
            assert_eq!(fs::metadata(&endpoint).unwrap().permissions().mode() & 0o777, 0o600);
        }

        #[tokio::test]
        async fn hot_ipc_listener_says_that_a_path_is_too_long() {
            let dir = tempfile::tempdir().unwrap();
            let longest = PATH_MAX - dir.path().as_os_str().len() - 1;
            let name = |length: usize| dir.path().join("s".repeat(length)).to_string_lossy().into_owned();
            drop(bind(&name(longest)).expect("the longest path that fits"));

            let refused = bind(&name(longest + 1)).err().expect("one byte too long");
            assert!(refused.to_string().contains(&format!("at most {PATH_MAX} bytes")), "{refused}");
        }
    }
}

#[cfg(unix)]
pub(crate) use unix::{bind, connect, Listener, Stream};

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
        net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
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
        fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
            pipe_io!(self.poll_read(cx, buf))
        }
    }

    impl AsyncWrite for Stream {
        fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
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
        ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create(endpoint)
    }

    pub(crate) fn bind(endpoint: &str) -> io::Result<Listener> {
        if !endpoint.starts_with(r"\\.\pipe\") {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a local named pipe"));
        }
        let mut listener = Listener { endpoint: endpoint.to_owned(), waiting: Default::default() };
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
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a local named pipe"));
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
        let endpoint = format!(r"\\.\pipe\minar-hot-busy-{}", dir.path().file_name().unwrap().to_string_lossy());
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
        let endpoint = format!(r"\\.\pipe\minar-hot-burst-{}", dir.path().file_name().unwrap().to_string_lossy());
        let mut listener = bind(&endpoint).unwrap();
        // One command polls status, stdout and stderr over separate connections, and several run at once.
        let clients: Vec<_> = (0..6)
            .map(|i| ClientOptions::new().open(&endpoint).unwrap_or_else(|e| panic!("client {i}: {e}")))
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
        let endpoint = format!(r"\\.\pipe\minar-hot-slow-{}", dir.path().file_name().unwrap().to_string_lossy());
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
