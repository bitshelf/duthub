//! DUT artifacts stay beneath the executable directory, with one owner per DUT folder.

use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use cap_std::ambient_authority;
pub use cap_std::fs::{Dir, OpenOptions};

const OWNER: &str = ".duthub-dut-id";
/// Upper bound read from an owner marker; real DUT IDs are far shorter.
const MAX_OWNER_BYTES: u64 = 256;

/// Payload of the `io::Error` returned when a DUT folder's owner marker names
/// a different DUT than the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirOwnedByAnother {
    /// Folder name under the artifact root.
    pub directory: String,
    /// DUT ID recorded in the owner marker.
    pub owner: String,
}

impl std::fmt::Display for DirOwnedByAnother {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "DUT directory '{}' is owned by another DUT ({})",
            self.directory, self.owner
        )
    }
}

impl std::error::Error for DirOwnedByAnother {}

/// A DUT folder whose owner marker names a DUT that is no longer configured,
/// so no configured DUT can use it until an operator hands it over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedDir {
    /// Folder name under the artifact root.
    pub directory: String,
    /// DUT ID recorded in the owner marker.
    pub owner: String,
}

/// Canonical top-level category subdirectories inside each DUT artifact folder.
pub const DUT_CATEGORY_DIRS: &[&str] =
    &["image", "TEST", "压力&老化", "串口日志", "misc", "feedback"];
/// Category subdirectory for firmware images.
pub const IMAGE_DIR: &str = "image";
/// Allowed firmware image filename extensions for upload and flashing.
pub const ALLOWED_IMAGE_EXTENSIONS: &[&str] = &["img", "bin", "iso"];
/// Category subdirectory for serial logs.
pub const SERIAL_LOGS_DIR: &str = "串口日志";
/// Legacy serial logs subdirectory (read-only compatibility for existing captures).
pub const LEGACY_LOGS_DIR: &str = "logs";
/// Category subdirectory for Agent usage feedback records.
pub const FEEDBACK_DIR: &str = "feedback";
/// Maximum size in bytes of a single Agent feedback file.
pub const MAX_FEEDBACK_BYTES: usize = 64 * 1024;

pub(crate) fn plain(metadata: &cap_std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT covers junctions and other Windows redirects.
        metadata.file_attributes() & 0x400 == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.file_type().is_symlink()
    }
}

pub fn name_component(name: &str) -> io::Result<&str> {
    if name.is_empty() || crate::log_archive::dut_folder(name) != name {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "DUT 名称不能作为文件夹名",
        ));
    }
    Ok(name)
}

/// Open the directory relative to an already trusted installation root.
pub fn open(root: &Path, dut_id: &str, name: &str, create: bool) -> io::Result<Dir> {
    let name = name_component(name)?;
    let root = Dir::open_ambient_dir(root, ambient_authority())?;
    if create {
        match root.create_dir(name) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let metadata = root.symlink_metadata(name)?;
    if !metadata.is_dir() || !plain(&metadata) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "DUT 目录必须是普通目录",
        ));
    }
    let dir = root.open_dir(name)?;
    if create && !dir.exists(OWNER) && dir.entries()?.next().is_none() {
        match dir.open_with(
            OWNER,
            cap_std::fs::OpenOptions::new().create_new(true).write(true),
        ) {
            Ok(mut owner) => owner.write_all(dut_id.as_bytes())?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let metadata = dir.symlink_metadata(OWNER)?;
    if !metadata.is_file() || !plain(&metadata) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "DUT 目录归属未知",
        ));
    }
    let mut owner = Vec::new();
    dir.open(OWNER)?
        .take(dut_id.len() as u64 + 1)
        .read_to_end(&mut owner)?;
    if owner != dut_id.as_bytes() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            DirOwnedByAnother {
                directory: name.to_owned(),
                owner: marker_text(&dir)?,
            },
        ));
    }
    Ok(dir)
}

/// Read the owner marker as text, bounded so a corrupt marker cannot grow the read.
fn marker_text(dir: &Dir) -> io::Result<String> {
    let mut bytes = Vec::new();
    dir.open(OWNER)?
        .take(MAX_OWNER_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Open the folder `name` under `root` and return it with its recorded owner.
/// `Ok(None)` means the folder or its owner marker does not exist.
fn folder_owner(root: &Dir, name: &str) -> io::Result<Option<(Dir, String)>> {
    let metadata = match root.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_dir() || !plain(&metadata) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "DUT 目录必须是普通目录",
        ));
    }
    let dir = root.open_dir(name)?;
    let metadata = match dir.symlink_metadata(OWNER) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || !plain(&metadata) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "DUT 目录归属未知",
        ));
    }
    let owner = marker_text(&dir)?;
    Ok(Some((dir, owner)))
}

