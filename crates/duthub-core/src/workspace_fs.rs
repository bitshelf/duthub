//! Capability-confined virtual `/` filesystem rooted at duthub's workspace directory.
//!
//! To remote/local MCP agents, the active working directory (`workDir`) is exposed
//! strictly as virtual `/`. Dot-entries (`.duthub`, `.duthub-dut-id`, `.duthub-domain-id`),
//! symlinks, Windows reparse points, Windows drive/UNC/ADS prefixes, reserved device
//! names, and traversal segments (`..`) are rejected or omitted.
//! Top-level DUT folders are checked against `.duthub-dut-id` via `allow_dut`.
//! Folders under `/domains/` are checked against `.duthub-domain-id` via `allow_domain`.

#![forbid(unsafe_code)]

use std::io::{self, ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};

use crate::domain_artifacts::{DOMAIN_OWNER_MARKER, DOMAINS_DIR};
use crate::dut_artifacts::{plain, public_filename};

const DUT_OWNER_MARKER: &str = ".duthub-dut-id";
const MAX_VIRTUAL_PATH_LEN: usize = 4096;
const MAX_WORKSPACE_LIST_ENTRIES: usize = 2000;
const MAX_TEXT_READ_BYTES: usize = 256 * 1024;
const DEFAULT_TEXT_READ_BYTES: usize = 64 * 1024;

/// Access confinement policy for virtual `/` workspace operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceRootPolicy {
    /// Built-in `root` domain: unowned root files/folders, authorized DUT folders,
    /// and authorized `/domains/*`.
    RootDomain,
    /// Non-root domain: only authorized DUT folders and authorized `/domains/*`.
    DomainScoped,
    /// Single-DUT endpoint: only that DUT's folder and authorized ancestor `/domains/*`.
    DutScoped,
}

/// Entry kind returned by [`list_dir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WorkspaceEntryKind {
    Dir,
    File,
}

/// Metadata entry for a directory child under the virtual `/` workspace root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEntry {
    /// Virtual POSIX path starting with `/`, e.g. `"/BoardA/misc/notes.txt"`.
    pub path: String,
    /// Terminal entry name.
    pub name: String,
    pub kind: WorkspaceEntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_unix_ms: Option<u64>,
}

/// Paginated UTF-8 text chunk read from a file under virtual `/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTextChunk {
    pub path: String,
    pub encoding: String,
    pub offset: u64,
    pub bytes_read: u64,
    pub total_bytes: u64,
    pub eof: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u64>,
    pub text: String,
}

/// Parse and validate a virtual POSIX path relative to the workspace root `/`.
pub fn parse_virtual_path(raw: &str) -> io::Result<Vec<&str>> {
    if raw.len() > MAX_VIRTUAL_PATH_LEN
        || raw.contains(['\\', ':'])
        || raw.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid virtual workspace path",
        ));
    }
    if raw.is_empty() || raw == "/" {
        return Ok(Vec::new());
    }
    if raw.starts_with("//") {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "empty virtual path segment is not allowed",
        ));
    }
    let trimmed = raw.strip_prefix('/').unwrap_or(raw);
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut segments = Vec::new();
    for seg in trimmed.split('/') {
        if !public_filename(seg) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid virtual workspace path segment",
            ));
        }
        segments.push(seg);
    }
    Ok(segments)
}

/// Format validated virtual path segments as a canonical `/`-rooted POSIX path.
#[must_use]
pub fn canonical_virtual_path(segments: &[&str]) -> String {
    if segments.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", segments.join("/"))
    }
}

fn cap_mtime_unix_ms(meta: &cap_std::fs::Metadata) -> Option<u64> {
    meta.modified().ok().and_then(|ts| {
        ts.into_std()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    })
}

