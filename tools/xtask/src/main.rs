//! Pure-Rust workspace automation tasks (`cargo xtask`).

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const SELF_TEST_MARKER: &str = "SELF-TEST OK:";
const DEFAULT_WINDOWS_BUILD_JOBS: &str = "4";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Task {
    Help,
    Check { desktop_self_test: bool },
    SelfTest,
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
    "Usage:\n  cargo xtask check [--desktop-self-test]\n  cargo xtask self-test\n  cargo xtask --help"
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

fn run_task(task: Task) -> Result<(), String> {
    let root = workspace_root();
    let cargo = cargo_bin();
    let jobs = build_jobs();

    match task {
        Task::Help => {
            println!("{}", usage());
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