/// Report the folder named after a DUT when it is orphaned: its owner marker
/// names a DUT that is not in `live`.
///
/// `Ok(None)` covers a missing or unmarked folder, a folder the DUT already
/// owns, and a folder owned by another configured DUT. That last case is a
/// conflict between two configured DUTs, which a takeover must never resolve.
pub fn orphaned_dir(
    root: &Path,
    dut_id: &str,
    name: &str,
    live: &[&str],
) -> io::Result<Option<OrphanedDir>> {
    let name = name_component(name)?;
    let root = Dir::open_ambient_dir(root, ambient_authority())?;
    let Some((_, owner)) = folder_owner(&root, name)? else {
        return Ok(None);
    };
    if owner == dut_id || live.contains(&owner.as_str()) {
        return Ok(None);
    }
    Ok(Some(OrphanedDir {
        directory: name.to_owned(),
        owner,
    }))
}

/// Hand the orphaned folder named after a DUT to that DUT, because the
/// operator asked for it. The orphan condition is re-checked here, so a
/// folder owned by another configured DUT is never taken over.
///
/// Returns the previous owner, or `None` when the folder already belongs to
/// the DUT.
pub fn take_over_orphaned_dir(
    root: &Path,
    dut_id: &str,
    name: &str,
    live: &[&str],
) -> io::Result<Option<OrphanedDir>> {
    let name = name_component(name)?;
    let root = Dir::open_ambient_dir(root, ambient_authority())?;
    let Some((dir, owner)) = folder_owner(&root, name)? else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("DUT directory '{name}' has no owner marker"),
        ));
    };
    if owner == dut_id {
        return Ok(None);
    }
    if live.contains(&owner.as_str()) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            DirOwnedByAnother {
                directory: name.to_owned(),
                owner,
            },
        ));
    }
    let mut marker = dir.open_with(
        OWNER,
        cap_std::fs::OpenOptions::new().write(true).truncate(true),
    )?;
    marker.write_all(dut_id.as_bytes())?;
    marker.sync_all()?;
    Ok(Some(OrphanedDir {
        directory: name.to_owned(),
        owner,
    }))
}

pub fn create_file(
    root: &Path,
    dut_id: &str,
    name: &str,
    filename: &str,
) -> io::Result<(std::fs::File, PathBuf)> {
    let filename = name_component(filename)?;
    let (name, dir) = existing_or_create(root, dut_id, name)?;
    let file = create_new(&dir, filename)?;
    Ok((file, root.join(name).join(filename)))
}

pub fn create_new(dir: &Dir, filename: &str) -> io::Result<std::fs::File> {
    dir.open_with(
        filename,
        cap_std::fs::OpenOptions::new().create_new(true).write(true),
    )
    .map(cap_std::fs::File::into_std)
}

/// Resolve an existing regular file strictly inside an owned DUT directory
/// (`<dut>/image/<file_id>`, `<dut>/<file_id>`, or legacy `<dut>/images/data/<file_id>`),
/// rejecting any traversal, absolute path, reparse point/junction, or cross-DUT folder.
pub fn resolve_owned_file(
    root: &Path,
    dut_id: &str,
    name: &str,
    file_id: &str,
) -> io::Result<PathBuf> {
    let folder = name_component(name)?;
    let dir = open(root, dut_id, folder, false)?;
    // Allow explicit `<category>/<filename>` (e.g. `image/update.img`) as well as bare filenames.
    if let Some((subdir, filename)) = file_id.split_once('/') {
        let subdir = name_component(subdir)?;
        let filename = name_component(filename)?;
        if filename == OWNER {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "cannot access ownership marker",
            ));
        }
        let child = open_plain_subdir(&dir, subdir)?;
        let meta = child.symlink_metadata(filename)?;
        if !meta.is_file() || !plain(&meta) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "target must be a plain file inside the DUT directory",
            ));
        }
        return Ok(root.join(folder).join(subdir).join(filename));
    }
    let filename = name_component(file_id)?;
    if filename == OWNER {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "cannot access ownership marker",
        ));
    }
    if let Ok(image_dir) = open_plain_subdir(&dir, IMAGE_DIR)
        && let Ok(meta) = image_dir.symlink_metadata(filename)
    {
        if !meta.is_file() || !plain(&meta) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "target must be a plain file inside DUT image directory",
            ));
        }
        return Ok(root.join(folder).join(IMAGE_DIR).join(filename));
    }
    if let Ok(meta) = dir.symlink_metadata(filename) {
        if !meta.is_file() || !plain(&meta) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "target must be a plain file inside the DUT directory",
            ));
        }
        return Ok(root.join(folder).join(filename));
    }
    if let Ok(images_meta) = dir.symlink_metadata("images")
        && images_meta.is_dir()
        && plain(&images_meta)
        && let Ok(images) = dir.open_dir("images")
        && let Ok(data_meta) = images.symlink_metadata("data")
        && data_meta.is_dir()
        && plain(&data_meta)
        && let Ok(data) = images.open_dir("data")
        && let Ok(meta) = data.symlink_metadata(filename)
    {
        if !meta.is_file() || !plain(&meta) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "target must be a plain file inside DUT images/data",
            ));
        }
        return Ok(root.join(folder).join("images").join("data").join(filename));
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        "file not found inside the DUT directory",
    ))
}

