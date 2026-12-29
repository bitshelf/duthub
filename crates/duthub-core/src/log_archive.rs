use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Serialize;

pub const CONTINUOUS_SERIAL_LOG: &str = "serial.txt";

#[must_use]
pub fn dut_folder(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .take(80)
        .collect();
    let cleaned = cleaned.trim_matches([' ', '.']);
    let stem = cleaned
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
    if cleaned.is_empty() {
        "DUT".into()
    } else if reserved {
        format!("_{cleaned}")
    } else {
        cleaned.into()
    }
}

#[must_use]
pub fn archive_prefix(dut_id: &str) -> String {
    let hex = crate::util::hex_lower(dut_id.as_bytes());
    format!("dut-{hex}-")
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    pub id: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime_unix_ms: Option<u64>,
}

fn numbered_suffix(suffix: &str) -> bool {
    suffix.is_empty()
        || suffix
            .strip_prefix('.')
            .is_some_and(|n| n.parse::<u32>().is_ok())
}

fn matching_files(dir: &Path, dut_id: &str, archived: bool) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let prefix = archive_prefix(dut_id);
    let legacy = format!("sess-{dut_id}.log");
    entries
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let name = entry.file_name();
            let name = name.to_str()?;
            let belongs = if archived {
                name.starts_with(&prefix)
                    && Path::new(name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
            } else {
                name.strip_prefix(&legacy).is_some_and(numbered_suffix)
            };
            belongs.then(|| entry.path())
        })
        .collect()
}

/// Runtime work directory plus the workspace root that owns per-DUT artifact directories.
#[derive(Debug, Clone, Copy)]
pub struct ArchiveRoots<'a> {
    /// Runtime directory (`<config>/.duthub/data`): legacy flat logs and segment identity.
    pub work_dir: &'a Path,
    /// Workspace root holding the per-DUT artifact directories.
    pub artifact_root: &'a Path,
}

impl<'a> ArchiveRoots<'a> {
    #[must_use]
    pub fn new(work_dir: &'a Path, artifact_root: &'a Path) -> Self {
        Self {
            work_dir,
            artifact_root,
        }
    }
}

/// Legacy layouts stored the runtime directory beside the DUT artifacts, so
/// the workspace root was its parent.
#[must_use]
pub fn legacy_artifact_root(work_dir: &Path) -> Option<&Path> {
    work_dir.parent().filter(|_| {
        work_dir
            .file_name()
            .is_some_and(|name| name == crate::store::LEGACY_WORK_DIR)
    })
}

/// Build archive roots, falling back to the legacy layout when the caller has
/// no explicit artifact root.
#[must_use]
pub fn resolve_roots<'a>(work_dir: &'a Path, artifact_root: Option<&'a Path>) -> ArchiveRoots<'a> {
    ArchiveRoots::new(
        work_dir,
        artifact_root.unwrap_or_else(|| legacy_artifact_root(work_dir).unwrap_or(work_dir)),
    )
}

