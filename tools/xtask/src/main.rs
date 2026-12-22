//! Pure-Rust workspace automation tasks (`cargo xtask`).

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use sha2::{Digest as _, Sha256};

const SELF_TEST_MARKER: &str = "SELF-TEST OK:";
const DEFAULT_WINDOWS_BUILD_JOBS: &str = "4";
const ZIG_VERSION: &str = "0.17.0";
const DEFAULT_ZIG_DOWNLOAD_BASE: &str = "https://ziglang.org/download";
const SPECIFY_GIT_URL: &str = "git+https://github.com/github/spec-kit.git";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZigSpec {
    archive: &'static str,
    root_dir: &'static str,
    sha256: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Task {
    Help,
    Check { desktop_self_test: bool },
    SelfTest,
    Setup,
    SetupZig,
    SetupSdd,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let task = match parse_args(&args) {
        Ok(task) => task,
        Err(message) => {
            eprintln!("xtask: {message}");
            eprintln!("{}", usage());
            return ExitCode::from(2);
        }
    };

    match run_task(task) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("xtask: {message}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> &'static str {
    "Usage:\n  cargo xtask setup\n  cargo xtask setup-zig\n  cargo xtask setup-sdd\n  cargo xtask check [--desktop-self-test]\n  cargo xtask self-test\n  cargo xtask --help"
}

fn parse_args<S: AsRef<str>>(args: &[S]) -> Result<Task, String> {
    let items: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    match items.as_slice() {
        [] | ["help" | "--help" | "-h"] => Ok(Task::Help),
        ["check"] => Ok(Task::Check {
            desktop_self_test: false,
        }),
        ["check", "--desktop-self-test" | "--self-test"] => Ok(Task::Check {
            desktop_self_test: true,
        }),
        ["self-test"] => Ok(Task::SelfTest),
        ["setup"] => Ok(Task::Setup),
        ["setup-zig"] => Ok(Task::SetupZig),
        ["setup-sdd"] => Ok(Task::SetupSdd),
        _ => Err(format!("unsupported arguments: {}", items.join(" "))),
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("tools/xtask has two parent directories")
        .to_path_buf()
}

fn cargo_bin() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

fn build_jobs() -> Option<String> {
    if let Ok(explicit) = std::env::var("CARGO_BUILD_JOBS") {
        return Some(explicit);
    }
    cfg!(windows).then(|| DEFAULT_WINDOWS_BUILD_JOBS.to_owned())
}

fn zig_exe_name() -> &'static str {
    if cfg!(windows) { "zig.exe" } else { "zig" }
}

fn zig_install_dir(root: &Path) -> PathBuf {
    root.join(".tools").join("zig").join("current")
}

fn zig_minor_prefix(version: &str) -> String {
    let mut parts = version.split('.');
    match (parts.next(), parts.next()) {
        (Some(major), Some(minor)) => format!("{major}.{minor}."),
        _ => format!("{version}."),
    }
}

fn zig_release_spec(os: &str, arch: &str) -> Result<ZigSpec, String> {
    match (os, arch) {
        ("windows", "x86_64") => Ok(ZigSpec {
            archive: "zig-x86_64-windows-0.17.0.zip",
            root_dir: "zig-x86_64-windows-0.17.0",
            sha256: "b5663f69581dcf391293fbf16c06cb80d81d806545ce618b4d0bab7f0eb8c428",
        }),
        ("windows", "aarch64") => Ok(ZigSpec {
            archive: "zig-aarch64-windows-0.17.0.zip",
            root_dir: "zig-aarch64-windows-0.17.0",
            sha256: "0a59d91fa1cb40cf068e9b0954434ce973500c7a2ea749f1e01af62cdab52d26",
        }),
        ("linux", "x86_64") => Ok(ZigSpec {
            archive: "zig-x86_64-linux-0.17.0.tar.xz",
            root_dir: "zig-x86_64-linux-0.17.0",
            sha256: "1cbe9df9f27e6b78d14ccbca43b6703a404ef79ef1c463de901d7f088d4e2026",
        }),
        ("linux", "aarch64") => Ok(ZigSpec {
            archive: "zig-aarch64-linux-0.17.0.tar.xz",
            root_dir: "zig-aarch64-linux-0.17.0",
            sha256: "9e8d11661d4ae3bd57702a3832781e23ad151dde5798e16a5ccd503f65234ff8",
        }),
        ("macos", "x86_64") => Ok(ZigSpec {
            archive: "zig-x86_64-macos-0.17.0.tar.xz",
            root_dir: "zig-x86_64-macos-0.17.0",
            sha256: "4f9a1c5269aa17ebda5e6d3c2b89d6cbf36f7d2b22a0306e9ab98f25f95529c6",
        }),
        ("macos", "aarch64") => Ok(ZigSpec {
            archive: "zig-aarch64-macos-0.17.0.tar.xz",
            root_dir: "zig-aarch64-macos-0.17.0",
            sha256: "b607e9b9234790a008116ae5bdb71c6243b84b9fb42a53a9e70fde41c06c536a",
        }),
        _ => Err(format!(
            "unsupported host platform for Zig {ZIG_VERSION}: os={os}, arch={arch}"
        )),
    }
}

fn format_sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(format_sha256_hex(&hasher.finalize()))
}

fn zig_version_of(bin: &Path) -> Option<String> {
    let output = Command::new(bin).arg("version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn resolve_zig(root: &Path) -> Option<PathBuf> {
    if std::env::var_os("ZIG").is_some_and(|val| !val.is_empty()) {
        return None;
    }
    let minor_prefix = zig_minor_prefix(ZIG_VERSION);
    if zig_version_of(Path::new("zig")).is_some_and(|ver| ver.starts_with(&minor_prefix)) {
        return None;
    }
    let local = zig_install_dir(root).join(zig_exe_name());
    if local.is_file() && zig_version_of(&local).as_deref() == Some(ZIG_VERSION) {
        Some(local)
    } else {
        None
    }
}

fn download_archive(url: &str, archive: &Path) -> Result<(), String> {
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    let status = Command::new(curl)
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(archive)
        .arg(url)
        .status()
        .map_err(|err| format!("failed to execute {curl}: {err}"))?;
    if !status.success() {
        return Err(format!("download failed from {url} (exit {status})"));
    }
    Ok(())
}

fn extract_archive(archive: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest)
        .map_err(|err| format!("failed to create {}: {err}", dest.display()))?;
    if cfg!(windows) {
        let tar_status = Command::new("tar.exe")
            .arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(dest)
            .status();
        if tar_status.is_ok_and(|s| s.success()) {
            return Ok(());
        }
        let script = format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            archive.display().to_string().replace('\'', "''"),
            dest.display().to_string().replace('\'', "''"),
        );
        let ps_status = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .status()
            .map_err(|err| format!("failed to execute powershell Expand-Archive: {err}"))?;
        if !ps_status.success() {
            return Err(format!(
                "failed to extract {} (exit {ps_status})",
                archive.display()
            ));
        }
        Ok(())
    } else {
        let status = Command::new("tar")
            .arg("-xJf")
            .arg(archive)
            .arg("-C")
            .arg(dest)
            .status()
            .map_err(|err| format!("failed to execute tar: {err}"))?;
        if !status.success() {
            return Err(format!(
                "failed to extract {} (exit {status})",
                archive.display()
            ));
        }
        Ok(())
    }
}