/// Prepare a safe destination path for a new file strictly inside an owned DUT
/// directory without allowing overwrite or path escape.
pub fn prepare_owned_destination(
    root: &Path,
    dut_id: &str,
    name: &str,
    file_id: &str,
) -> io::Result<PathBuf> {
    let filename = name_component(file_id)?;
    if filename == OWNER {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "cannot overwrite ownership marker",
        ));
    }
    let (folder, dir) = existing_or_create(root, dut_id, name)?;
    if dir.symlink_metadata(filename).is_ok() {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "destination file already exists inside the DUT directory",
        ));
    }
    Ok(root.join(folder).join(filename))
}

pub fn rename_owned(root: &Path, dut_id: &str, old: &str, new: &str) -> io::Result<bool> {
    if old == new {
        return Ok(false);
    }
    let new = name_component(new)?;
    match open(root, dut_id, old, false) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let dir = Dir::open_ambient_dir(root, ambient_authority())?;
    if dir.symlink_metadata(new).is_ok() {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "目标 DUT 目录已存在",
        ));
    }
    dir.rename(old, &dir, new)?;
    Ok(true)
}

pub fn open_archive(root: &Path, dut_id: &str, original_name: &str) -> io::Result<Dir> {
    let (_, dir) = existing_or_create(root, dut_id, original_name)?;
    open_logs_for_write(&dir)
}

pub fn open_dut_for_write(root: &Path, dut_id: &str, name: &str) -> io::Result<(String, Dir)> {
    existing_or_create(root, dut_id, name)
}

/// Ensure all canonical category subdirectories exist as plain folders inside an owned DUT directory.
pub fn ensure_category_dirs(dir: &Dir) -> io::Result<()> {
    for category in DUT_CATEGORY_DIRS {
        let _ = open_subdir_for_write(dir, category)?;
    }
    Ok(())
}

/// Write a new Agent feedback document strictly inside `<dut>/feedback/<filename>`.
pub fn write_feedback_file(
    root: &Path,
    dut_id: &str,
    name: &str,
    filename: &str,
    content: &[u8],
) -> io::Result<(String, PathBuf)> {
    if content.len() > MAX_FEEDBACK_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "feedback content exceeds maximum size",
        ));
    }
    let filename = name_component(filename)?;
    if filename == OWNER {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "cannot overwrite ownership marker",
        ));
    }
    let (folder, dir) = open_dut_for_write(root, dut_id, name)?;
    let feedback_dir = open_subdir_for_write(&dir, FEEDBACK_DIR)?;
    let mut file = create_new(&feedback_dir, filename)?;
    file.write_all(content)?;
    file.sync_all()?;
    Ok((
        format!("{FEEDBACK_DIR}/{filename}"),
        root.join(folder).join(FEEDBACK_DIR).join(filename),
    ))
}

/// Write a new workspace-level Agent feedback document strictly inside `<root>/feedback/<filename>`.
pub fn write_global_feedback_file(
    root: &Path,
    filename: &str,
    content: &[u8],
) -> io::Result<(String, PathBuf)> {
    if content.len() > MAX_FEEDBACK_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "feedback content exceeds maximum size",
        ));
    }
    let filename = name_component(filename)?;
    let root_dir = Dir::open_ambient_dir(root, ambient_authority())?;
    let feedback_dir = open_subdir_for_write(&root_dir, FEEDBACK_DIR)?;
    let mut file = create_new(&feedback_dir, filename)?;
    file.write_all(content)?;
    file.sync_all()?;
    Ok((
        format!("{FEEDBACK_DIR}/{filename}"),
        root.join(FEEDBACK_DIR).join(filename),
    ))
}

pub fn open_logs_for_write(dir: &Dir) -> io::Result<Dir> {
    open_subdir_for_write(dir, SERIAL_LOGS_DIR)
}

/// Create a single named child of an owned DUT directory and reject redirected paths.
pub fn open_subdir_for_write(dir: &Dir, name: &str) -> io::Result<Dir> {
    let name = name_component(name)?;
    match dir.create_dir(name) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    open_plain_subdir(dir, name)
}