fn segment_files(roots: &ArchiveRoots<'_>, dut_id: &str) -> Vec<(String, PathBuf)> {
    let logs = roots.work_dir.join("logs");
    let mut paths = Vec::new();
    if let Ok(entries) = fs::read_dir(roots.artifact_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Ok(dut_dir) = crate::dut_artifacts::open(roots.artifact_root, dut_id, name, false)
            else {
                continue;
            };
            let log_dirs = [
                (
                    crate::dut_artifacts::SERIAL_LOGS_DIR,
                    crate::dut_artifacts::open_logs(&dut_dir),
                ),
                (
                    crate::dut_artifacts::LEGACY_LOGS_DIR,
                    crate::dut_artifacts::open_legacy_logs(&dut_dir),
                ),
            ];
            for (subdir, opened) in log_dirs {
                let Ok(dir) = opened else {
                    continue;
                };
                if let Ok(files) = dir.entries() {
                    for file in files
                        .flatten()
                        .filter(|file| file.file_type().is_ok_and(|kind| kind.is_file()))
                    {
                        let filename = file.file_name();
                        if let Some(filename) = filename.to_str()
                            && (filename == CONTINUOUS_SERIAL_LOG
                                || crate::dut_artifacts::log_sequence(filename).is_some())
                        {
                            paths.push((
                                format!("dut/{name}/{subdir}/{filename}"),
                                entry.path().join(subdir).join(filename),
                            ));
                        }
                    }
                }
            }
        }
    }
    if !paths.is_empty() {
        paths.sort_by_cached_key(|(_, path)| {
            std::cmp::Reverse((
                fs::metadata(path)
                    .and_then(|metadata| metadata.modified())
                    .ok(),
                path.file_name()
                    .and_then(|name| name.to_str())
                    .and_then(crate::dut_artifacts::log_sequence),
            ))
        });
        return paths;
    }
    if let Ok(folders) = fs::read_dir(&logs) {
        for entry in folders
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        {
            for path in matching_files(&entry.path(), dut_id, true) {
                let id = format!(
                    "{}/{}",
                    entry.file_name().to_string_lossy(),
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                paths.push((id, path));
            }
        }
    }
    for (scope, dir) in std::iter::once(("flat", logs)) {
        for path in matching_files(&dir, dut_id, false) {
            let id = format!(
                "{scope}/{}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            paths.push((id, path));
        }
    }
    paths.sort_unstable_by(|(id_a, a), (id_b, b)| {
        let key = |p: &Path| {
            let filename = p.file_name().unwrap_or_default().to_string_lossy();
            let (stem, suffix) = filename.split_once(".log").unwrap_or((&filename, ""));
            (
                stem.to_owned(),
                suffix.trim_start_matches('.').parse::<u32>().unwrap_or(0),
            )
        };
        key(b).cmp(&key(a)).then_with(|| id_a.cmp(id_b))
    });
    paths
}

fn open_segment(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    id: &str,
    path: &Path,
) -> std::io::Result<File> {
    if id.starts_with("dut/") {
        let relative = id
            .strip_prefix("dut/")
            .ok_or(std::io::ErrorKind::InvalidData)?;
        let (name, file) = relative
            .split_once('/')
            .ok_or(std::io::ErrorKind::InvalidData)?;
        let dir = crate::dut_artifacts::open(roots.artifact_root, dut_id, name, false)?;
        let dir = if file.starts_with(&format!("{}/", crate::dut_artifacts::SERIAL_LOGS_DIR)) {
            crate::dut_artifacts::open_logs(&dir)?
        } else if file.starts_with(&format!("{}/", crate::dut_artifacts::LEGACY_LOGS_DIR)) {
            crate::dut_artifacts::open_legacy_logs(&dir)?
        } else {
            dir
        };
        return dir
            .open(path.file_name().ok_or(std::io::ErrorKind::InvalidData)?)
            .map(cap_std::fs::File::into_std);
    }
    let root = if path.starts_with(roots.work_dir) {
        roots.work_dir
    } else {
        roots.artifact_root
    };
    let relative = path
        .strip_prefix(root)
        .map_err(|_| std::io::ErrorKind::PermissionDenied)?;
    let dir = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    dir.open(relative).map(cap_std::fs::File::into_std)
}

#[must_use]
pub fn list(roots: &ArchiveRoots<'_>, dut_id: &str, offset: usize, limit: usize) -> Vec<Segment> {
    segment_files(roots, dut_id)
        .into_iter()
        .skip(offset)
        .take(limit)
        .filter_map(|(id, path)| {
            let file = open_segment(roots, dut_id, &id, &path).ok()?;
            let meta = file.metadata().ok()?;
            let bytes = meta.len();
            let mtime_unix_ms = meta.modified().ok().and_then(|ts| {
                ts.duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .and_then(|d| u64::try_from(d.as_millis()).ok())
            });
            let mut start = Vec::new();
            let label = BufReader::new(file.take(2048))
                .read_until(b'\n', &mut start)
                .ok()
                .and_then(|_| std::str::from_utf8(&start).ok())
                .and_then(|line| line.trim_end().strip_prefix("[mark] "))
                .map(str::to_owned);
            Some(Segment {
                id,
                bytes,
                label,
                mtime_unix_ms,
            })
        })
        .collect()
}

/// A snapshot entry paired with the on-disk path captured at snapshot time.
///
/// Export readers must use the captured path instead of re-resolving the id,
/// so segments rotated, deleted, or locked after the snapshot are reported as
/// skipped rather than mis-resolved or fatally missing.
#[derive(Debug, Clone)]
pub struct SnapshotSegment {
    /// Serializes exactly like `list()` output minus the label.
    pub segment: Segment,
    /// Location captured when the snapshot was taken.
    pub path: PathBuf,
}

fn snapshot_entries(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    since_segment_id: Option<&str>,
    tail_segments: Option<usize>,
) -> Vec<SnapshotSegment> {
    let mut entries: Vec<SnapshotSegment> = segment_files(roots, dut_id)
        .into_iter()
        .map(|(id, path)| {
            // Metadata only: exports must keep segments that cannot be opened
            // right now (locked or raced with deletion) so the reader can
            // disclose them as skipped instead of silently dropping them.
            let metadata = fs::metadata(&path).ok();
            let bytes = metadata.as_ref().map_or(0, std::fs::Metadata::len);
            let mtime_unix_ms = metadata.and_then(|metadata| {
                metadata.modified().ok().and_then(|ts| {
                    ts.duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .and_then(|d| u64::try_from(d.as_millis()).ok())
                })
            });
            SnapshotSegment {
                segment: Segment {
                    id,
                    bytes,
                    label: None,
                    mtime_unix_ms,
                },
                path,
            }
        })
        .collect();
    // `segment_files` returns newest first; reverse to chronological order.
    entries.reverse();
    if let Some(since) = since_segment_id.map(str::trim).filter(|s| !s.is_empty())
        && let Some(pos) = entries.iter().position(|entry| entry.segment.id == since)
    {
        entries.drain(..=pos);
    }
    if let Some(tail) = tail_segments {
        let keep = tail.min(entries.len());
        let drop_n = entries.len().saturating_sub(keep);
        entries.drain(..drop_n);
    }
    entries
}

/// Snapshot archived segments in chronological order (oldest -> newest) with fixed per-segment
/// byte lengths captured at call time so growing active logs keep a deterministic export boundary.
#[must_use]
pub fn snapshot_segments(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    since_segment_id: Option<&str>,
    tail_segments: Option<usize>,
) -> Vec<Segment> {
    snapshot_entries(roots, dut_id, since_segment_id, tail_segments)
        .into_iter()
        .map(|entry| entry.segment)
        .collect()
}

/// Snapshot archived segments for export, keeping the path captured at call
/// time so reads neither re-enumerate the archive nor resolve to a different
/// file after quota rotation or deletion. Chronological order, oldest first.
#[must_use]
pub fn snapshot_segments_with_paths(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    since_segment_id: Option<&str>,
    tail_segments: Option<usize>,
) -> Vec<SnapshotSegment> {
    snapshot_entries(roots, dut_id, since_segment_id, tail_segments)
}

/// Open the captured segment through its owning DUT directory.
pub fn open_snapshot_segment(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    entry: &SnapshotSegment,
) -> std::io::Result<File> {
    open_segment(roots, dut_id, &entry.segment.id, &entry.path)
}

/// Read up to `max_bytes` from a segment using the path captured with the
/// snapshot, without re-enumerating the archive. Ownership is re-verified via
/// `open_segment`, so no path outside the DUT archive becomes readable.
pub fn read_segment_at(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    segment_id: &str,
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    let file = open_segment(roots, dut_id, segment_id, path)?;
    let cap = usize::try_from(max_bytes.min(64 * 1024 * 1024)).unwrap_or(64 * 1024 * 1024);
    let mut buf = Vec::with_capacity(cap.min(64 * 1024));
    file.take(max_bytes).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Read up to `max_bytes` from a verified owned log segment starting at offset 0.
pub fn read_segment_bounded(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    segment_id: &str,
    max_bytes: u64,
) -> std::io::Result<Vec<u8>> {
    let Some((_, path)) = segment_files(roots, dut_id)
        .into_iter()
        .find(|(id, _)| id == segment_id)
    else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "log segment not found",
        ));
    };
    let file = open_segment(roots, dut_id, segment_id, &path)?;
    let cap = usize::try_from(max_bytes.min(64 * 1024 * 1024)).unwrap_or(64 * 1024 * 1024);
    let mut buf = Vec::with_capacity(cap.min(64 * 1024));
    file.take(max_bytes).read_to_end(&mut buf)?;
    Ok(buf)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentRead {
    pub text: String,
    pub next_offset: u64,
    pub eof: bool,
}

