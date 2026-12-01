//! Headless `OpenOCD` configuration, command-line builder, and Tcl RPC client.
//!
//! `OpenOCD` exposes a machine-readable Tcl RPC server on `tcl_port` where both
//! commands and responses are delimited by ASCII SUB (`0x1a`). The client is
//! generic over `AsyncRead + AsyncWrite + Unpin` so protocol round-trips are
//! unit-tested deterministically over in-memory duplex streams without hardware.

#![forbid(unsafe_code)]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use duthub_core::model::OpenOcdConfig;
use duthub_core::process::resolve_executable;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// ASCII SUB (`0x1a`) framing delimiter used by the `OpenOCD` Tcl RPC server.
pub const TCL_RPC_DELIMITER: u8 = 0x1a;

/// Maximum Tcl RPC response payload accepted before failing closed (1 MiB).
pub const MAX_TCL_RESPONSE_BYTES: usize = 1024 * 1024;

/// Typed errors emitted by `OpenOCD` command building, process hosting, and Tcl RPC.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum OpenOcdError {
    #[error("OpenOCD is not enabled for this DUT")]
    Disabled,
    #[error("invalid OpenOCD configuration: {0}")]
    InvalidConfig(String),
    #[error("failed to resolve OpenOCD executable: {0}")]
    ExecutableNotFound(String),
    #[error("OpenOCD process failed: {0}")]
    Process(String),
    #[error("OpenOCD Tcl RPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("OpenOCD Tcl RPC response exceeded {MAX_TCL_RESPONSE_BYTES} bytes")]
    ResponseTooLarge,
    #[error("OpenOCD Tcl RPC timed out")]
    Timeout,
    #[error("OpenOCD Tcl RPC protocol error: {0}")]
    Protocol(String),
}

/// Reset modes accepted by [`TclRpcClient::reset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetMode {
    Run,
    Halt,
    Init,
}

impl ResetMode {
    #[must_use]
    pub const fn as_tcl(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Halt => "halt",
            Self::Init => "init",
        }
    }
}

/// Snapshot of a hosted `OpenOCD` session's runtime status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenOcdStatus {
    pub running: bool,
    pub tcl_port: Option<u16>,
    pub adapter: String,
    pub target: String,
}

fn validate_tcl_token(field: &str, value: &str) -> Result<(), OpenOcdError> {
    if value.bytes().any(|b| {
        b < 0x20
            || b == 0x7f
            || matches!(
                b,
                TCL_RPC_DELIMITER
                    | b';'
                    | b'"'
                    | b'\''
                    | b'['
                    | b']'
                    | b'$'
                    | b'{'
                    | b'}'
                    | b'\\'
                    | b'`'
            )
    }) {
        return Err(OpenOcdError::InvalidConfig(format!(
            "field '{field}' contains disallowed control or Tcl quoting characters"
        )));
    }
    Ok(())
}

fn validate_identifier_token(field: &str, value: &str) -> Result<(), OpenOcdError> {
    validate_tcl_token(field, value)?;
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(OpenOcdError::InvalidConfig(format!(
            "field '{field}' contains invalid identifier characters"
        )));
    }
    Ok(())
}

fn validate_extra_args(extra_args: &[String]) -> Result<(), OpenOcdError> {
    for arg in extra_args {
        let trimmed = arg.trim();
        if trimmed == "-c"
            || trimmed == "--command"
            || trimmed.starts_with("-c=")
            || trimmed.starts_with("--command=")
            || (trimmed.starts_with("-c") && trimmed.len() > 2 && !trimmed.starts_with("-cd"))
        {
            return Err(OpenOcdError::InvalidConfig(
                "extraArgs may not pass arbitrary -c / --command Tcl expressions".into(),
            ));
        }
        validate_tcl_token("extraArgs", arg)?;
    }
    Ok(())
}