#[must_use]
pub fn log_sequence(name: &str) -> Option<u64> {
    let (prefix, time) = name.strip_suffix(".txt")?.rsplit_once('_')?;
    let (prefix, date) = prefix.rsplit_once('_')?;
    let (dut_name, sequence) = prefix.rsplit_once('-')?;
    if dut_name.is_empty() {
        return None;
    }
    if date.len() != 8
        || time.len() != 6
        || !date
            .bytes()
            .chain(time.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    sequence.parse().ok()
}

pub(crate) fn open_logs(dir: &Dir) -> io::Result<Dir> {
    open_plain_subdir(dir, SERIAL_LOGS_DIR)
}

pub(crate) fn open_legacy_logs(dir: &Dir) -> io::Result<Dir> {
    open_plain_subdir(dir, LEGACY_LOGS_DIR)
}

pub(crate) fn open_plain_subdir(dir: &Dir, name: &str) -> io::Result<Dir> {
    let metadata = dir.symlink_metadata(name)?;
    if !metadata.is_dir() || !plain(&metadata) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    dir.open_dir(name)
}

/// Return true if `filename` has an allowed firmware image extension (`.img`, `.bin`, `.iso`).
#[must_use]
pub fn is_allowed_image_extension(filename: &str) -> bool {
    Path::new(filename)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| {
            ALLOWED_IMAGE_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

/// Validate a plain firmware image filename (no path separators, dotfiles, or disallowed extensions).
pub fn validate_image_filename(filename: &str) -> io::Result<&str> {
    let clean = name_component(filename)?;
    if clean == OWNER || clean.starts_with('.') {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "image filename must not start with '.' or reference ownership markers",
        ));
    }
    if !is_allowed_image_extension(clean) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "image filename must end with one of: {}",
                ALLOWED_IMAGE_EXTENSIONS
                    .iter()
                    .map(|ext| format!(".{ext}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    Ok(clean)
}

/// Validate a hidden temporary upload filename (`.upload-<id>.part`) so in-flight
/// uploads stay invisible to `list_files` and `read_file` while remaining strictly
/// confined to a single plain component inside `<dut>/image/`.
pub(crate) fn validate_temp_upload_name(temp_name: &str) -> io::Result<&str> {
    if temp_name.len() > 128
        || !temp_name.starts_with(".upload-")
        || !Path::new(temp_name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("part"))
        || temp_name.contains("..")
        || !temp_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid temporary upload filename",
        ));
    }
    Ok(temp_name)
}

/// Create a temporary upload file strictly inside `<dut>/image/` without following symlinks.
pub fn create_image_upload_temp(
    root: &Path,
    dut_id: &str,
    name: &str,
    temp_name: &str,
) -> io::Result<(std::fs::File, PathBuf)> {
    let temp_name = validate_temp_upload_name(temp_name)?;
    let (folder, dir) = open_dut_for_write(root, dut_id, name)?;
    let image_dir = open_subdir_for_write(&dir, IMAGE_DIR)?;
    let file = create_new(&image_dir, temp_name)?;
    Ok((file, root.join(folder).join(IMAGE_DIR).join(temp_name)))
}

/// Remove a temporary upload file inside `<dut>/image/` if it exists as a plain file.
pub fn remove_image_upload_temp(root: &Path, dut_id: &str, name: &str, temp_name: &str) {
    let Ok(temp_name) = validate_temp_upload_name(temp_name) else {
        return;
    };
    let Ok(dir) = open(root, dut_id, name, false) else {
        return;
    };
    let Ok(image_dir) = open_plain_subdir(&dir, IMAGE_DIR) else {
        return;
    };
    if let Ok(meta) = image_dir.symlink_metadata(temp_name)
        && meta.is_file()
        && plain(&meta)
    {
        let _ = image_dir.remove_file(temp_name);
    }
}

/// Atomically commit a validated temporary upload into `<dut>/image/<final_name>`.
/// Returns the canonical MCP `fileId` (`image/<final_name>`).
pub fn commit_image_upload_temp(
    root: &Path,
    dut_id: &str,
    name: &str,
    temp_name: &str,
    final_name: &str,
    overwrite: bool,
) -> io::Result<String> {
    let temp_name = validate_temp_upload_name(temp_name)?;
    let final_name = validate_image_filename(final_name)?;
    let (_, dir) = open_dut_for_write(root, dut_id, name)?;
    let image_dir = open_subdir_for_write(&dir, IMAGE_DIR)?;
    if let Ok(existing) = image_dir.symlink_metadata(final_name) {
        if !overwrite {
            let _ = image_dir.remove_file(temp_name);
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "image '{IMAGE_DIR}/{final_name}' already exists (pass overwrite=true to replace)"
                ),
            ));
        }
        if !existing.is_file() || !plain(&existing) {
            let _ = image_dir.remove_file(temp_name);
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "existing image target is not a plain file",
            ));
        }
        image_dir.remove_file(final_name)?;
    }
    image_dir.rename(temp_name, &image_dir, final_name)?;
    Ok(format!("{IMAGE_DIR}/{final_name}"))
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub id: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime_unix_ms: Option<u64>,
    /// Persisted digest from the per-DUT hash manifest, present only when a
    /// still-valid entry exists (recorded at upload commit or by a prior
    /// streaming download). Omitted for legacy files never downloaded since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Maximum directory recursion depth when enumerating DUT artifacts.