fn read_folder_marker(parent: &Dir, child: &str, marker: &str) -> io::Result<Option<String>> {
    let dir_meta = parent.symlink_metadata(child)?;
    if !dir_meta.is_dir() || !plain(&dir_meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "directory entry must be a plain folder",
        ));
    }
    let dir = parent.open_dir(child)?;
    let owner_meta = match dir.symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !owner_meta.is_file() || !plain(&owner_meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "invalid ownership marker",
        ));
    }
    let mut raw = String::new();
    dir.open(marker)?.take(256).read_to_string(&mut raw)?;
    let trimmed = raw.trim().to_owned();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "empty ownership marker",
        ));
    }
    Ok(Some(trimmed))
}

fn is_domains_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(DOMAINS_DIR)
}

fn check_top_dir_access(
    root_dir: &Dir,
    top_dir: &str,
    policy: WorkspaceRootPolicy,
    allow_dut: &dyn Fn(&str) -> bool,
) -> io::Result<()> {
    if is_domains_dir_name(top_dir) {
        return Ok(());
    }
    match read_folder_marker(root_dir, top_dir, DUT_OWNER_MARKER)? {
        Some(owner_dut) if !allow_dut(&owner_dut) => Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "DUT directory is not authorized for this credential",
        )),
        None if policy != WorkspaceRootPolicy::RootDomain => Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "top-level entry is outside the authorized scope",
        )),
        _ => Ok(()),
    }
}

fn check_domain_dir_access(
    domains_dir: &Dir,
    domain_folder: &str,
    allow_domain: &dyn Fn(&str) -> bool,
) -> io::Result<()> {
    match read_folder_marker(domains_dir, domain_folder, DOMAIN_OWNER_MARKER)? {
        Some(owner_domain) if allow_domain(&owner_domain) => Ok(()),
        _ => Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domain directory is not authorized for this credential",
        )),
    }
}

fn open_dir_segments(
    root: &Path,
    segments: &[&str],
    policy: WorkspaceRootPolicy,
    allow_dut: &dyn Fn(&str) -> bool,
    allow_domain: &dyn Fn(&str) -> bool,
) -> io::Result<Dir> {
    let mut current = Dir::open_ambient_dir(root, ambient_authority())?;
    let in_domains = segments.first().copied().is_some_and(is_domains_dir_name);
    for (idx, &seg) in segments.iter().enumerate() {
        if idx == 0 {
            check_top_dir_access(&current, seg, policy, allow_dut)?;
        } else if idx == 1 && in_domains {
            check_domain_dir_access(&current, seg, allow_domain)?;
        }
        let meta = current.symlink_metadata(seg)?;
        if !meta.is_dir() || !plain(&meta) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "target must be a plain directory",
            ));
        }
        current = current.open_dir(seg)?;
    }
    Ok(current)
}

struct ListWalk<'a> {
    policy: WorkspaceRootPolicy,
    allow_dut: &'a dyn Fn(&str) -> bool,
    allow_domain: &'a dyn Fn(&str) -> bool,
    entries: Vec<WorkspaceEntry>,
    truncated: bool,
}

fn domain_container_has_visible_child(dir: &Dir, allow_domain: &dyn Fn(&str) -> bool) -> bool {
    let Ok(items) = dir.entries() else {
        return false;
    };
    for item in items.flatten() {
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if !public_filename(&name) {
            continue;
        }
        if matches!(
            read_folder_marker(dir, &name, DOMAIN_OWNER_MARKER),
            Ok(Some(owner)) if allow_domain(&owner)
        ) {
            return true;
        }
    }
    false
}

