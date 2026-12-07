//! Pure-Rust workspace automation tasks (`cargo xtask`).

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const SELF_TEST_MARKER: &str = "SELF-TEST OK:";
const DEFAULT_WINDOWS_BUILD_JOBS: &str = "4";
const SPECIFY_GIT_URL: &str = "git+https://github.com/github/spec-kit.git";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Task {
    Help,
    Check { desktop_self_test: bool },
    SelfTest,
    Setup,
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
    "Usage:\n  cargo xtask setup\n  cargo xtask setup-sdd\n  cargo xtask check [--desktop-self-test]\n  cargo xtask self-test\n  cargo xtask --help"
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
            setup_sdd(&cargo, &root, jobs.as_deref())?;
            run_cargo(&cargo, &root, jobs.as_deref(), &["bin", "--install"])?;
            println!("XTASK SETUP OK");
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
    use super::{Task, parse_args, verify_self_test_output};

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
}
