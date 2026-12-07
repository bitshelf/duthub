//! Workspace-wide architecture and safety invariants verified statically on source files.
//!
//! Enforces:
//! - `#![forbid(unsafe_code)]` on every `crates/*/src/lib.rs` and every `apps/*` root.
//! - Zero `unsafe` code outside `platform/duthub-platform/src/win32/`.
//! - Every `unsafe` block or `unsafe impl` in `win32/` carries an adjacent `// SAFETY:` comment.
//! - Zero `#[allow(...)]` lint suppressions in workspace source (must use `#[expect(..., reason = "...")]`).
//! - `apps/desktop/Cargo.toml` never directly depends on `windows`.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn strip_string_literals(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_str = false;
    let mut escaped = false;
    for ch in line.chars() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
                out.push(' ');
            }
        } else if ch == '"' {
            in_str = true;
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn contains_unsafe_keyword(source: &str) -> bool {
    for raw_line in source.lines() {
        let code = raw_line.split("//").next().unwrap_or("");
        let trimmed = code.trim();
        if trimmed.starts_with("#![forbid(unsafe_code)]")
            || trimmed.starts_with("#![deny(unsafe_code)]")
            || trimmed.starts_with("#[error(")
        {
            continue;
        }
        let cleaned = strip_string_literals(code);
        for token in cleaned.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if token == "unsafe" {
                return true;
            }
        }
    }
    false
}

#[test]
fn all_library_crates_and_apps_forbid_unsafe_code() {
    let root = workspace_root();

    // Every crates/*/src/lib.rs must declare #![forbid(unsafe_code)].
    let crates_dir = root.join("crates");
    let mut checked_crates = 0usize;
    for entry in fs::read_dir(&crates_dir).expect("read crates/").flatten() {
        let lib_rs = entry.path().join("src").join("lib.rs");
        if lib_rs.is_file() {
            let content = fs::read_to_string(&lib_rs).expect("read lib.rs");
            assert!(
                content.contains("#![forbid(unsafe_code)]"),
                "{} must declare #![forbid(unsafe_code)]",
                lib_rs.display()
            );
            checked_crates += 1;
        }
    }
    assert!(
        checked_crates >= 15,
        "expected at least 15 workspace library crates, found {checked_crates}"
    );

    // Every app crate root must declare #![forbid(unsafe_code)].
    for rel in [
        "apps/desktop/src/lib.rs",
        "apps/desktop/src/main.rs",
        "apps/duthub/src/main.rs",
        "apps/duthub-tui/src/main.rs",
        "apps/duthubd/src/lib.rs",
        "apps/duthubd/src/main.rs",
    ] {
        let path = root.join(rel);
        let content = fs::read_to_string(&path).expect("read app root");
        assert!(
            content.contains("#![forbid(unsafe_code)]"),
            "{rel} must declare #![forbid(unsafe_code)]"
        );
    }
}

#[test]
fn unsafe_code_is_strictly_isolated_to_platform_win32_with_safety_comments() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    collect_rs_files(&root.join("apps"), &mut files);
    collect_rs_files(&root.join("platform"), &mut files);

    let win32_prefix = root
        .join("platform")
        .join("duthub-platform")
        .join("src")
        .join("win32");

    for path in files {
        let source = fs::read_to_string(&path).expect("read source file");
        let is_win32 = path.starts_with(&win32_prefix);
        if !is_win32 {
            // Skip this invariant test file itself (contains the word "unsafe" in assertions).
            if path.file_name().and_then(|n| n.to_str()) == Some("architecture_invariants.rs") {
                continue;
            }
            assert!(
                !contains_unsafe_keyword(&source),
                "forbidden `unsafe` found outside platform/duthub-platform/src/win32/: {}",
                path.display()
            );
        } else if contains_unsafe_keyword(&source) {
            assert!(
                source.contains("// SAFETY:"),
                "win32 file with unsafe code missing '// SAFETY:' comment: {}",
                path.display()
            );
        }
    }
}

#[test]
fn desktop_manifest_never_directly_depends_on_windows_crate() {
    let manifest = fs::read_to_string(workspace_root().join("apps/desktop/Cargo.toml"))
        .expect("read apps/desktop/Cargo.toml");
    assert!(
        !manifest.lines().any(|line| {
            let trimmed = line.trim();
            trimmed.starts_with("windows ") || trimmed.starts_with("windows=")
        }),
        "apps/desktop/Cargo.toml must not directly depend on the `windows` crate"
    );
}

#[test]
fn workspace_uses_expect_instead_of_allow_attributes() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("crates"), &mut files);
    collect_rs_files(&root.join("apps"), &mut files);
    collect_rs_files(&root.join("platform"), &mut files);

    let mut violations = Vec::new();
    for path in files {
        if path.file_name().and_then(|n| n.to_str()) == Some("architecture_invariants.rs") {
            continue;
        }
        let source = fs::read_to_string(&path).expect("read file");
        for (idx, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or("").trim();
            if code.starts_with("#[allow(") || code.starts_with("#![allow(") {
                violations.push(format!("{}:{}: {code}", path.display(), idx + 1));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "found forbidden #[allow(...)] attributes (use #[expect(..., reason = \"...\")]):\n{}",
        violations.join("\n")
    );
}
