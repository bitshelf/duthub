//! `duthub mcp-stdio`: direct local-IPC MCP stdio transport.
//!
//! Connects to the local `duthubd` over its owner-only Named Pipe / Unix domain
//! socket authenticated via `daemon.json`, negotiates `"mcp_stdio_v1"`, sends
//! `mcp.stdio_attach` for the target DUT or domain, and then splices raw MCP
//! JSON-RPC traffic between stdio and the daemon's scoped `McpServerCore` with
//! no HTTP bridge and no plaintext Bearer token in `.mcp.json`.

use std::path::Path;
use std::time::Duration;

use duthub_ipc::FrameStream;
use duthub_proto::{ClientFrame, IPC_PROTO_VERSION, Method, ServerFrame};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::bridge;

const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_DEBUGGER_WAIT_SECS: u64 = 10;
const MAX_DEBUGGER_WAIT_SECS: u64 = 60;

fn parse_debugger_wait_secs(raw: Option<&str>) -> Option<u64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
        return None;
    }
    if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
        return Some(DEFAULT_DEBUGGER_WAIT_SECS);
    }
    trimmed
        .parse::<u64>()
        .ok()
        .filter(|secs| *secs > 0)
        .map(|secs| secs.min(MAX_DEBUGGER_WAIT_SECS))
}

async fn maybe_wait_for_debugger() {
    let raw = std::env::var("DUTHUB_MCP_WAIT_DEBUGGER")
        .ok()
        .or_else(|| std::env::var("MCP_WAIT_DEBUGGER").ok());
    if let Some(secs) = parse_debugger_wait_secs(raw.as_deref()) {
        eprintln!(
            "[duthub mcp-stdio] pid={} waiting {secs}s for debugger attach",
            std::process::id()
        );
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }
}

/// Run the direct-IPC `mcp-stdio` client and return a process exit code.
pub async fn run_mcp_stdio(
    config_dir: &Path,
    explicit_workdir: Option<&Path>,
    dut_id: Option<&str>,
    domain_id: Option<&str>,
    allow_autostart: bool,
) -> i32 {
    maybe_wait_for_debugger().await;
    let autostart = allow_autostart && std::env::var("DUTHUB_AUTOSTART").as_deref() != Ok("0");
    let (stream, record) =
        match bridge::connect_or_autostart(config_dir, explicit_workdir, autostart).await {
            Ok(pair) => pair,
            Err(code) => {
                eprintln!("[duthub mcp-stdio] failed to connect to local daemon (exit {code})");
                return code;
            }
        };

    let mut framed = FrameStream::new(stream);
    let hello = ClientFrame::Hello {
        v: IPC_PROTO_VERSION,
        client: format!("duthub-mcp-stdio/{}", env!("CARGO_PKG_VERSION")),
        token: record.token,
        locale: "en-US".to_owned(),
        features: vec!["mcp_stdio_v1".to_owned()],
    };
    if let Err(err) = framed.write_client_frame(&hello).await {
        eprintln!("[duthub mcp-stdio] failed to send hello: {err}");
        return bridge::EXIT_HANDSHAKE_FAILED;
    }

    match tokio::time::timeout(ATTACH_TIMEOUT, framed.read_server_frame()).await {
        Ok(Ok(Some(ServerFrame::Hello { .. }))) => {}
        Ok(Ok(Some(ServerFrame::Response {
            error: Some(err), ..
        }))) => {
            eprintln!("[duthub mcp-stdio] hello rejected: {}", err.message);
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
        Ok(Ok(other)) => {
            eprintln!("[duthub mcp-stdio] unexpected hello response: {other:?}");
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
        Ok(Err(err)) => {
            eprintln!("[duthub mcp-stdio] hello read failed: {err}");
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
        Err(_) => {
            eprintln!("[duthub mcp-stdio] hello timed out");
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
    }

    let params = if let Some(id) = dut_id {
        json!({ "dutId": id })
    } else if let Some(id) = domain_id {
        json!({ "domainId": id })
    } else {
        json!({})
    };
    let attach = ClientFrame::Request {
        v: IPC_PROTO_VERSION,
        id: 1,
        method: Method::McpStdioAttach,
        params,
    };
    if let Err(err) = framed.write_client_frame(&attach).await {
        eprintln!("[duthub mcp-stdio] failed to send mcp.stdio_attach: {err}");
        return bridge::EXIT_HANDSHAKE_FAILED;
    }

    match tokio::time::timeout(ATTACH_TIMEOUT, framed.read_server_frame()).await {
        Ok(Ok(Some(ServerFrame::Response { ok: true, .. }))) => {}
        Ok(Ok(Some(ServerFrame::Response {
            ok: false, error, ..
        }))) => {
            let msg = error.map_or_else(|| "attach rejected".to_owned(), |e| e.message);
            eprintln!("[duthub mcp-stdio] {msg}");
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
        Ok(Ok(other)) => {
            eprintln!("[duthub mcp-stdio] unexpected attach response: {other:?}");
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
        Ok(Err(err)) => {
            eprintln!("[duthub mcp-stdio] attach read failed: {err}");
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
        Err(_) => {
            eprintln!("[duthub mcp-stdio] mcp.stdio_attach timed out");
            return bridge::EXIT_HANDSHAKE_FAILED;
        }
    }

    let (mut pipe_read, mut pipe_write) = framed.into_parts();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let to_daemon = async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) => {
                    let _ = pipe_write.shutdown().await;
                    return Ok::<(), std::io::Error>(());
                }
                Ok(n) => {
                    pipe_write.write_all(&buf[..n]).await?;
                    pipe_write.flush().await?;
                }
                Err(err) => return Err(err),
            }
        }
    };

    let from_daemon = async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match pipe_read.read(&mut buf).await {
                Ok(0) => return Ok::<(), std::io::Error>(()),
                Ok(n) => {
                    stdout.write_all(&buf[..n]).await?;
                    stdout.flush().await?;
                }
                Err(err) => return Err(err),
            }
        }
    };

    tokio::select! {
        res = to_daemon => match res {
            Ok(()) => 0,
            Err(_) => bridge::EXIT_IO_ERROR,
        },
        res = from_daemon => match res {
            Ok(()) => 0,
            Err(_) => bridge::EXIT_IO_ERROR,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::parse_debugger_wait_secs;

    #[test]
    fn debugger_wait_env_parsing_handles_flags_and_clamping() {
        assert_eq!(parse_debugger_wait_secs(None), None);
        assert_eq!(parse_debugger_wait_secs(Some("")), None);
        assert_eq!(parse_debugger_wait_secs(Some("0")), None);
        assert_eq!(parse_debugger_wait_secs(Some("false")), None);
        assert_eq!(parse_debugger_wait_secs(Some("1")), Some(10));
        assert_eq!(parse_debugger_wait_secs(Some("true")), Some(10));
        assert_eq!(parse_debugger_wait_secs(Some("5")), Some(5));
        assert_eq!(parse_debugger_wait_secs(Some("120")), Some(60));
        assert_eq!(parse_debugger_wait_secs(Some("invalid")), None);
    }
}
