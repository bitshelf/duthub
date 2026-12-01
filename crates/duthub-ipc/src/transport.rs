//! Cross-platform local IPC listener and connector (Windows Named Pipe / Unix Domain Socket).
//!
//! Zero `unsafe` code: on Windows, callers such as `apps/duthubd` inject a
//! `PipeServerFactory` (backed by `duthub_platform::pipe::create_user_only_server`)
//! so `duthub-ipc` never depends on `duthub-platform` or Win32 FFI.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

/// Unified bidirectional local IPC stream implementing `AsyncRead + AsyncWrite + Unpin + Send`.
pub enum LocalStream {
    #[cfg(windows)]
    PipeClient(NamedPipeClient),
    #[cfg(windows)]
    PipeServer(NamedPipeServer),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl std::fmt::Debug for LocalStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(windows)]
            Self::PipeClient(_) => f.write_str("LocalStream::PipeClient"),
            #[cfg(windows)]
            Self::PipeServer(_) => f.write_str("LocalStream::PipeServer"),
            #[cfg(unix)]
            Self::Unix(_) => f.write_str("LocalStream::Unix"),
        }
    }
}

impl AsyncRead for LocalStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_read(cx, buf),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for LocalStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_write(cx, buf),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_flush(cx),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_flush(cx),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(windows)]
            Self::PipeClient(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(windows)]
            Self::PipeServer(s) => Pin::new(s).poll_shutdown(cx),
            #[cfg(unix)]
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Connect to a local `duthubd` endpoint (Windows named pipe or Unix socket).
pub async fn connect_local(endpoint: &str) -> io::Result<LocalStream> {
    #[cfg(windows)]
    {
        const ERROR_PIPE_BUSY: i32 = 231;
        let mut attempts = 0u32;
        loop {
            match ClientOptions::new().open(endpoint) {
                Ok(client) => return Ok(LocalStream::PipeClient(client)),
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 20 => {
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }
    #[cfg(unix)]
    {
        let stream = UnixStream::connect(endpoint).await?;
        Ok(LocalStream::Unix(stream))
    }
}

/// Factory creating one Windows named-pipe server instance (`first_instance` = `true` on initial bind).
#[cfg(windows)]
pub type PipeServerFactory = Arc<dyn Fn(&str, bool) -> io::Result<NamedPipeServer> + Send + Sync>;

/// Cross-platform local IPC server listener.
pub struct LocalListener {
    endpoint: String,
    #[cfg(windows)]
    factory: PipeServerFactory,
    #[cfg(windows)]
    next_server: Option<NamedPipeServer>,
    #[cfg(unix)]
    listener: UnixListener,
}

impl std::fmt::Debug for LocalListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalListener")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl LocalListener {
    /// Bind a local listener using default OS permissions (for tests or Unix `0700`/`0600`).
    pub fn bind(endpoint: impl Into<String>) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let factory: PipeServerFactory = Arc::new(|name, first| {
                let mut opts = ServerOptions::new();
                opts.first_pipe_instance(first);
                opts.create(name)
            });
            Self::bind_windows_with_factory(endpoint, factory)
        }
        #[cfg(unix)]
        {
            Self::bind_unix(endpoint.into())
        }
    }

    /// Bind a Windows named pipe using an injected security-hardened factory
    /// (e.g., `duthub_platform::pipe::create_user_only_server`).
    #[cfg(windows)]
    pub fn bind_windows_with_factory(
        endpoint: impl Into<String>,
        factory: PipeServerFactory,
    ) -> io::Result<Self> {
        let endpoint = endpoint.into();
        let initial = factory(&endpoint, true)?;
        Ok(Self {
            endpoint,
            factory,
            next_server: Some(initial),
        })
    }

    #[cfg(unix)]
    fn bind_unix(endpoint: String) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let path = std::path::Path::new(&endpoint);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self { endpoint, listener })
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Accept the next incoming local client stream.
    pub async fn accept(&mut self) -> io::Result<LocalStream> {
        #[cfg(windows)]
        {
            let server = match self.next_server.take() {
                Some(s) => s,
                None => (self.factory)(&self.endpoint, false)?,
            };
            server.connect().await?;
            // Immediately prepare the next pipe instance so concurrent clients never see ENOENT.
            let next = (self.factory)(&self.endpoint, false)?;
            self.next_server = Some(next);
            Ok(LocalStream::PipeServer(server))
        }
        #[cfg(unix)]
        {
            let (stream, _addr) = self.listener.accept().await?;
            Ok(LocalStream::Unix(stream))
        }
    }
}

#[cfg(unix)]
impl Drop for LocalListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.endpoint);
    }
}