/// Build deterministic `OpenOCD` CLI arguments for `config` listening strictly
/// on loopback `tcl_port` with GDB and Telnet ports disabled.
pub fn build_launch_args(
    config: &OpenOcdConfig,
    tcl_port: u16,
) -> Result<Vec<String>, OpenOcdError> {
    if !config.enabled {
        return Err(OpenOcdError::Disabled);
    }
    let adapter = config.adapter.trim();
    let target = config.target.trim();
    if adapter.is_empty() {
        return Err(OpenOcdError::InvalidConfig(
            "adapter must be configured (e.g. cmsis-dap)".into(),
        ));
    }
    if target.is_empty() {
        return Err(OpenOcdError::InvalidConfig(
            "target must be configured (e.g. stm32f4x)".into(),
        ));
    }
    validate_identifier_token("adapter", adapter)?;
    validate_identifier_token("target", target)?;

    let mut args = vec![
        "-c".to_owned(),
        "bindto 127.0.0.1".to_owned(),
        "-c".to_owned(),
        format!("tcl_port {tcl_port}"),
        "-c".to_owned(),
        "gdb_port disabled".to_owned(),
        "-c".to_owned(),
        "telnet_port disabled".to_owned(),
        "-f".to_owned(),
        if Path::new(adapter)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cfg"))
        {
            adapter.to_owned()
        } else {
            format!("interface/{adapter}.cfg")
        },
    ];

    let serial = config.probe_serial.trim();
    if !serial.is_empty() {
        validate_identifier_token("probeSerial", serial)?;
        args.push("-c".to_owned());
        args.push(format!("adapter serial {serial}"));
    }

    let transport = config.transport.trim();
    if !transport.is_empty() {
        validate_identifier_token("transport", transport)?;
        args.push("-c".to_owned());
        args.push(format!("transport select {transport}"));
    }

    args.push("-f".to_owned());
    args.push(
        if Path::new(target)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cfg"))
        {
            target.to_owned()
        } else {
            format!("target/{target}.cfg")
        },
    );

    if let Some(speed) = config.speed_khz {
        if speed == 0 {
            return Err(OpenOcdError::InvalidConfig(
                "speedKhz must be greater than 0".into(),
            ));
        }
        args.push("-c".to_owned());
        args.push(format!("adapter speed {speed}"));
    }

    validate_extra_args(&config.extra_args)?;
    args.extend(config.extra_args.iter().cloned());
    Ok(args)
}

/// Resolve the `OpenOCD` binary path following explicit path > downloaded > `PATH`.
pub fn resolve_openocd_executable(config: &OpenOcdConfig) -> Result<PathBuf, OpenOcdError> {
    let explicit = config.executable.trim();
    let spec = duthub_tooldown::resolve::effective_spec(explicit, "openocd");
    resolve_executable(&spec).map_err(|err| OpenOcdError::ExecutableNotFound(err.to_string()))
}

/// Async client speaking the `OpenOCD` `0x1a`-delimited Tcl RPC protocol over any stream.
#[derive(Debug)]
pub struct TclRpcClient<S> {
    stream: S,
    timeout: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin> TclRpcClient<S> {
    /// Wrap an already-connected async byte stream with a default 10-second RPC timeout.
    #[must_use]
    pub const fn new(stream: S) -> Self {
        Self {
            stream,
            timeout: Duration::from_secs(10),
        }
    }

    /// Override the per-command RPC timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Execute a raw Tcl RPC command and return the decoded UTF-8 response.
    pub async fn command(&mut self, cmd: &str) -> Result<String, OpenOcdError> {
        if cmd.as_bytes().contains(&TCL_RPC_DELIMITER) {
            return Err(OpenOcdError::Protocol(
                "Tcl command must not contain 0x1a delimiter".into(),
            ));
        }
        let mut frame = Vec::with_capacity(cmd.len() + 1);
        frame.extend_from_slice(cmd.as_bytes());
        frame.push(TCL_RPC_DELIMITER);

        tokio::time::timeout(self.timeout, async {
            self.stream.write_all(&frame).await?;
            self.stream.flush().await?;
            let mut out = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                let n = self.stream.read(&mut byte).await?;
                if n == 0 {
                    return Err(OpenOcdError::Protocol(
                        "OpenOCD closed Tcl RPC stream before 0x1a terminator".into(),
                    ));
                }
                if byte[0] == TCL_RPC_DELIMITER {
                    break;
                }
                if out.len() >= MAX_TCL_RESPONSE_BYTES {
                    return Err(OpenOcdError::ResponseTooLarge);
                }
                out.push(byte[0]);
            }
            String::from_utf8(out)
                .map_err(|err| OpenOcdError::Protocol(format!("non-UTF-8 response: {err}")))
        })
        .await
        .map_err(|_| OpenOcdError::Timeout)?
    }