const MAX_LIST_DEPTH: usize = 16;
/// Maximum number of artifact entries returned by [`list_files`].
const MAX_LIST_ENTRIES: usize = 10_000;

/// List regular files in the owned directory without following junctions or symlinks.
/// Each artifact carries its persisted SHA-256 when the per-DUT hash manifest
/// still holds a valid entry for its current size and modification time.
pub fn list_files(root: &Path, dut_id: &str, name: &str) -> io::Result<Vec<Artifact>> {
    let dir = open(root, dut_id, name, false)?;
    let hashes = open_hash_manifest(&dir).unwrap_or_default();
    let mut files = Vec::new();
    let mut pending = vec![(String::new(), 0usize)];
    while let Some((prefix, depth)) = pending.pop() {
        if files.len() >= MAX_LIST_ENTRIES {
            break;
        }
        let entries = if prefix.is_empty() {
            dir.entries()?
        } else {
            let metadata = dir.symlink_metadata(&prefix)?;
            if !metadata.is_dir() || !plain(&metadata) {
                continue;
            }
            dir.read_dir(&prefix)?
        };
        for entry in entries.flatten() {
            if files.len() >= MAX_LIST_ENTRIES {
                break;
            }
            let filename = entry.file_name();
            let Some(filename) = filename.to_str().filter(|name| public_filename(name)) else {
                continue;
            };
            let id = if prefix.is_empty() {
                filename.to_owned()
            } else {
                format!("{prefix}/{filename}")
            };
            if let Ok(metadata) = dir.symlink_metadata(&id)
                && plain(&metadata)
            {
                if metadata.is_dir() {
                    if depth + 1 < MAX_LIST_DEPTH {
                        pending.push((id, depth + 1));
                    }
                } else if metadata.is_file() {
                    let mtime_unix_ms = metadata.modified().ok().and_then(|ts| {
                        ts.into_std()
                            .duration_since(std::time::UNIX_EPOCH)
                            .ok()
                            .and_then(|d| u64::try_from(d.as_millis()).ok())
                    });
                    let sha256 = hashes.get(&id).and_then(|entry| {
                        (entry.bytes == metadata.len() && entry.mtime_unix_ms == mtime_unix_ms)
                            .then(|| entry.sha256.clone())
                    });
                    files.push(Artifact {
                        id,
                        bytes: metadata.len(),
                        mtime_unix_ms,
                        sha256,
                    });
                }
            }
        }
    }
    files.sort_unstable_by(|left, right| left.id.cmp(&right.id));
    Ok(files)
}

pub fn read_file(
    root: &Path,
    dut_id: &str,
    name: &str,
    file_id: &str,
    offset: u64,
) -> io::Result<(Vec<u8>, u64, bool)> {
    if file_id.len() > 4096 || !file_id.split('/').all(public_filename) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let dir = open(root, dut_id, name, false)?;
    let mut parent = dir;
    let mut parts = file_id.split('/');
    let filename = parts.next_back().ok_or(ErrorKind::InvalidInput)?;
    for directory in parts {
        let metadata = parent.symlink_metadata(directory)?;
        if !metadata.is_dir() || !plain(&metadata) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        parent = parent.open_dir(directory)?;
    }
    let metadata = parent.symlink_metadata(filename)?;
    if !metadata.is_file() || !plain(&metadata) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let mut file = parent.open(filename)?;
    let size = file.metadata()?.len();
    let offset = offset.min(size);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(16 * 1024).read_to_end(&mut bytes)?;
    let next = offset + bytes.len() as u64;
    Ok((bytes, next, next >= size))
}

/// Whole-artifact download visibility: every path segment must be a public
/// filename (no dotfiles, traversal separators, reserved Windows names, or
/// control characters), so an HTTP download sees exactly what `list_files`
/// and `read_file` expose.
#[must_use]
pub fn is_public_file_id(file_id: &str) -> bool {
    file_id.len() <= 4096 && !file_id.is_empty() && file_id.split('/').all(public_filename)
}

