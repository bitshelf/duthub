//! Project-local launcher for the tools pinned in `[workspace.metadata.bin]`.

#![forbid(unsafe_code)]

fn main() {
    if let Err(error) = cargo_run_bin::cli::run() {
        eprintln!("cargo-bin failed: {error}");
        std::process::exit(1);
    }
}