    /// Query `target names` and return the whitespace-separated target names.
    pub async fn targets(&mut self) -> Result<Vec<String>, OpenOcdError> {
        let raw = self.command("target names").await?;
        Ok(raw.split_whitespace().map(str::to_owned).collect())
    }

    /// Halt the active target (`halt`).
    pub async fn halt(&mut self) -> Result<String, OpenOcdError> {
        self.command("halt").await
    }

    /// Resume the active target (`resume`).
    pub async fn resume(&mut self) -> Result<String, OpenOcdError> {
        self.command("resume").await
    }

    /// Reset the active target with `mode`.
    pub async fn reset(&mut self, mode: ResetMode) -> Result<String, OpenOcdError> {
        self.command(&format!("reset {}", mode.as_tcl())).await
    }

    /// Read one 32-bit memory word via `mdw <addr>` and parse the returned hex value.
    pub async fn read32(&mut self, addr: u64) -> Result<u32, OpenOcdError> {
        let raw = self
            .command(&format!("capture \"mdw 0x{addr:08x}\""))
            .await?;
        parse_mdw_response(&raw)
    }

    /// Program a firmware image via `program <path> [verify] [reset]`.
    pub async fn program(
        &mut self,
        firmware_path: &Path,
        verify: bool,
        reset: bool,
    ) -> Result<String, OpenOcdError> {
        let path_str = firmware_path.to_string_lossy().replace('\\', "/");
        validate_tcl_token("firmwarePath", &path_str)?;
        let mut cmd = format!("program {{{path_str}}}");
        if verify {
            cmd.push_str(" verify");
        }
        if reset {
            cmd.push_str(" reset");
        }
        self.command(&cmd).await
    }
}

/// Parse `OpenOCD` `mdw` output such as `"0x20000000: deadbeef\n"` into a `u32`.
pub fn parse_mdw_response(raw: &str) -> Result<u32, OpenOcdError> {
    let token = raw
        .split_once(':')
        .map_or(raw.trim(), |(_, rhs)| rhs.trim())
        .split_whitespace()
        .next()
        .ok_or_else(|| OpenOcdError::Protocol(format!("empty mdw response: '{raw}'")))?;
    let hex = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
        .unwrap_or(token);
    u32::from_str_radix(hex, 16)
        .map_err(|err| OpenOcdError::Protocol(format!("invalid mdw hex '{token}': {err}")))
}

/// Hosted `OpenOCD` child process bound to a loopback ephemeral Tcl RPC port.
pub struct OpenOcdSession {
    child: Child,
    tcl_port: u16,
    config: OpenOcdConfig,
}

impl std::fmt::Debug for OpenOcdSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOcdSession")
            .field("tcl_port", &self.tcl_port)
            .field("adapter", &self.config.adapter)
            .field("target", &self.config.target)
            .finish_non_exhaustive()
    }
}

impl OpenOcdSession {
    /// Spawn `OpenOCD` on an ephemeral loopback Tcl port.
    pub fn start(config: &OpenOcdConfig) -> Result<Self, OpenOcdError> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let tcl_port = listener.local_addr()?.port();
        drop(listener);