fn collect_dir_entries(
    dir: &Dir,
    prefix: &str,
    remaining_depth: usize,
    is_root: bool,
    is_domains_root: bool,
    walk: &mut ListWalk<'_>,
) -> io::Result<()> {
    for item in dir.entries()? {
        if walk.entries.len() >= MAX_WORKSPACE_LIST_ENTRIES {
            walk.truncated = true;
            return Ok(());
        }
        let Ok(item) = item else {
            continue;
        };
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if !public_filename(&name) {
            continue;
        }
        let Ok(meta) = dir.symlink_metadata(&name) else {
            continue;
        };
        if !plain(&meta) {
            continue;
        }
        let kind = if meta.is_dir() {
            if is_root {
                if is_domains_dir_name(&name) {
                    if let Ok(domains_dir) = dir.open_dir(&name) {
                        if !domain_container_has_visible_child(&domains_dir, walk.allow_domain) {
                            continue;
                        }
                    } else {
                        continue;
                    }
                } else {
                    match read_folder_marker(dir, &name, DUT_OWNER_MARKER) {
                        Ok(Some(owner)) if !(walk.allow_dut)(&owner) => continue,
                        Ok(None) if walk.policy != WorkspaceRootPolicy::RootDomain => continue,
                        Ok(_) => {}
                        Err(_) => continue,
                    }
                }
            } else if is_domains_root {
                match read_folder_marker(dir, &name, DOMAIN_OWNER_MARKER) {
                    Ok(Some(owner)) if (walk.allow_domain)(&owner) => {}
                    _ => continue,
                }
            }
            WorkspaceEntryKind::Dir
        } else if meta.is_file() {
            if (is_root && walk.policy != WorkspaceRootPolicy::RootDomain) || is_domains_root {
                continue;
            }
            WorkspaceEntryKind::File
        } else {
            continue;
        };
        let path = if prefix == "/" {
            format!("/{name}")
        } else {
            format!("{prefix}/{name}")
        };
        let bytes = (kind == WorkspaceEntryKind::File).then_some(meta.len());
        let mtime_unix_ms = cap_mtime_unix_ms(&meta);
        walk.entries.push(WorkspaceEntry {
            path: path.clone(),
            name: name.clone(),
            kind,
            bytes,
            mtime_unix_ms,
        });
        if kind == WorkspaceEntryKind::Dir
            && remaining_depth > 1
            && let Ok(child_dir) = dir.open_dir(&name)
        {
            let child_is_domains_root = is_root && is_domains_dir_name(&name);
            collect_dir_entries(
                &child_dir,
                &path,
                remaining_depth - 1,
                false,
                child_is_domains_root,
                walk,
            )?;
            if walk.truncated {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// List directory entries beneath `virtual_path` relative to virtual `/` at `root`.
///
/// Returns `(canonical_path, entries, truncated)`.
pub fn list_dir(
    root: &Path,
    virtual_path: &str,
    recursive: bool,
    max_depth: usize,
    policy: WorkspaceRootPolicy,
    allow_dut: impl Fn(&str) -> bool,
    allow_domain: impl Fn(&str) -> bool,
) -> io::Result<(String, Vec<WorkspaceEntry>, bool)> {
    let segments = parse_virtual_path(virtual_path)?;
    let canonical = canonical_virtual_path(&segments);
    let depth_limit = if recursive { max_depth.clamp(1, 8) } else { 1 };
    let dir = open_dir_segments(root, &segments, policy, &allow_dut, &allow_domain)?;
    let mut walk = ListWalk {
        policy,
        allow_dut: &allow_dut,
        allow_domain: &allow_domain,
        entries: Vec::new(),
        truncated: false,
    };
    let is_root = segments.is_empty();
    let is_domains_root = segments.len() == 1 && is_domains_dir_name(segments[0]);
    collect_dir_entries(
        &dir,
        &canonical,
        depth_limit,
        is_root,
        is_domains_root,
        &mut walk,
    )?;
    walk.entries
        .sort_unstable_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.path.cmp(&b.path)));
    Ok((canonical, walk.entries, walk.truncated))
}

/// Read a UTF-8 text chunk from `virtual_path` strictly inside `root`.
pub fn read_text_file(
    root: &Path,
    virtual_path: &str,
    offset: u64,
    max_bytes: usize,
    policy: WorkspaceRootPolicy,
    allow_dut: impl Fn(&str) -> bool,
    allow_domain: impl Fn(&str) -> bool,
) -> io::Result<WorkspaceTextChunk> {
    let budget = if max_bytes == 0 {
        DEFAULT_TEXT_READ_BYTES
    } else {
        max_bytes.clamp(4, MAX_TEXT_READ_BYTES)
    };
    let (std_file, canonical, total_bytes, _) =
        open_file(root, virtual_path, policy, allow_dut, allow_domain)?;
    let mut file = std_file;
    let clamped_offset = offset.min(total_bytes);
    file.seek(SeekFrom::Start(clamped_offset))?;
    let mut buf = Vec::new();
    let take_len = u64::try_from(budget).unwrap_or(u64::MAX);
    file.take(take_len).read_to_end(&mut buf)?;

    if buf.contains(&0) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "file appears to be binary; download it via HTTP instead",
        ));
    }

    let raw_eof =
        clamped_offset.saturating_add(u64::try_from(buf.len()).unwrap_or(0)) >= total_bytes;
    let (valid_len, text) = match std::str::from_utf8(&buf) {
        Ok(s) => (buf.len(), s.to_owned()),
        Err(err) if !raw_eof && err.error_len().is_none() && err.valid_up_to() > 0 => {
            let cut = err.valid_up_to();
            let s = std::str::from_utf8(&buf[..cut]).map_err(|_| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    "file is not valid UTF-8 text; download it via HTTP instead",
                )
            })?;
            (cut, s.to_owned())
        }
        Err(_) => {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "file is not valid UTF-8 text; download it via HTTP instead",
            ));
        }
    };

    let bytes_read = u64::try_from(valid_len).unwrap_or(0);
    let eof = clamped_offset.saturating_add(bytes_read) >= total_bytes;
    let next_offset = (!eof).then_some(clamped_offset.saturating_add(bytes_read));

    Ok(WorkspaceTextChunk {
        path: canonical,
        encoding: "utf-8".to_owned(),
        offset: clamped_offset,
        bytes_read,
        total_bytes,
        eof,
        next_offset,
        text,
    })
}

