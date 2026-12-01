//! Command-line argument parsing for `duthub-tui`.

use std::path::PathBuf;

use anyhow::{Result, bail};
use duthub_remote::{RemoteShell, SshAddress};

/// Authentication method requested on the command line for SSH targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// Try default keys in `~/.ssh/`, then fall back cleanly.
    #[default]
    Default,
    /// Authenticate with an explicit private key file (`--key`).
    Key,
    /// Authenticate with a password (from `DUTHUB_SSH_PASSWORD` or TTY prompt).
    Password,
}

/// Parsed CLI options for `duthub-tui`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliArgs {
    pub workdir: Option<PathBuf>,
    pub target: Option<SshAddress>,
    pub auth: AuthMode,
    pub key_path: Option<PathBuf>,
    pub shell: RemoteShell,
    pub remote_bin: Option<String>,
    pub dut: Option<String>,
    pub show_help: bool,
}

/// Usage string printed for `--help` / `-h`.
pub const USAGE: &str = "\
duthub-tui — minimal cross-platform thin TUI client for duthubd

USAGE:
    duthub-tui [OPTIONS]

OPTIONS:
    --workdir <DIR>         Local daemon working directory (default: exe dir)
    --target <SSH>          Remote duthubd target: ssh://[user@]host[:port] or [user@]host[:port]
    --auth <MODE>           SSH auth mode: default | key | password (default: default)
    --key <PATH>            Private key path (implies --auth key)
    --shell <SHELL>         Remote login shell: auto | posix | cmd | powershell (default: auto)
    --remote-bin <PATH>     Override remote duthubd executable path
    --dut <DUT_ID>          Pre-select a DUT id on startup
    -h, --help              Show this help message

KEYBINDINGS (prefix Ctrl+B):
    Ctrl+B n / p            Next / previous DUT
    Ctrl+B o / c            Open / close selected DUT session
    Ctrl+B r                Run DutNode reboot recipe on selected DUT
    Ctrl+B a                Acknowledge latest pending alert
    Ctrl+B ?                Toggle help overlay
    Ctrl+B q                Detach without stopping duthubd
    Ctrl+B Ctrl+B           Send literal Ctrl+B (0x02) to DUT console
";

/// Parse command-line arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(iter: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = CliArgs::default();
    let mut it = iter.into_iter().map(Into::into);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "-h" | "--help" => {
                args.show_help = true;
                return Ok(args);
            }
            "--workdir" => {
                let val = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --workdir"))?;
                args.workdir = Some(PathBuf::from(val));
            }
            "--target" => {
                let val = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --target"))?;
                let addr = SshAddress::parse(&val)
                    .map_err(|err| anyhow::anyhow!("invalid --target '{val}': {err}"))?;
                args.target = Some(addr);
            }
            "--auth" => {
                let val = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --auth"))?;
                args.auth = match val.to_ascii_lowercase().as_str() {
                    "default" | "agent" => AuthMode::Default,
                    "key" | "keyfile" => AuthMode::Key,
                    "password" | "pass" => AuthMode::Password,
                    other => {
                        bail!("unsupported --auth mode '{other}' (expected default|key|password)")
                    }
                };
            }
            "--key" => {
                let val = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --key"))?;
                args.key_path = Some(PathBuf::from(val));
                args.auth = AuthMode::Key;
            }
            "--shell" => {
                let val = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --shell"))?;
                args.shell = match val.to_ascii_lowercase().as_str() {
                    "auto" => RemoteShell::Auto,
                    "posix" | "sh" | "bash" => RemoteShell::Posix,
                    "cmd" => RemoteShell::Cmd,
                    "powershell" | "pwsh" => RemoteShell::PowerShell,
                    other => {
                        bail!("unsupported --shell '{other}' (expected auto|posix|cmd|powershell)")
                    }
                };
            }
            "--remote-bin" => {
                let val = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --remote-bin"))?;
                args.remote_bin = Some(val);
            }
            "--dut" => {
                let val = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --dut"))?;
                args.dut = Some(val);
            }
            other => bail!("unknown argument '{other}' (pass --help for usage)"),
        }
    }
    if args.auth == AuthMode::Key && args.key_path.is_none() {
        bail!("--auth key requires --key <PATH>");
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_and_remote_cli_flags() {
        let local = parse_args(["--workdir", "/tmp/work", "--dut", "board-a"]).expect("local");
        assert_eq!(local.workdir, Some(PathBuf::from("/tmp/work")));
        assert_eq!(local.dut.as_deref(), Some("board-a"));
        assert!(local.target.is_none());

        let remote = parse_args([
            "--target",
            "ssh://linaro@192.168.1.105:2222",
            "--auth",
            "password",
            "--shell",
            "posix",
            "--remote-bin",
            "/home/linaro/.local/bin/duthubd",
        ])
        .expect("remote");
        let addr = remote.target.expect("target");
        assert_eq!(addr.host, "192.168.1.105");
        assert_eq!(addr.port, 2222);
        assert_eq!(addr.user.as_deref(), Some("linaro"));
        assert_eq!(remote.auth, AuthMode::Password);
        assert_eq!(remote.shell, RemoteShell::Posix);
        assert_eq!(
            remote.remote_bin.as_deref(),
            Some("/home/linaro/.local/bin/duthubd")
        );
    }

    #[test]
    fn rejects_invalid_flags_and_missing_key_path() {
        assert!(parse_args(["--auth", "key"]).is_err());
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["--shell", "fish"]).is_err());
    }
}