        let exe = resolve_openocd_executable(config)?;
        let args = build_launch_args(config, tcl_port)?;
        let mut cmd = Command::new(&exe);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|err| {
            OpenOcdError::Process(format!("failed to spawn {}: {err}", exe.display()))
        })?;
        // Drain stdout and stderr so pipe buffers never fill and stall OpenOCD.
        if let Some(mut stdout) = child.stdout.take() {
            let _ = std::thread::Builder::new()
                .name("openocd-stdout-drain".into())
                .spawn(move || {
                    let _ = std::io::copy(&mut stdout, &mut std::io::sink());
                });
        }
        if let Some(mut stderr) = child.stderr.take() {
            let _ = std::thread::Builder::new()
                .name("openocd-stderr-drain".into())
                .spawn(move || {
                    let _ = std::io::copy(&mut stderr, &mut std::io::sink());
                });
        }
        Ok(Self {
            child,
            tcl_port,
            config: config.clone(),
        })
    }

    /// Connect a new [`TclRpcClient`] to this session's loopback Tcl port.
    pub async fn connect_rpc(&self) -> Result<TclRpcClient<TcpStream>, OpenOcdError> {
        let addr = format!("127.0.0.1:{}", self.tcl_port);
        let stream = TcpStream::connect(&addr).await?;
        Ok(TclRpcClient::new(stream))
    }

    #[must_use]
    pub fn status(&mut self) -> OpenOcdStatus {
        let running = matches!(self.child.try_wait(), Ok(None));
        OpenOcdStatus {
            running,
            tcl_port: running.then_some(self.tcl_port),
            adapter: self.config.adapter.clone(),
            target: self.config.target.clone(),
        }
    }

    /// Terminate the hosted `OpenOCD` child process cleanly.
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for OpenOcdSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_args_bind_loopback_and_reject_injection() {
        let cfg = OpenOcdConfig {
            enabled: true,
            adapter: "cmsis-dap".into(),
            probe_serial: "SN-123".into(),
            transport: "swd".into(),
            target: "stm32f4x".into(),
            speed_khz: Some(4_000),
            executable: String::new(),
            extra_args: vec!["-d2".into()],
        };
        let args = build_launch_args(&cfg, 6666).unwrap();
        assert!(args.windows(2).any(|w| w == ["-c", "bindto 127.0.0.1"]));
        assert!(args.windows(2).any(|w| w == ["-c", "tcl_port 6666"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["-f", "interface/cmsis-dap.cfg"])
        );
        assert!(args.windows(2).any(|w| w == ["-f", "target/stm32f4x.cfg"]));

        let mut bad = cfg;
        bad.probe_serial = "SN; shutdown".into();
        assert!(matches!(
            build_launch_args(&bad, 6666),
            Err(OpenOcdError::InvalidConfig(_))
        ));
    }

    #[tokio::test]
    async fn tcl_rpc_roundtrip_against_in_memory_server() {
        let (client_stream, mut server_stream) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            for expected in 0..4 {
                buf.clear();
                while server_stream.read(&mut byte).await.unwrap() == 1 {
                    if byte[0] == TCL_RPC_DELIMITER {
                        break;
                    }
                    buf.push(byte[0]);
                }
                let cmd = String::from_utf8(buf.clone()).unwrap();
                let reply = match (expected, cmd.as_str()) {
                    (0, "target names") => "stm32f4x.cpu\n",
                    (1, "halt") => "target halted",
                    (2, "reset init") => "reset done",
                    (3, c) if c.contains("mdw 0x20000000") => "0x20000000: deadbeef\n",
                    _ => panic!("unexpected command: {cmd}"),
                };
                server_stream.write_all(reply.as_bytes()).await.unwrap();
                server_stream.write_all(&[TCL_RPC_DELIMITER]).await.unwrap();
                server_stream.flush().await.unwrap();
            }
        });

        let mut rpc = TclRpcClient::new(client_stream);
        assert_eq!(rpc.targets().await.unwrap(), vec!["stm32f4x.cpu"]);
        assert_eq!(rpc.halt().await.unwrap(), "target halted");
        assert_eq!(rpc.reset(ResetMode::Init).await.unwrap(), "reset done");
        assert_eq!(rpc.read32(0x2000_0000).await.unwrap(), 0xdead_beef);
        server.await.unwrap();
    }
}