/// Open an owned DUT artifact for streaming reads with the same visibility and
/// containment rules as [`read_file`]: every segment is a public filename,
/// intermediate directories and the target are plain files/dirs (no reparse
/// points), and the DUT folder ownership is re-verified. Returns the opened
/// file, its byte size, and its modification time in Unix milliseconds so
/// callers can emit exact `Content-Length` and validator headers without
/// buffering the file.
pub fn open_owned_file(
    root: &Path,
    dut_id: &str,
    name: &str,
    file_id: &str,
) -> io::Result<(std::fs::File, u64, Option<u64>)> {
    if file_id.len() > 4096 || !file_id.split('/').all(public_filename) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let dir = open(root, dut_id, name, false)?;
    let mut parent = dir;
    let mut parts = file_id.split('/');
    let filename = parts.next_back().ok_or(ErrorKind::InvalidInput)?;
    for directory in parts {
        let metadata = parent.symlink_metadata(directory)?;
        if !metadata.is_dir() || !plain(&metadata) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        parent = parent.open_dir(directory)?;
    }
    let metadata = parent.symlink_metadata(filename)?;
    if !metadata.is_file() || !plain(&metadata) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let file = parent.open(filename)?;
    let cap_metadata = file.metadata()?;
    let size = cap_metadata.len();
    let mtime_unix_ms = cap_metadata.modified().ok().and_then(|ts| {
        ts.into_std()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    });
    Ok((file.into_std(), size, mtime_unix_ms))
}

const HASH_MANIFEST_FILE: &str = ".duthub-hashes.json";
const HASH_MANIFEST_TMP: &str = ".duthub-hashes.tmp";

/// Persisted SHA-256 digest for one artifact, invalidated by content length and
/// modification time. Lives in the per-DUT hash manifest (a dot file that
/// `public_filename` keeps out of every listing, read, and download path).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileHashEntry {
    pub sha256: String,
    pub bytes: u64,
    pub mtime_unix_ms: Option<u64>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileHashManifest {
    files: std::collections::BTreeMap<String, FileHashEntry>,
}

pub(crate) fn open_hash_manifest(
    dir: &Dir,
) -> io::Result<std::collections::BTreeMap<String, FileHashEntry>> {
    match dir.open(HASH_MANIFEST_FILE) {
        Ok(mut file) => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            let parsed: FileHashManifest = serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.to_string()))?;
            Ok(parsed.files)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(std::collections::BTreeMap::new()),
        Err(error) => Err(error),
    }
}

/// Load the per-DUT artifact hash manifest. A missing manifest yields an empty
/// map; a corrupt manifest also degrades to empty so downloads recompute and
/// rewrite hashes instead of failing.
pub fn load_file_hashes(
    root: &Path,
    dut_id: &str,
    name: &str,
) -> io::Result<std::collections::BTreeMap<String, FileHashEntry>> {
    let dir = open(root, dut_id, name, false)?;
    open_hash_manifest(&dir)
}

pub(crate) fn record_hash_manifest(
    dir: &Dir,
    file_id: &str,
    entry: FileHashEntry,
) -> io::Result<()> {
    let mut manifest = FileHashManifest {
        files: open_hash_manifest(dir)?,
    };
    manifest.files.insert(file_id.to_owned(), entry);
    write_hash_manifest(dir, &manifest)
}

pub(crate) fn remove_hash_manifest(dir: &Dir, file_id: &str) -> io::Result<()> {
    let mut files = open_hash_manifest(dir)?;
    if files.remove(file_id).is_none() {
        return Ok(());
    }
    write_hash_manifest(dir, &FileHashManifest { files })
}

fn write_hash_manifest(dir: &Dir, manifest: &FileHashManifest) -> io::Result<()> {
    let payload = serde_json::to_vec(manifest)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.to_string()))?;
    let tmp_name = format!("{HASH_MANIFEST_TMP}.{}", uuid::Uuid::new_v4().simple());
    let write_res = (|| {
        let mut tmp = dir.open_with(
            &tmp_name,
            cap_std::fs::OpenOptions::new().create_new(true).write(true),
        )?;
        tmp.write_all(&payload)?;
        tmp.flush()
    })();
    if let Err(err) = write_res {
        let _ = dir.remove_file(&tmp_name);
        return Err(err);
    }
    if let Err(err) = dir.rename(&tmp_name, dir, HASH_MANIFEST_FILE) {
        let _ = dir.remove_file(&tmp_name);
        return Err(err);
    }
    Ok(())
}

/// Persist the SHA-256 digest of one artifact into the per-DUT hash manifest.
///
/// Callers should pass the artifact's current byte size and modification time
/// so later lookups can detect stale entries (overwritten or rewritten files).
pub fn record_file_hash(
    root: &Path,
    dut_id: &str,
    name: &str,
    file_id: &str,
    sha256: &str,
    bytes: u64,
    mtime_unix_ms: Option<u64>,
) -> io::Result<()> {
    if !is_public_file_id(file_id) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let dir = open(root, dut_id, name, false)?;
    record_hash_manifest(
        &dir,
        file_id,
        FileHashEntry {
            sha256: sha256.to_owned(),
            bytes,
            mtime_unix_ms,
        },
    )
}

