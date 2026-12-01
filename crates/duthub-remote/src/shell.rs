//! Safe shell command rendering and language-agnostic remote shell detection
//! (`POSIX`, Windows `cmd.exe`, and Windows `PowerShell`).

use crate::hosts::RemoteShell;

/// Single-RTT language-agnostic shell probe executed when `RemoteShell::Auto` is configured:
/// - `cmd.exe` expands `%COMSPEC%` (e.g. `C:\Windows\system32\cmd.exe $PSVersionTable.PSVersion`).
/// - `PowerShell` leaves `%COMSPEC%` literal and expands `$PSVersionTable.PSVersion` (contains digits).
/// - POSIX `sh`/`bash`/`zsh` leaves `%COMSPEC%` literal and expands `$PSVersionTable` to empty (`%COMSPEC% .PSVersion`).
pub const SHELL_PROBE_COMMAND: &str = "echo %COMSPEC% $PSVersionTable.PSVersion";

/// Classify the remote shell from stdout of [`SHELL_PROBE_COMMAND`].
#[must_use]
pub fn detect_shell_from_probe(stdout: &str) -> RemoteShell {
    let trimmed = stdout.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("cmd.exe") || lower.contains("\\windows\\") {
        return RemoteShell::Cmd;
    }
    // PowerShell emits either `%COMSPEC% 7.4.x` / `%COMSPEC% 5.1.x` or a table containing `Major` / `Minor`.
    if let Some(after) = trimmed.strip_prefix("%COMSPEC%") {
        let rest = after.trim();
        if rest.starts_with(|c: char| c.is_ascii_digit())
            || rest.contains("Major")
            || rest.contains("Minor")
        {
            return RemoteShell::PowerShell;
        }
    }
    RemoteShell::Posix
}

/// Escape a single argument for POSIX `sh` using single quotes.
#[must_use]
pub fn quote_posix(arg: &str) -> String {
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Escape a single argument for Windows `PowerShell` using single quotes.
#[must_use]
pub fn quote_powershell(arg: &str) -> String {
    let escaped = arg.replace('\'', "''");
    format!("'{escaped}'")
}

/// Escape a single argument for Windows `cmd.exe` using double quotes.
#[must_use]
pub fn quote_cmd(arg: &str) -> String {
    let sanitized = arg.replace('"', "\"\"");
    format!("\"{sanitized}\"")
}

/// Render the `duthubd bridge` exec command line for `shell`.
///
/// When `remote_binary` is `None`:
/// - `Posix` checks `command -v duthubd`, `$HOME/.local/bin/duthubd`, and `/usr/local/bin/duthubd`.
/// - `Cmd` checks `duthubd.exe` on PATH, then `%LOCALAPPDATA%\duthub\duthubd.exe`, then `%USERPROFILE%\.local\bin\duthubd.exe`.
/// - `PowerShell` checks `Get-Command duthubd.exe` then `$env:LOCALAPPDATA\duthub\duthubd.exe` then `$HOME\.local\bin\duthubd.exe`.
#[must_use]
pub fn render_bridge_command(
    shell: RemoteShell,
    remote_binary: Option<&str>,
    remote_workdir: Option<&str>,
    allow_autostart: bool,
) -> String {
    let mut bridge_args: Vec<String> = vec!["bridge".to_owned()];
    if let Some(dir) = remote_workdir.map(str::trim).filter(|s| !s.is_empty()) {
        bridge_args.push("--workdir".to_owned());
        bridge_args.push(dir.to_owned());
    }
    if !allow_autostart {
        bridge_args.push("--no-autostart".to_owned());
    }

    match shell {
        RemoteShell::Posix | RemoteShell::Auto => {
            let args_rendered = bridge_args
                .iter()
                .map(|a| quote_posix(a))
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(bin) = remote_binary.map(str::trim).filter(|s| !s.is_empty()) {
                format!("exec {} {args_rendered}", quote_posix(bin))
            } else {
                format!(
                    "if command -v duthubd >/dev/null 2>&1; then exec duthubd {args_rendered}; \
                     elif [ -x \"$HOME/.local/bin/duthubd\" ]; then exec \"$HOME/.local/bin/duthubd\" {args_rendered}; \
                     elif [ -x /usr/local/bin/duthubd ]; then exec /usr/local/bin/duthubd {args_rendered}; \
                     else echo 'duthubd not found in PATH or ~/.local/bin' >&2; exit 127; fi"
                )
            }
        }
        RemoteShell::Cmd => {
            let args_rendered = bridge_args
                .iter()
                .map(|a| quote_cmd(a))
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(bin) = remote_binary.map(str::trim).filter(|s| !s.is_empty()) {
                format!("{} {args_rendered}", quote_cmd(bin))
            } else {
                format!(
                    "where duthubd.exe >nul 2>nul && (duthubd.exe {args_rendered}) || \
                     (if exist \"%LOCALAPPDATA%\\duthub\\duthubd.exe\" (\"%LOCALAPPDATA%\\duthub\\duthubd.exe\" {args_rendered}) \
                      else if exist \"%USERPROFILE%\\.local\\bin\\duthubd.exe\" (\"%USERPROFILE%\\.local\\bin\\duthubd.exe\" {args_rendered}) \
                      else (echo duthubd.exe not found 1>&2 & exit /b 127))"
                )
            }
        }
        RemoteShell::PowerShell => {
            let args_rendered = bridge_args
                .iter()
                .map(|a| quote_powershell(a))
                .collect::<Vec<_>>()
                .join(" ");
            if let Some(bin) = remote_binary.map(str::trim).filter(|s| !s.is_empty()) {
                format!("& {} {args_rendered}", quote_powershell(bin))
            } else {
                format!(
                    "$b = Get-Command duthubd.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source; \
                     if (-not $b -and (Test-Path \"$env:LOCALAPPDATA\\duthub\\duthubd.exe\")) {{ $b = \"$env:LOCALAPPDATA\\duthub\\duthubd.exe\" }}; \
                     if (-not $b -and (Test-Path \"$HOME\\.local\\bin\\duthubd.exe\")) {{ $b = \"$HOME\\.local\\bin\\duthubd.exe\" }}; \
                     if (-not $b) {{ [Console]::Error.WriteLine('duthubd.exe not found'); exit 127 }}; \
                     & $b {args_rendered}"
                )
            }
        }
    }
}