/// Open a regular file strictly inside `root` for streaming reads or HTTP download.
pub fn open_file(
    root: &Path,
    virtual_path: &str,
    policy: WorkspaceRootPolicy,
    allow_dut: impl Fn(&str) -> bool,
    allow_domain: impl Fn(&str) -> bool,
) -> io::Result<(std::fs::File, String, u64, Option<u64>)> {
    let segments = parse_virtual_path(virtual_path)?;
    let Some((&filename, parent_segments)) = segments.split_last() else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path must refer to a file inside '/'",
        ));
    };
    if (parent_segments.is_empty() && policy != WorkspaceRootPolicy::RootDomain)
        || (parent_segments.len() == 1 && is_domains_dir_name(parent_segments[0]))
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "file is outside the authorized scope",
        ));
    }
    let canonical = canonical_virtual_path(&segments);
    let parent = open_dir_segments(root, parent_segments, policy, &allow_dut, &allow_domain)?;
    let meta = parent.symlink_metadata(filename)?;
    if !meta.is_file() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "target must be a plain regular file",
        ));
    }
    let file = parent.open(filename)?;
    let file_meta = file.metadata()?;
    let size = file_meta.len();
    let mtime_unix_ms = cap_mtime_unix_ms(&file_meta);
    Ok((file.into_std(), canonical, size, mtime_unix_ms))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn virtual_path_rejects_escape_hidden_and_windows_hazards() {
        assert_eq!(parse_virtual_path("").unwrap(), Vec::<&str>::new());
        assert_eq!(parse_virtual_path("/").unwrap(), Vec::<&str>::new());
        assert_eq!(
            parse_virtual_path("/BoardA/misc/notes.txt/").unwrap(),
            vec!["BoardA", "misc", "notes.txt"]
        );
        for bad in [
            "..",
            "/../secret",
            "/BoardA/../../secret",
            "//server/share",
            "C:/Windows/win.ini",
            r"BoardA\misc\a.txt",
            "/.duthub/settings.json",
            "/.git/config",
            "/BoardA/.duthub-dut-id",
            "/domains/LabA/.duthub-domain-id",
            "/file.txt:ads",
            "/CON.txt",
            "/com1",
            "/bad\0name",
        ] {
            assert!(
                parse_virtual_path(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn domain_and_dut_scoped_policies_filter_duts_and_domains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        std::fs::create_dir_all(root.join(".duthub")).unwrap();
        std::fs::write(root.join("notes.txt"), "root note").unwrap();
        std::fs::create_dir_all(root.join("BoardA/misc")).unwrap();
        std::fs::write(root.join("BoardA/.duthub-dut-id"), "dut-a").unwrap();
        std::fs::write(root.join("BoardA/misc/boot.log"), "ok").unwrap();
        std::fs::create_dir_all(root.join("BoardB")).unwrap();
        std::fs::write(root.join("BoardB/.duthub-dut-id"), "dut-b").unwrap();
        std::fs::write(root.join("BoardB/secret.txt"), "hidden").unwrap();

        std::fs::create_dir_all(root.join("domains/LabA/image")).unwrap();
        std::fs::write(root.join("domains/LabA/.duthub-domain-id"), "dom-lab").unwrap();
        std::fs::write(root.join("domains/LabA/image/fw.txt"), "lab-fw").unwrap();
        std::fs::create_dir_all(root.join("domains/Other/image")).unwrap();
        std::fs::write(root.join("domains/Other/.duthub-domain-id"), "dom-other").unwrap();
        std::fs::write(root.join("domains/Other/image/sec.txt"), "other-fw").unwrap();

        let (_, entries, _) = list_dir(
            root,
            "/",
            true,
            4,
            WorkspaceRootPolicy::DomainScoped,
            |d| d == "dut-a",
            |dom| dom == "dom-lab",
        )
        .unwrap();
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"/BoardA"));
        assert!(paths.contains(&"/domains/LabA/image/fw.txt"));
        assert!(!paths.contains(&"/notes.txt"));
        assert!(!paths.iter().any(|p| p.contains("BoardB")));
        assert!(!paths.iter().any(|p| p.contains("Other")));
        assert!(!paths.iter().any(|p| p.contains(".duthub")));

        let err = read_text_file(
            root,
            "/domains/Other/image/sec.txt",
            0,
            1024,
            WorkspaceRootPolicy::DomainScoped,
            |d| d == "dut-a",
            |dom| dom == "dom-lab",
        )
        .expect_err("unauthorized domain must be denied");
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);

        let chunk = read_text_file(
            root,
            "/domains/LabA/image/fw.txt",
            0,
            1024,
            WorkspaceRootPolicy::DutScoped,
            |d| d == "dut-a",
            |dom| dom == "dom-lab",
        )
        .unwrap();
        assert_eq!(chunk.text, "lab-fw");
    }

    #[test]
    fn read_text_file_handles_utf8_boundaries_and_rejects_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let utf8_text = "你好世界-duthub-测试文本";
        std::fs::write(root.join("hello.txt"), utf8_text.as_bytes()).unwrap();

        let mut assembled = String::new();
        let mut offset = 0u64;
        loop {
            let chunk = read_text_file(
                root,
                "/hello.txt",
                offset,
                5,
                WorkspaceRootPolicy::RootDomain,
                |_| true,
                |_| true,
            )
            .unwrap();
            assembled.push_str(&chunk.text);
            if chunk.eof {
                break;
            }
            offset = chunk.next_offset.expect("next_offset when not eof");
        }
        assert_eq!(assembled, utf8_text);

        let mut bin = std::fs::File::create(root.join("image.bin")).unwrap();
        bin.write_all(&[0x7f, b'E', b'L', b'F', 0x00, 0x01, 0x02])
            .unwrap();
        let err = read_text_file(
            root,
            "/image.bin",
            0,
            1024,
            WorkspaceRootPolicy::RootDomain,
            |_| true,
            |_| true,
        )
        .expect_err("binary file with NUL bytes must be rejected");
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn root_domain_hides_dotfiles_and_denies_unauthorized_dut_and_domains_casing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        std::fs::create_dir_all(root.join(".duthub")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("shared")).unwrap();
        std::fs::write(root.join("shared/readme.txt"), "shared ok").unwrap();
        std::fs::create_dir_all(root.join("BoardA")).unwrap();
        std::fs::write(root.join("BoardA/.duthub-dut-id"), "dut-a").unwrap();
        std::fs::write(root.join("BoardA/ok.txt"), "ok").unwrap();
        std::fs::create_dir_all(root.join("BoardB")).unwrap();
        std::fs::write(root.join("BoardB/.duthub-dut-id"), "dut-b").unwrap();
        std::fs::write(root.join("BoardB/secret.txt"), "secret").unwrap();
        std::fs::create_dir_all(root.join("domains/Orphan/image")).unwrap();
        std::fs::write(root.join("domains/Orphan/.duthub-domain-id"), "dom-orphan").unwrap();
        std::fs::write(root.join("domains/Orphan/image/fw.txt"), "orphan").unwrap();

        let (_, entries, _) = list_dir(
            root,
            "/",
            true,
            4,
            WorkspaceRootPolicy::RootDomain,
            |d| d == "dut-a",
            |dom| dom == "root",
        )
        .unwrap();
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"/shared/readme.txt"));
        assert!(paths.contains(&"/BoardA/ok.txt"));
        assert!(!paths.iter().any(|p| p.contains(".duthub")));
        assert!(!paths.iter().any(|p| p.contains(".git")));
        assert!(!paths.iter().any(|p| p.contains("BoardB")));
        assert!(!paths.iter().any(|p| p.contains("Orphan")));

        assert_eq!(
            read_text_file(
                root,
                "/BoardB/secret.txt",
                0,
                1024,
                WorkspaceRootPolicy::RootDomain,
                |d| d == "dut-a",
                |dom| dom == "root",
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied
        );

        // DutScoped denies root-level shared folders and files.
        assert_eq!(
            read_text_file(
                root,
                "/shared/readme.txt",
                0,
                1024,
                WorkspaceRootPolicy::DutScoped,
                |d| d == "dut-a",
                |dom| dom == "root",
            )
            .unwrap_err()
            .kind(),
            ErrorKind::PermissionDenied
        );

        // Mixed-case /DOMAINS/ must never bypass domain authorization checks on Windows.
        if cfg!(windows) {
            let err = read_text_file(
                root,
                "/DOMAINS/Orphan/image/fw.txt",
                0,
                1024,
                WorkspaceRootPolicy::RootDomain,
                |_| true,
                |dom| dom == "root",
            )
            .expect_err("mixed-case /DOMAINS/ must enforce domain marker policy");
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);

            let err = list_dir(
                root,
                "/Domains",
                false,
                1,
                WorkspaceRootPolicy::RootDomain,
                |_| true,
                |dom| dom == "root",
            );
            if let Ok((_, entries, _)) = err {
                assert!(
                    !entries
                        .iter()
                        .any(|e| e.name.eq_ignore_ascii_case("Orphan"))
                );
            }
        }
    }

    #[test]
    fn read_text_file_handles_tiny_max_bytes_on_multibyte_utf8() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("mb.txt"), "你好").unwrap();
        for max_bytes in 1..=3 {
            let chunk = read_text_file(
                root,
                "/mb.txt",
                0,
                max_bytes,
                WorkspaceRootPolicy::RootDomain,
                |_| true,
                |_| true,
            )
            .unwrap();
            assert_eq!(chunk.text, "你");
            assert!(!chunk.eof);
            assert_eq!(chunk.next_offset, Some(3));
        }
        let tail = read_text_file(
            root,
            "/mb.txt",
            3,
            10,
            WorkspaceRootPolicy::RootDomain,
            |_| true,
            |_| true,
        )
        .unwrap();
        assert_eq!(tail.text, "好");
        assert!(tail.eof);
        assert_eq!(tail.next_offset, None);
    }
}
