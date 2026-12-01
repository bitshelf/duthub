//! Safe shell command rendering and language-agnostic remote shell detection
//! (`POSIX`, Windows `cmd.exe`, and Windows `PowerShell`).

use crate::hosts::RemoteShell;
use crate::secret::RemoteError;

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

fn validate_no_control_breaks(arg: &str) -> Result<(), RemoteError> {
    if arg.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err(RemoteError::Transport(
            "remote shell argument contains disallowed control or newline characters".into(),
        ));
    }
    Ok(())
}

/// Escape a single argument for POSIX `sh` using single quotes.
pub fn quote_posix(arg: &str) -> Result<String, RemoteError> {
    validate_no_control_breaks(arg)?;
    let escaped = arg.replace('\'', "'\\''");
    Ok(format!("'{escaped}'"))
}

/// Escape a single argument for Windows `PowerShell` using single quotes.
pub fn quote_powershell(arg: &str) -> Result<String, RemoteError> {
    validate_no_control_breaks(arg)?;
    let escaped = arg.replace('\'', "''");
    Ok(format!("'{escaped}'"))
}

/// Quote a single argument for Windows `cmd.exe` after rejecting shell metacharacters.
///
/// `cmd.exe` does not safely escape `""` or `%VAR%` inside double quotes and a
/// trailing `\` escapes the closing quote in `CommandLineToArgvW`, so any
/// argument containing `cmd.exe` metacharacters or a trailing backslash is rejected.
pub fn quote_cmd(arg: &str) -> Result<String, RemoteError> {
    validate_no_control_breaks(arg)?;
    if arg.ends_with('\\')
        || arg.bytes().any(|b| {
            matches!(
                b,
                b'"' | b'%' | b'!' | b'&' | b'|' | b'<' | b'>' | b'^' | b'(' | b')' | b';'
            )
        })
    {
        return Err(RemoteError::Transport(
            "remote cmd.exe argument contains disallowed metacharacters or trailing backslash"
                .into(),
        ));
    }
    Ok(format!("\"{arg}\""))
}

/// Render the `duthubd bridge` exec command line for `shell`.
///
/// When `remote_binary` is `None`:
/// - `Posix` checks `command -v duthubd`, `$HOME/.local/bin/duthubd`, and `/usr/local/bin/duthubd`.
/// - `Cmd` checks `duthubd.exe` on PATH, then `%LOCALAPPDATA%\duthub\duthubd.exe`, then `%USERPROFILE%\.local\bin\duthubd.exe`.
/// - `PowerShell` checks `Get-Command duthubd.exe` then `$env:LOCALAPPDATA\duthub\duthubd.exe` then `$HOME\.local\bin\duthubd.exe`.
pub fn render_bridge_command(
    shell: RemoteShell,
    remote_binary: Option<&str>,
    remote_workdir: Option<&str>,
    allow_autostart: bool,
) -> Result<String, RemoteError> {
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
                .collect::<Result<Vec<_>, _>>()?
                .join(" ");
            if let Some(bin) = remote_binary.map(str::trim).filter(|s| !s.is_empty()) {
                Ok(format!("exec {} {args_rendered}", quote_posix(bin)?))
            } else {
                Ok(format!(
                    "if command -v duthubd >/dev/null 2>&1; then exec duthubd {args_rendered}; \
                     elif [ -x \"$HOME/.local/bin/duthubd\" ]; then exec \"$HOME/.local/bin/duthubd\" {args_rendered}; \
                     elif [ -x /usr/local/bin/duthubd ]; then exec /usr/local/bin/duthubd {args_rendered}; \
                     else echo 'duthubd not found in PATH or ~/.local/bin' >&2; exit 127; fi"
                ))
            }
        }
        RemoteShell::Cmd => {
            let args_rendered = bridge_args
                .iter()
                .map(|a| quote_cmd(a))
                .collect::<Result<Vec<_>, _>>()?
                .join(" ");
            if let Some(bin) = remote_binary.map(str::trim).filter(|s| !s.is_empty()) {
                Ok(format!("{} {args_rendered}", quote_cmd(bin)?))
            } else {
                Ok(format!(
                    "where duthubd.exe >nul 2>nul && (duthubd.exe {args_rendered}) || \
                     (if exist \"%LOCALAPPDATA%\\duthub\\duthubd.exe\" (\"%LOCALAPPDATA%\\duthub\\duthubd.exe\" {args_rendered}) \
                      else if exist \"%USERPROFILE%\\.local\\bin\\duthubd.exe\" (\"%USERPROFILE%\\.local\\bin\\duthubd.exe\" {args_rendered}) \
                      else (echo duthubd.exe not found 1>&2 & exit /b 127))"
                ))
            }
        }
        RemoteShell::PowerShell => {
            let args_rendered = bridge_args
                .iter()
                .map(|a| quote_powershell(a))
                .collect::<Result<Vec<_>, _>>()?
                .join(" ");
            if let Some(bin) = remote_binary.map(str::trim).filter(|s| !s.is_empty()) {
                Ok(format!("& {} {args_rendered}", quote_powershell(bin)?))
            } else {
                Ok(format!(
                    "$b = Get-Command duthubd.exe -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source; \
                     if (-not $b -and (Test-Path \"$env:LOCALAPPDATA\\duthub\\duthubd.exe\")) {{ $b = \"$env:LOCALAPPDATA\\duthub\\duthubd.exe\" }}; \
                     if (-not $b -and (Test-Path \"$HOME\\.local\\bin\\duthubd.exe\")) {{ $b = \"$HOME\\.local\\bin\\duthubd.exe\" }}; \
                     if (-not $b) {{ [Console]::Error.WriteLine('duthubd.exe not found'); exit 127 }}; \
                     & $b {args_rendered}"
                ))
            }
        }
    }
}