fn setup_zig(root: &Path) -> Result<PathBuf, String> {
    let install_dir = zig_install_dir(root);
    let zig_bin = install_dir.join(zig_exe_name());
    if zig_bin.is_file() && zig_version_of(&zig_bin).as_deref() == Some(ZIG_VERSION) {
        println!("ZIG READY: {}", zig_bin.display());
        return Ok(zig_bin);
    }

    let spec = zig_release_spec(std::env::consts::OS, std::env::consts::ARCH)?;
    let mirror = std::env::var("ZIG_MIRROR")
        .ok()
        .map(|s| s.trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{DEFAULT_ZIG_DOWNLOAD_BASE}/{ZIG_VERSION}"));
    let url = format!("{mirror}/{}", spec.archive);

    let parent = root.join(".tools").join("zig");
    fs::create_dir_all(&parent)
        .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    let tmp = parent.join(format!(".tmp-{}", std::process::id()));
    if tmp.exists() {
        let _ = fs::remove_dir_all(&tmp);
    }
    fs::create_dir_all(&tmp).map_err(|err| format!("failed to create {}: {err}", tmp.display()))?;

    let result = (|| -> Result<PathBuf, String> {
        let archive = tmp.join(spec.archive);
        println!("Downloading Zig {ZIG_VERSION} from {url}...");
        download_archive(&url, &archive)?;

        let actual = sha256_file_hex(&archive)?;
        if actual != spec.sha256 {
            return Err(format!(
                "SHA-256 mismatch for {}: expected {}, got {actual}",
                spec.archive, spec.sha256
            ));
        }
        println!("Verified SHA-256 for {}", spec.archive);

        let extract_dir = tmp.join("extract");
        extract_archive(&archive, &extract_dir)?;

        let extracted_root = extract_dir.join(spec.root_dir);
        if !extracted_root.is_dir() {
            return Err(format!(
                "expected extracted directory {} was not found",
                extracted_root.display()
            ));
        }

        if install_dir.exists() {
            fs::remove_dir_all(&install_dir)
                .map_err(|err| format!("failed to clear {}: {err}", install_dir.display()))?;
        }
        fs::rename(&extracted_root, &install_dir).map_err(|err| {
            format!(
                "failed to move {} to {}: {err}",
                extracted_root.display(),
                install_dir.display()
            )
        })?;

        let version = zig_version_of(&zig_bin)
            .ok_or_else(|| format!("installed Zig binary failed to run: {}", zig_bin.display()))?;
        if version != ZIG_VERSION {
            return Err(format!(
                "installed Zig reported version {version}, expected {ZIG_VERSION}"
            ));
        }
        println!("ZIG READY: {}", zig_bin.display());
        Ok(zig_bin)
    })();

    let _ = fs::remove_dir_all(&tmp);
    result
}

fn command_succeeds(program: &Path, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .status()
        .is_ok_and(|status| status.success())
}

fn specify_exe_candidates(root: &Path) -> [PathBuf; 3] {
    let base = root.join(".tools").join("specify");
    if cfg!(windows) {
        [
            base.join("bin").join("specify.exe"),
            base.join("venv").join("Scripts").join("specify.exe"),
            base.join("bin").join("specify"),
        ]
    } else {
        [
            base.join("bin").join("specify"),
            base.join("venv").join("bin").join("specify"),
            base.join("venv").join("Scripts").join("specify.exe"),
        ]
    }
}

fn find_local_specify(root: &Path) -> Option<PathBuf> {
    specify_exe_candidates(root)
        .into_iter()
        .find(|path| path.is_file() && command_succeeds(path, &["version"]))
}

fn install_specify_local(root: &Path) -> Result<PathBuf, String> {
    if let Some(existing) = find_local_specify(root) {
        println!("SPECIFY READY: {}", existing.display());
        return Ok(existing);
    }

    let base = root.join(".tools").join("specify");
    fs::create_dir_all(&base)
        .map_err(|err| format!("failed to create {}: {err}", base.display()))?;

    let uv_bin = Path::new("uv");
    if command_succeeds(uv_bin, &["--version"]) {
        let tools_dir = base.join("tools");
        let bin_dir = base.join("bin");
        fs::create_dir_all(&tools_dir)
            .map_err(|err| format!("failed to create {}: {err}", tools_dir.display()))?;
        fs::create_dir_all(&bin_dir)
            .map_err(|err| format!("failed to create {}: {err}", bin_dir.display()))?;
        println!(
            "Installing GitHub Spec Kit (specify-cli) into {}...",
            base.display()
        );
        let status = Command::new(uv_bin)
            .args(["tool", "install", "specify-cli", "--from", SPECIFY_GIT_URL])
            .env("UV_TOOL_DIR", &tools_dir)
            .env("UV_TOOL_BIN_DIR", &bin_dir)
            .status()
            .map_err(|err| format!("failed to execute uv: {err}"))?;
        if !status.success() {
            return Err(format!("uv tool install specify-cli exited with {status}"));
        }
        let installed = find_local_specify(root).ok_or_else(|| {
            format!(
                "specify binary was not usable under {} after uv install",
                bin_dir.display()
            )
        })?;
        println!("SPECIFY READY: {}", installed.display());
        return Ok(installed);
    }

    let python = ["python3", "python"]
        .into_iter()
        .find(|name| command_succeeds(Path::new(name), &["--version"]))
        .ok_or_else(|| {
            "neither `uv` nor `python` was found on PATH; install `uv` (https://docs.astral.sh/uv/) and re-run `cargo xtask setup-sdd`"
                .to_owned()
        })?;
    let venv_dir = base.join("venv");
    println!(
        "Creating virtual environment for GitHub Spec Kit in {}...",
        venv_dir.display()
    );
    let venv_status = Command::new(python)
        .args(["-m", "venv"])
        .arg(&venv_dir)
        .status()
        .map_err(|err| format!("failed to execute {python} -m venv: {err}"))?;
    if !venv_status.success() {
        return Err(format!("{python} -m venv exited with {venv_status}"));
    }
    let venv_python = if cfg!(windows) {
        venv_dir.join("Scripts").join("python.exe")
    } else {
        venv_dir.join("bin").join("python")
    };
    let pip_status = Command::new(&venv_python)
        .args(["-m", "pip", "install", SPECIFY_GIT_URL])
        .status()
        .map_err(|err| format!("failed to execute {}: {err}", venv_python.display()))?;
    if !pip_status.success() {
        return Err(format!("pip install specify-cli exited with {pip_status}"));
    }
    let installed = find_local_specify(root).ok_or_else(|| {
        format!(
            "specify binary was not usable under {} after pip install",
            venv_dir.display()
        )
    })?;
    println!("SPECIFY READY: {}", installed.display());
    Ok(installed)
}

fn setup_sdd(cargo: &OsString, root: &Path, jobs: Option<&str>) -> Result<(), String> {
    // 1. RustBot CLI (project-local .bin/) and gitignored .agents/ skill packs.
    run_cargo(cargo, root, jobs, &["bin", "rust-bot", "--version"])?;
    let meta = root.join(".agents").join("rustbot-init.meta");
    let skill = root
        .join(".agents")
        .join("skills")
        .join("using-rustbot")
        .join("SKILL.md");
    if !meta.is_file() || !skill.is_file() {
        run_cargo(cargo, root, jobs, &["bin", "rust-bot", "install"])?;
        run_cargo(
            cargo,
            root,
            jobs,
            &[
                "bin",
                "rust-bot",
                "init",
                "--icode",
                "--project",
                "--skip-mcp",
                "--quiet",
            ],
        )?;
    }
    println!("RUSTBOT READY: {}", root.join(".agents").display());

    // 2. BotGate CLI (project-local .bin/).
    run_cargo(cargo, root, jobs, &["bin", "bot-gate", "--version"])?;
    println!("BOT-GATE READY");

    // 3. GitHub Spec Kit CLI (project-local .tools/specify/).
    // Do not run `specify init --force`: `.specify/` and `.agents/skills/speckit-*/`
    // are tracked in Git and customized for `.specify/specs/`.
    install_specify_local(root)?;
    Ok(())
}

fn run_task(task: Task) -> Result<(), String> {
    let root = workspace_root();
    let cargo = cargo_bin();
    let jobs = build_jobs();

    match task {
        Task::Help => {
            println!("{}", usage());
            Ok(())
        }
        Task::Setup => {
            setup_zig(&root)?;
            setup_sdd(&cargo, &root, jobs.as_deref())?;
            run_cargo(&cargo, &root, jobs.as_deref(), &["bin", "--install"])?;
            println!("XTASK SETUP OK");
            Ok(())
        }
        Task::SetupZig => {
            setup_zig(&root)?;
            Ok(())
        }
        Task::SetupSdd => {
            setup_sdd(&cargo, &root, jobs.as_deref())?;
            Ok(())
        }
        Task::Check { desktop_self_test } => {
            if let Some(ref jobs_val) = jobs {
                println!("cargo build jobs: {jobs_val}");
            }
            let total = if desktop_self_test { 4 } else { 3 };

            println!("[1/{total}] cargo fmt --all --check");
            run_cargo(&cargo, &root, jobs.as_deref(), &["fmt", "--all", "--check"])?;

            println!(
                "[2/{total}] cargo clippy --workspace --all-targets --all-features -- -D warnings"
            );
            run_cargo(
                &cargo,
                &root,
                jobs.as_deref(),
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--all-features",
                    "--",
                    "-D",
                    "warnings",
                ],
            )?;

            println!("[3/{total}] cargo test --workspace --quiet");
            run_cargo(
                &cargo,
                &root,
                jobs.as_deref(),
                &["test", "--workspace", "--quiet"],
            )?;

            if desktop_self_test {
                println!("[4/{total}] desktop self-test");
                run_self_test(&cargo, &root, jobs.as_deref())?;
            }

            println!("XTASK CHECK OK");
            Ok(())
        }
        Task::SelfTest => run_self_test(&cargo, &root, jobs.as_deref()),
    }
}