/// Look up a still-valid persisted SHA-256 for an artifact: the manifest entry
/// must match the artifact's current byte size and modification time, so an
/// overwritten or rewritten file recomputes its digest instead of reusing one.
#[must_use]
pub fn lookup_file_hash(
    root: &Path,
    dut_id: &str,
    name: &str,
    file_id: &str,
    bytes: u64,
    mtime_unix_ms: Option<u64>,
) -> Option<String> {
    let dir = open(root, dut_id, name, false).ok()?;
    let manifest = open_hash_manifest(&dir).ok()?;
    let entry = manifest.get(file_id)?;
    (entry.bytes == bytes && entry.mtime_unix_ms == mtime_unix_ms).then(|| entry.sha256.clone())
}

pub(crate) fn public_filename(filename: &str) -> bool {
    !filename.is_empty()
        && !filename.starts_with('.')
        && !filename.ends_with([' ', '.'])
        && filename.encode_utf16().count() <= 255
        && !filename.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
        && !filename.chars().any(char::is_control)
        && !crate::path_guard::is_windows_reserved_name(filename)
}

fn existing_or_create(root: &Path, dut_id: &str, original_name: &str) -> io::Result<(String, Dir)> {
    match open(root, dut_id, original_name, false) {
        Ok(dir) => return Ok((original_name.to_owned(), dir)),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let base = Dir::open_ambient_dir(root, ambient_authority())?;
    for entry in base.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_dir()
            && let Some(name) = name.to_str()
            && let Ok(dir) = open(root, dut_id, name, false)
        {
            return Ok((name.to_owned(), dir));
        }
    }
    open(root, dut_id, original_name, true).map(|dir| (original_name.to_owned(), dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifacts_cannot_overwrite_or_reuse_another_dut_directory() {
        let root = tempfile::tempdir().unwrap();
        let (mut file, path) = create_file(root.path(), "dut-a", "RK3576", "image.img").unwrap();
        file.write_all(b"data").unwrap();
        assert_eq!(path, root.path().join("RK3576").join("image.img"));
        assert!(create_file(root.path(), "dut-b", "RK3576", "distinct.png").is_err());
        assert!(create_file(root.path(), "dut-a", "RK3576", "image.img").is_err());
        assert!(create_file(root.path(), "dut-a", "../RK3576", "x").is_err());
        assert!(create_file(root.path(), "dut-a", "RK3576", "../x").is_err());
        assert!(!root.path().join("x").exists());
    }

    #[test]
    fn renamed_dut_uses_its_new_directory_for_late_results() {
        let root = tempfile::tempdir().unwrap();
        let logs = open_archive(root.path(), "dut-a", "Original").unwrap();
        create_new(&logs, "boot.log")
            .unwrap()
            .write_all(b"boot")
            .unwrap();
        drop(logs);
        assert!(rename_owned(root.path(), "dut-a", "Original", "RK3576").unwrap());
        let (_, screenshot) = create_file(root.path(), "dut-a", "Original", "frame.png").unwrap();
        assert_eq!(screenshot, root.path().join("RK3576/frame.png"));
        assert!(!root.path().join("Original").exists());
        let (bytes, next, eof) = read_file(
            root.path(),
            "dut-a",
            "RK3576",
            &format!("{SERIAL_LOGS_DIR}/boot.log"),
            0,
        )
        .unwrap();
        assert_eq!((bytes.as_slice(), next, eof), (b"boot".as_slice(), 4, true));
        for path in [
            "../outside",
            "C:/Windows",
            "logs/../frame.png",
            "frame.png:stream",
        ] {
            assert!(read_file(root.path(), "dut-a", "RK3576", path, 0).is_err());
        }
    }

    #[test]
    fn canonical_category_dirs_image_resolution_and_feedback_writes_work() {
        let root = tempfile::tempdir().unwrap();
        let (folder, dir) = open_dut_for_write(root.path(), "dut-cat", "BoardA").unwrap();
        assert_eq!(folder, "BoardA");
        // Category directories must be created lazily on first write, not eagerly on open.
        for category in DUT_CATEGORY_DIRS {
            assert!(
                !root.path().join("BoardA").join(category).exists(),
                "unused category dir should not be pre-created: {category}"
            );
        }
        let img_dir = open_subdir_for_write(&dir, IMAGE_DIR).unwrap();
        assert!(root.path().join("BoardA").join(IMAGE_DIR).is_dir());
        create_new(&img_dir, "update.img")
            .unwrap()
            .write_all(b"img")
            .unwrap();
        let resolved = resolve_owned_file(root.path(), "dut-cat", "BoardA", "update.img").unwrap();
        assert_eq!(
            resolved,
            root.path()
                .join("BoardA")
                .join(IMAGE_DIR)
                .join("update.img")
        );
        let resolved_rel =
            resolve_owned_file(root.path(), "dut-cat", "BoardA", "image/update.img").unwrap();
        assert_eq!(resolved_rel, resolved);

        let (file_id, path) = write_feedback_file(
            root.path(),
            "dut-cat",
            "BoardA",
            "20261127-note.md",
            b"# feedback\n",
        )
        .unwrap();
        assert_eq!(file_id, "feedback/20261127-note.md");
        assert!(path.is_file());
        assert!(
            write_feedback_file(root.path(), "dut-cat", "BoardA", "../escape.md", b"x").is_err()
        );
    }

    fn ownership_payload(error: &io::Error) -> &DirOwnedByAnother {
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<DirOwnedByAnother>())
            .expect("ownership conflict payload")
    }

    #[test]
    fn ownership_conflict_error_names_the_folder_and_its_owner() {
        let root = tempfile::tempdir().unwrap();
        let (mut file, _) = create_file(root.path(), "dut-a", "RK3576", "image.img").unwrap();
        file.write_all(b"data").unwrap();
        drop(file);

        let error = open(root.path(), "dut-b", "RK3576", false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let conflict = ownership_payload(&error);
        assert_eq!(conflict.directory, "RK3576");
        assert_eq!(conflict.owner, "dut-a");
        assert!(error.to_string().contains("owned by another DUT"));
    }

    #[test]
    fn orphaned_dir_is_detected_only_when_the_recorded_owner_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let live = ["dut-live", "dut-other"];
        let folder = root.path().join("RK3576");

        // A missing folder leaves nothing to decide.
        assert_eq!(
            orphaned_dir(root.path(), "dut-live", "RK3576", &live).unwrap(),
            None
        );

        // An unmarked folder is never offered, empty or not.
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(
            orphaned_dir(root.path(), "dut-live", "RK3576", &live).unwrap(),
            None
        );
        std::fs::write(folder.join("note.txt"), b"x").unwrap();
        assert_eq!(
            orphaned_dir(root.path(), "dut-live", "RK3576", &live).unwrap(),
            None
        );

        // Owned by the DUT itself: nothing to decide.
        std::fs::write(folder.join(OWNER), "dut-live").unwrap();
        assert_eq!(
            orphaned_dir(root.path(), "dut-live", "RK3576", &live).unwrap(),
            None
        );

        // Owned by another configured DUT: a conflict, not an orphan.
        std::fs::write(folder.join(OWNER), "dut-other").unwrap();
        assert_eq!(
            orphaned_dir(root.path(), "dut-live", "RK3576", &live).unwrap(),
            None
        );

        // Owned by a DUT that is no longer configured: orphaned.
        std::fs::write(folder.join(OWNER), "dut-dead").unwrap();
        assert_eq!(
            orphaned_dir(root.path(), "dut-live", "RK3576", &live).unwrap(),
            Some(OrphanedDir {
                directory: "RK3576".into(),
                owner: "dut-dead".into(),
            })
        );
    }

    #[test]
    fn takeover_hands_an_orphaned_folder_over_and_refuses_configured_owners() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("RK3576").join(OWNER);
        let (mut file, _) = create_file(root.path(), "dut-dead", "RK3576", "boot.log").unwrap();
        file.write_all(b"boot").unwrap();
        drop(file);

        // A configured DUT takes over the folder a removed DUT left behind.
        assert_eq!(
            take_over_orphaned_dir(root.path(), "dut-live", "RK3576", &["dut-live"]).unwrap(),
            Some(OrphanedDir {
                directory: "RK3576".into(),
                owner: "dut-dead".into(),
            })
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "dut-live");
        let files = list_files(root.path(), "dut-live", "RK3576").unwrap();
        assert_eq!(
            files
                .iter()
                .map(|file| file.id.as_str())
                .collect::<Vec<_>>(),
            ["boot.log"]
        );
        assert!(open(root.path(), "dut-dead", "RK3576", false).is_err());

        // Taking over again changes nothing.
        assert_eq!(
            take_over_orphaned_dir(root.path(), "dut-live", "RK3576", &["dut-live"]).unwrap(),
            None
        );

        // A folder owned by another configured DUT is never handed over.
        let error =
            take_over_orphaned_dir(root.path(), "dut-new", "RK3576", &["dut-live", "dut-new"])
                .unwrap_err();
        assert_eq!(ownership_payload(&error).owner, "dut-live");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "dut-live");

        // A folder without an owner marker cannot be taken over.
        std::fs::create_dir_all(root.path().join("BoardB")).unwrap();
        assert_eq!(
            take_over_orphaned_dir(root.path(), "dut-b", "BoardB", &["dut-b"])
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
    }
}