pub fn read(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    segment_id: &str,
    offset: u64,
) -> std::io::Result<SegmentRead> {
    let (id, path) = segment_files(roots, dut_id)
        .into_iter()
        .find(|(id, _)| id == segment_id)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Log segment not found")
        })?;
    let mut file = open_segment(roots, dut_id, &id, &path)?;
    let size = file.metadata()?.len();
    let offset = offset.min(size);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(64 * 1024).read_to_end(&mut bytes)?;
    let mut next_offset = offset + bytes.len() as u64;
    if next_offset < size
        && let Err(err) = std::str::from_utf8(&bytes)
        && err.error_len().is_none()
    {
        bytes.truncate(err.valid_up_to());
        next_offset = offset + bytes.len() as u64;
    }
    Ok(SegmentRead {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        next_offset,
        eof: next_offset >= size,
    })
}

/// Read the unfinished line prefix immediately before `offset`, walking backward in
/// bounded chunks up to `max_lookback` bytes and stopping at the previous `\r` or `\n`.
///
/// Used by paginated readers to prime cross-chunk ANSI/OSC stream strippers so an
/// escape sequence split across a page boundary does not leak its trailing payload.
pub fn read_line_prefix_before(
    roots: &ArchiveRoots<'_>,
    dut_id: &str,
    segment_id: &str,
    offset: u64,
    max_lookback: u64,
) -> std::io::Result<String> {
    if offset == 0 || max_lookback == 0 {
        return Ok(String::new());
    }
    let (id, path) = segment_files(roots, dut_id)
        .into_iter()
        .find(|(id, _)| id == segment_id)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "Log segment not found")
        })?;
    let mut file = open_segment(roots, dut_id, &id, &path)?;
    let size = file.metadata()?.len();
    let end = offset.min(size);
    let min_pos = end.saturating_sub(max_lookback);
    let mut pos = end;
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    while pos > min_pos {
        let step_u64 = (pos - min_pos).min(buf.len() as u64);
        let step = usize::try_from(step_u64).unwrap_or(buf.len());
        let start = pos - step_u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..step])?;
        if let Some(rel) = buf[..step].iter().rposition(|&b| b == b'\n' || b == b'\r') {
            chunks.push(buf[rel + 1..step].to_vec());
            break;
        }
        chunks.push(buf[..step].to_vec());
        pos = start;
    }
    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for chunk in chunks.into_iter().rev() {
        out.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::dut_folder;

    #[test]
    fn portable_segments_use_the_dut_owner() {
        use super::{ArchiveRoots, list, read};
        use std::io::Write;

        let portable = tempfile::tempdir().unwrap();
        let archive = portable.path().join(".duthub").join("data");
        let roots = ArchiveRoots::new(&archive, portable.path());
        let target = crate::dut_artifacts::open_archive(portable.path(), "a", "RK3576").unwrap();
        let filename = "RK3576-001_20260918_114520.txt";
        crate::dut_artifacts::create_new(&target, filename)
            .unwrap()
            .write_all(b"serial evidence")
            .unwrap();
        let entries = list(&roots, "a", 0, 20);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].id,
            format!(
                "dut/RK3576/{}/{filename}",
                crate::dut_artifacts::SERIAL_LOGS_DIR
            )
        );
        assert!(list(&roots, "b", 0, 20).is_empty());
        assert!(read(&roots, "b", &entries[0].id, 0).is_err());
        assert_eq!(
            read(&roots, "a", &entries[0].id, 0).unwrap().text,
            "serial evidence"
        );

        // Files in both the legacy `logs/` folder and the current serial log folder remain readable.
        let (_, owner) =
            crate::dut_artifacts::open_dut_for_write(portable.path(), "a", "RK3576").unwrap();
        let legacy_dir = crate::dut_artifacts::open_subdir_for_write(&owner, "logs").unwrap();
        let legacy_name = "RK3576-000_20260918_114500.txt";
        crate::dut_artifacts::create_new(&legacy_dir, legacy_name)
            .unwrap()
            .write_all(b"legacy evidence")
            .unwrap();
        let combined = list(&roots, "a", 0, 20);
        assert_eq!(combined.len(), 2);
        let legacy_id = format!("dut/RK3576/logs/{legacy_name}");
        assert_eq!(
            read(&roots, "a", &legacy_id, 0).unwrap().text,
            "legacy evidence"
        );
    }

    #[test]
    fn export_snapshot_captures_paths_and_read_segment_at_reuses_them() {
        use super::{
            archive_prefix, read_segment_at, read_segment_bounded, snapshot_segments,
            snapshot_segments_with_paths,
        };

        let root = tempfile::tempdir().unwrap();
        let roots = super::ArchiveRoots::new(root.path(), root.path());
        let folder = root.path().join("logs").join("Board One");
        std::fs::create_dir_all(&folder).unwrap();
        let prefix = archive_prefix("board-a");
        let first_name = format!("{prefix}0001-0001.log");
        let second_name = format!("{prefix}0002-0002.log");
        let first_body = b"alpha evidence\n";
        let second_body = b"beta evidence\n";
        std::fs::write(folder.join(&first_name), first_body).unwrap();
        std::fs::write(folder.join(&second_name), second_body).unwrap();

        let entries = snapshot_segments_with_paths(&roots, "board-a", None, None);
        assert_eq!(
            entries.len(),
            2,
            "both archived segments enter the snapshot"
        );
        assert_eq!(
            entries[0].segment.id,
            format!("Board One/{first_name}"),
            "plain-layout ids stay folder-prefixed"
        );
        assert_eq!(entries[0].segment.label, None, "exports need no label");
        assert_eq!(
            entries[0].segment.bytes,
            u64::try_from(first_body.len()).unwrap()
        );
        assert_eq!(
            entries[0].path,
            folder.join(&first_name),
            "the snapshot carries the path captured at call time"
        );
        // Chronological order: oldest (0001) first.
        assert_eq!(entries[1].segment.id, format!("Board One/{second_name}"));

        // Reading through the captured path matches the re-enumerating reader
        // without doing the enumeration.
        let raw = read_segment_at(
            &roots,
            "board-a",
            &entries[0].segment.id,
            &entries[0].path,
            entries[0].segment.bytes,
        )
        .unwrap();
        assert_eq!(raw, first_body.to_vec());
        let bounded = read_segment_bounded(
            &roots,
            "board-a",
            &entries[0].segment.id,
            entries[0].segment.bytes,
        )
        .unwrap();
        assert_eq!(raw, bounded);

        // The public snapshot shape is preserved for export callers.
        let segments = snapshot_segments(&roots, "board-a", None, None);
        assert_eq!(
            segments
                .iter()
                .map(|seg| seg.id.as_str())
                .collect::<Vec<_>>(),
            entries
                .iter()
                .map(|entry| entry.segment.id.as_str())
                .collect::<Vec<_>>()
        );

        // since/tail semantics are unchanged.
        let tailed = snapshot_segments_with_paths(&roots, "board-a", None, Some(1));
        assert_eq!(tailed.len(), 1);
        assert_eq!(tailed[0].segment.id, format!("Board One/{second_name}"));
        let since =
            snapshot_segments_with_paths(&roots, "board-a", Some(&entries[0].segment.id), None);
        assert_eq!(since.len(), 1);
        assert_eq!(since[0].segment.id, format!("Board One/{second_name}"));
    }

    #[test]
    fn dut_folders_preserve_names_and_handle_windows_reserved_paths() {
        assert_eq!(dut_folder("RK3576 开发板"), "RK3576 开发板");
        assert_eq!(dut_folder("COM30"), "COM30");
        assert_eq!(dut_folder("LPT1.txt"), "_LPT1.txt");
        assert_eq!(dut_folder("NUL"), "_NUL");
        assert_eq!(dut_folder(".."), "DUT");
        assert_eq!(dut_folder("board/test"), "board_test");
    }

    #[test]
    fn read_line_prefix_before_stops_at_previous_newline() {
        use super::{ArchiveRoots, read_line_prefix_before};
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join(".duthub").join("data");
        let roots = ArchiveRoots::new(&archive, dir.path());
        let target = crate::dut_artifacts::open_archive(dir.path(), "dut-1", "Board").unwrap();
        let filename = "Board-001_20260918_114520.txt";
        let seg_id = format!(
            "dut/Board/{}/{filename}",
            crate::dut_artifacts::SERIAL_LOGS_DIR
        );
        let content = b"first line\n\x1b]3008;start=1;cmdline=sec";
        crate::dut_artifacts::create_new(&target, filename)
            .unwrap()
            .write_all(content)
            .unwrap();
        assert_eq!(
            read_line_prefix_before(&roots, "dut-1", &seg_id, 0, 1024).unwrap(),
            ""
        );
        let prefix =
            read_line_prefix_before(&roots, "dut-1", &seg_id, content.len() as u64, 1024).unwrap();
        assert_eq!(prefix, "\x1b]3008;start=1;cmdline=sec");
    }
}