fn run_cargo(
    cargo: &OsString,
    root: &Path,
    jobs: Option<&str>,
    args: &[&str],
) -> Result<(), String> {
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root).args(args);
    if let Some(jobs_val) = jobs {
        cmd.env("CARGO_BUILD_JOBS", jobs_val);
    }
    if let Some(zig) = resolve_zig(root) {
        cmd.env("ZIG", zig);
    }
    let status = cmd
        .status()
        .map_err(|err| format!("failed to run cargo {}: {err}", args.join(" ")))?;
    if !status.success() {
        return Err(format!(
            "command `cargo {}` exited with {status}",
            args.join(" ")
        ));
    }
    Ok(())
}

fn run_self_test(cargo: &OsString, root: &Path, jobs: Option<&str>) -> Result<(), String> {
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root)
        .args(["run", "-q", "--", "--self-test"]);
    if let Some(jobs_val) = jobs {
        cmd.env("CARGO_BUILD_JOBS", jobs_val);
    }
    if let Some(zig) = resolve_zig(root) {
        cmd.env("ZIG", zig);
    }
    let output = cmd
        .output()
        .map_err(|err| format!("failed to run desktop self-test: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.is_empty() {
        print!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    if !output.status.success() {
        return Err(format!("desktop self-test exited with {}", output.status));
    }
    verify_self_test_output(&stdout)
}

fn verify_self_test_output(stdout: &str) -> Result<(), String> {
    if stdout.contains(SELF_TEST_MARKER) {
        Ok(())
    } else {
        Err(format!(
            "desktop self-test did not report '{SELF_TEST_MARKER}'"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Task, format_sha256_hex, parse_args, verify_self_test_output, zig_minor_prefix,
        zig_release_spec,
    };

    #[test]
    fn parse_args_covers_supported_commands() {
        assert_eq!(parse_args::<&str>(&[]), Ok(Task::Help));
        assert_eq!(parse_args(&["--help"]), Ok(Task::Help));
        assert_eq!(parse_args(&["-h"]), Ok(Task::Help));
        assert_eq!(parse_args(&["help"]), Ok(Task::Help));
        assert_eq!(
            parse_args(&["check"]),
            Ok(Task::Check {
                desktop_self_test: false,
            })
        );
        assert_eq!(
            parse_args(&["check", "--desktop-self-test"]),
            Ok(Task::Check {
                desktop_self_test: true,
            })
        );
        assert_eq!(
            parse_args(&["check", "--self-test"]),
            Ok(Task::Check {
                desktop_self_test: true,
            })
        );
        assert_eq!(parse_args(&["self-test"]), Ok(Task::SelfTest));
        assert_eq!(parse_args(&["setup"]), Ok(Task::Setup));
        assert_eq!(parse_args(&["setup-zig"]), Ok(Task::SetupZig));
        assert_eq!(parse_args(&["setup-sdd"]), Ok(Task::SetupSdd));
        assert!(parse_args(&["unknown"]).is_err());
        assert!(parse_args(&["check", "--bogus"]).is_err());
    }

    #[test]
    fn verify_self_test_output_requires_marker() {
        assert!(
            verify_self_test_output("SELF-TEST OK: 19 frames · ipc seq=16 · duthub v0.2.0").is_ok()
        );
        assert!(verify_self_test_output("duthub started cleanly").is_err());
    }

    #[test]
    fn zig_release_spec_covers_all_supported_hosts() {
        let supported = [
            ("windows", "x86_64", "zig-x86_64-windows-0.17.0.zip"),
            ("windows", "aarch64", "zig-aarch64-windows-0.17.0.zip"),
            ("linux", "x86_64", "zig-x86_64-linux-0.17.0.tar.xz"),
            ("linux", "aarch64", "zig-aarch64-linux-0.17.0.tar.xz"),
            ("macos", "x86_64", "zig-x86_64-macos-0.17.0.tar.xz"),
            ("macos", "aarch64", "zig-aarch64-macos-0.17.0.tar.xz"),
        ];
        for (os, arch, archive) in supported {
            let spec = zig_release_spec(os, arch).expect("supported host");
            assert_eq!(spec.archive, archive);
            assert_eq!(spec.sha256.len(), 64);
        }
        assert!(zig_release_spec("freebsd", "x86_64").is_err());
    }

    #[test]
    fn format_sha256_hex_outputs_lowercase_hex() {
        assert_eq!(format_sha256_hex(&[0x00, 0xab, 0xcd, 0xff]), "00abcdff");
    }

    #[test]
    fn zig_minor_prefix_extracts_major_and_minor() {
        assert_eq!(zig_minor_prefix("0.17.0"), "0.17.");
        assert_eq!(zig_minor_prefix("0.18.1-dev.123"), "0.18.");
    }
}
