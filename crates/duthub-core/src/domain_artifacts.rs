//! Capability-confined shared firmware image storage for DUT domains.
//!
//! Shared images live flat beneath `<workDir>/domains/<folder>/image/` with a
//! `.duthub-domain-id` ownership marker so reparenting a subdomain never moves
//! multi-GB firmware files on disk.
//!
//! Resolution order for a DUT flashing a firmware reference:
//! - `domain:<domainId>/image/<filename>`: explicitly checks that `<domainId>`
//!   is in the DUT's ancestor chain (fail-closed otherwise).
//! - `image/<filename>`: resolves strictly inside the DUT's private `image/`.
//! - `<filename>` (bare): checks DUT private `image/` first, then walks the
//!   DUT's ancestor domains nearest-first (`direct -> parent -> ... -> root`).

use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};

use cap_std::ambient_authority;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};

use crate::domain::{DomainTopology, ISOLATED_DOMAIN_ID, ROOT_DOMAIN_ID, validate_domain_id};
use crate::dut_artifacts::{
    ALLOWED_IMAGE_EXTENSIONS, FileHashEntry, IMAGE_DIR, create_new, is_allowed_image_extension,
    name_component, open_hash_manifest, open_plain_subdir, open_subdir_for_write, plain,
    public_filename, record_hash_manifest, remove_hash_manifest, resolve_owned_file,
    validate_image_filename, validate_temp_upload_name,
};

/// Visible container folder under `<workDir>` holding per-domain shared image folders.
pub const DOMAINS_DIR: &str = "domains";
/// Ownership marker written inside each `<workDir>/domains/<folder>/` directory.
pub const DOMAIN_OWNER_MARKER: &str = ".duthub-domain-id";
/// Prefix used in canonical cross-scope image IDs (`domain:<id>/image/<filename>`).
pub const DOMAIN_IMAGE_ID_PREFIX: &str = "domain:";
/// Maximum owner marker bytes read during verification.
const MAX_OWNER_BYTES: u64 = 256;

/// Payload attached to `io::Error` when a domain folder is owned by another domain ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainDirOwnedByAnother {
    pub directory: String,
    pub owner: String,
}

impl std::fmt::Display for DomainDirOwnedByAnother {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "domain directory '{DOMAINS_DIR}/{}' is owned by another domain ({})",
            self.directory, self.owner
        )
    }
}

impl std::error::Error for DomainDirOwnedByAnother {}

/// A domain folder whose marker references a domain ID no longer present in `duts.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedDomainDir {
    pub directory: String,
    pub owner: String,
}

/// Metadata for one shared firmware image file inside a domain's `image/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainImageEntry {
    /// Canonical MCP image reference: `domain:<domainId>/image/<filename>`.
    pub id: String,
    pub filename: String,
    pub domain_id: String,
    pub domain_name: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Parsed firmware image reference accepted by MCP and daemon flash paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageRef<'a> {
    /// Explicit DUT-private image: `image/<filename>`.
    DutPrivate(&'a str),
    /// Explicit domain-shared image: `domain:<domainId>/image/<filename>`.
    DomainExplicit {
        domain_id: &'a str,
        filename: &'a str,
    },
    /// Bare filename resolved nearest-first (`DUT private -> own domain -> ... -> root`).
    Bare(&'a str),
}

/// Resolved owning scope of a firmware image path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSourceScope {
    Dut(String),
    Domain {
        domain_id: String,
        domain_name: String,
    },
}

/// Verified absolute path and metadata for a firmware image ready for flashing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedImage {
    pub path: PathBuf,
    pub scope: ImageSourceScope,
    pub canonical_file_id: String,
    pub basename: String,
}

/// Errors produced when parsing or resolving a DUT/inherited image reference.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ResolveImageError {
    #[error("invalid image reference: {0}")]
    InvalidRef(String),
    #[error("domain '{domain_id}' is not an ancestor of DUT '{dut_id}'")]
    DomainUnauthorized { domain_id: String, dut_id: String },
    #[error("image not found: {0}")]
    NotFound(String),
    #[error("image I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Validate a domain folder name under `<workDir>/domains/`.
pub fn domain_folder_component(name: &str) -> io::Result<&str> {
    let clean = name_component(name)?;
    if clean.starts_with('.') {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "domain folder name must not start with '.'",
        ));
    }
    Ok(clean)
}

fn validate_domain_ref_id(domain_id: &str) -> io::Result<&str> {
    let trimmed = domain_id.trim();
    if trimmed == ROOT_DOMAIN_ID {
        return Ok(ROOT_DOMAIN_ID);
    }
    validate_domain_id(trimmed)
        .map_err(|err| io::Error::new(ErrorKind::InvalidInput, err.to_string()))
}

fn marker_text(dir: &Dir) -> io::Result<String> {
    let mut bytes = Vec::new();
    let max_read = MAX_OWNER_BYTES + 1;
    dir.open(DOMAIN_OWNER_MARKER)?
        .take(max_read)
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OWNER_BYTES {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domain ownership marker exceeds maximum allowed size",
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

fn write_marker_atomic(dir: &Dir, domain_id: &str) -> io::Result<()> {
    let tmp_name = format!(".duthub-domain-id.{}.tmp", uuid::Uuid::new_v4().simple());
    let mut tmp = dir.open_with(
        &tmp_name,
        cap_std::fs::OpenOptions::new().create_new(true).write(true),
    )?;
    let write_res = tmp
        .write_all(domain_id.as_bytes())
        .and_then(|()| tmp.sync_all());
    drop(tmp);
    if let Err(err) = write_res {
        let _ = dir.remove_file(&tmp_name);
        return Err(err);
    }
    if let Err(err) = dir.rename(&tmp_name, dir, DOMAIN_OWNER_MARKER) {
        let _ = dir.remove_file(&tmp_name);
        return Err(err);
    }
    Ok(())
}

fn open_domains_container(root: &Path, create: bool) -> io::Result<Dir> {
    let root_dir = Dir::open_ambient_dir(root, ambient_authority())?;
    if create {
        match root_dir.create_dir(DOMAINS_DIR) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let meta = root_dir.symlink_metadata(DOMAINS_DIR)?;
    if !meta.is_dir() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domains container directory must be a plain folder",
        ));
    }
    root_dir.open_dir(DOMAINS_DIR)
}

/// Open `<root>/domains/<folder_name>` with ownership marker verification.
pub fn open_domain_dir(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    create: bool,
) -> io::Result<Dir> {
    let domain_id = validate_domain_ref_id(domain_id)?;
    let folder = domain_folder_component(folder_name)?;
    let container = open_domains_container(root, create)?;
    if create {
        match container.create_dir(folder) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let meta = container.symlink_metadata(folder)?;
    if !meta.is_dir() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domain directory must be a plain folder",
        ));
    }
    let dir = container.open_dir(folder)?;
    if create && !dir.exists(DOMAIN_OWNER_MARKER) && dir.entries()?.next().is_none() {
        match write_marker_atomic(&dir, domain_id) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    let owner_meta = dir.symlink_metadata(DOMAIN_OWNER_MARKER)?;
    if !owner_meta.is_file() || !plain(&owner_meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "invalid domain ownership marker",
        ));
    }
    let owner = marker_text(&dir)?;
    if owner != domain_id {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            DomainDirOwnedByAnother {
                directory: folder.to_owned(),
                owner,
            },
        ));
    }
    Ok(dir)
}

/// Create `<root>/domains/<folder>/image/` if absent and return its filesystem path.
pub fn ensure_domain_image_dir(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
) -> io::Result<PathBuf> {
    let folder = domain_folder_component(folder_name)?;
    let dir = open_domain_dir(root, domain_id, folder, true)?;
    let _ = open_subdir_for_write(&dir, IMAGE_DIR)?;
    Ok(root.join(DOMAINS_DIR).join(folder).join(IMAGE_DIR))
}

fn folder_owner(container: &Dir, folder: &str) -> io::Result<Option<(Dir, String)>> {
    let meta = match container.symlink_metadata(folder) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !meta.is_dir() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domain directory must be a plain folder",
        ));
    }
    let dir = container.open_dir(folder)?;
    let owner_meta = match dir.symlink_metadata(DOMAIN_OWNER_MARKER) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !owner_meta.is_file() || !plain(&owner_meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "invalid domain ownership marker",
        ));
    }
    let owner = marker_text(&dir)?;
    Ok(Some((dir, owner)))
}

/// Report a domain folder whose ownership marker names a domain ID absent from `live`.
pub fn orphaned_domain_dir(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    live: &[&str],
) -> io::Result<Option<OrphanedDomainDir>> {
    let folder = domain_folder_component(folder_name)?;
    let container = match open_domains_container(root, false) {
        Ok(dir) => dir,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some((_, owner)) = folder_owner(&container, folder)? else {
        return Ok(None);
    };
    if owner == domain_id || live.contains(&owner.as_str()) {
        return Ok(None);
    }
    Ok(Some(OrphanedDomainDir {
        directory: folder.to_owned(),
        owner,
    }))
}

/// Transfer ownership of an orphaned domain folder to `domain_id`.
pub fn take_over_orphaned_domain_dir(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    live: &[&str],
) -> io::Result<Option<OrphanedDomainDir>> {
    let domain_id = validate_domain_ref_id(domain_id)?;
    let folder = domain_folder_component(folder_name)?;
    let container = open_domains_container(root, false)?;
    let Some((dir, owner)) = folder_owner(&container, folder)? else {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("domain directory '{DOMAINS_DIR}/{folder}' has no owner marker"),
        ));
    };
    if owner == domain_id {
        return Ok(None);
    }
    if owner == ROOT_DOMAIN_ID || owner == ISOLATED_DOMAIN_ID || live.contains(&owner.as_str()) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            DomainDirOwnedByAnother {
                directory: folder.to_owned(),
                owner,
            },
        ));
    }
    write_marker_atomic(&dir, domain_id)?;
    Ok(Some(OrphanedDomainDir {
        directory: folder.to_owned(),
        owner,
    }))
}

/// Create a temporary upload file inside `<root>/domains/<folder>/image/`.
pub fn create_domain_image_upload_temp(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    temp_name: &str,
) -> io::Result<(std::fs::File, PathBuf)> {
    let temp_name = validate_temp_upload_name(temp_name)?;
    let folder = domain_folder_component(folder_name)?;
    let dir = open_domain_dir(root, domain_id, folder, true)?;
    let image_dir = open_subdir_for_write(&dir, IMAGE_DIR)?;
    let file = create_new(&image_dir, temp_name)?;
    Ok((
        file,
        root.join(DOMAINS_DIR)
            .join(folder)
            .join(IMAGE_DIR)
            .join(temp_name),
    ))
}

/// Open an existing temporary upload file for writing via capability-confined `cap_std`.
pub fn open_domain_image_upload_temp_for_write(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    temp_name: &str,
) -> io::Result<std::fs::File> {
    let temp_name = validate_temp_upload_name(temp_name)?;
    let dir = open_domain_dir(root, domain_id, folder_name, false)?;
    let image_dir = open_plain_subdir(&dir, IMAGE_DIR)?;
    let meta = image_dir.symlink_metadata(temp_name)?;
    if !meta.is_file() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "temporary upload target must be a plain regular file",
        ));
    }
    let file = image_dir.open_with(temp_name, cap_std::fs::OpenOptions::new().write(true))?;
    Ok(file.into_std())
}

/// Look up a cached SHA-256 digest for a domain image if byte size and mtime still match.
#[must_use]
pub fn lookup_domain_file_hash(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    filename: &str,
    bytes: u64,
    mtime_unix_ms: Option<u64>,
) -> Option<String> {
    let filename = validate_image_filename(filename).ok()?;
    let dir = open_domain_dir(root, domain_id, folder_name, false).ok()?;
    let hashes = open_hash_manifest(&dir).ok()?;
    let rel = format!("{IMAGE_DIR}/{filename}");
    hashes.get(&rel).and_then(|entry| {
        (entry.bytes == bytes && entry.mtime_unix_ms == mtime_unix_ms).then(|| entry.sha256.clone())
    })
}

/// Remove a temporary upload file inside `<root>/domains/<folder>/image/` if present.
pub fn remove_domain_image_upload_temp(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    temp_name: &str,
) {
    let Ok(temp_name) = validate_temp_upload_name(temp_name) else {
        return;
    };
    let Ok(dir) = open_domain_dir(root, domain_id, folder_name, false) else {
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

/// Atomically commit a staged temporary upload into `<root>/domains/<folder>/image/<final_name>`.
/// Returns the canonical reference `domain:<domainId>/image/<final_name>`.
pub fn commit_domain_image_upload_temp(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    temp_name: &str,
    final_name: &str,
    overwrite: bool,
) -> io::Result<String> {
    let temp_name = validate_temp_upload_name(temp_name)?;
    let final_name = validate_image_filename(final_name)?;
    let domain_id = validate_domain_ref_id(domain_id)?;
    let dir = open_domain_dir(root, domain_id, folder_name, true)?;
    let image_dir = open_subdir_for_write(&dir, IMAGE_DIR)?;
    if let Ok(existing) = image_dir.symlink_metadata(final_name) {
        if !overwrite {
            let _ = image_dir.remove_file(temp_name);
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                format!(
                    "domain image '{DOMAIN_IMAGE_ID_PREFIX}{domain_id}/{IMAGE_DIR}/{final_name}' already exists (pass overwrite=true to replace)"
                ),
            ));
        }
        if !existing.is_file() || !plain(&existing) {
            let _ = image_dir.remove_file(temp_name);
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "existing domain image target is not a plain file",
            ));
        }
        let backup_name = format!(".bak-{}.part", uuid::Uuid::new_v4().simple());
        image_dir.rename(final_name, &image_dir, &backup_name)?;
        if let Err(err) = image_dir.rename(temp_name, &image_dir, final_name) {
            let _ = image_dir.rename(&backup_name, &image_dir, final_name);
            let _ = image_dir.remove_file(temp_name);
            return Err(err);
        }
        let _ = image_dir.remove_file(&backup_name);
    } else if let Err(err) = image_dir.rename(temp_name, &image_dir, final_name) {
        let _ = image_dir.remove_file(temp_name);
        return Err(err);
    }
    Ok(format!(
        "{DOMAIN_IMAGE_ID_PREFIX}{domain_id}/{IMAGE_DIR}/{final_name}"
    ))
}

/// Persist a SHA-256 digest for a domain shared image inside the domain folder's manifest.
pub fn record_domain_file_hash(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    filename: &str,
    sha256: &str,
    bytes: u64,
    mtime_unix_ms: Option<u64>,
) -> io::Result<()> {
    let filename = validate_image_filename(filename)?;
    let rel = format!("{IMAGE_DIR}/{filename}");
    let dir = open_domain_dir(root, domain_id, folder_name, false)?;
    record_hash_manifest(
        &dir,
        &rel,
        FileHashEntry {
            sha256: sha256.to_owned(),
            bytes,
            mtime_unix_ms,
        },
    )
}

/// List shared firmware images inside `<root>/domains/<folder_name>/image/`.
///
/// Missing container or domain directories return an empty list.
pub fn list_domain_images(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
) -> io::Result<Vec<DomainImageEntry>> {
    let dir = match open_domain_dir(root, domain_id, folder_name, false) {
        Ok(dir) => dir,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let image_dir = match open_plain_subdir(&dir, IMAGE_DIR) {
        Ok(sub) => sub,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let hashes = open_hash_manifest(&dir).unwrap_or_default();
    let mut entries = Vec::new();
    for item in image_dir.entries()? {
        let Ok(item) = item else {
            continue;
        };
        let Ok(filename) = item.file_name().into_string() else {
            continue;
        };
        if !public_filename(&filename) || !is_allowed_image_extension(&filename) {
            continue;
        }
        let Ok(meta) = image_dir.symlink_metadata(&filename) else {
            continue;
        };
        if !meta.is_file() || !plain(&meta) {
            continue;
        }
        let mtime_unix_ms = meta.modified().ok().and_then(|ts| {
            ts.into_std()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| u64::try_from(d.as_millis()).ok())
        });
        let rel = format!("{IMAGE_DIR}/{filename}");
        let sha256 = hashes.get(&rel).and_then(|entry| {
            (entry.bytes == meta.len() && entry.mtime_unix_ms == mtime_unix_ms)
                .then(|| entry.sha256.clone())
        });
        entries.push(DomainImageEntry {
            id: format!("{DOMAIN_IMAGE_ID_PREFIX}{domain_id}/{IMAGE_DIR}/{filename}"),
            filename,
            domain_id: domain_id.to_owned(),
            domain_name: folder_name.to_owned(),
            bytes: meta.len(),
            mtime_unix_ms,
            sha256,
        });
    }
    entries.sort_unstable_by(|a, b| a.filename.cmp(&b.filename));
    Ok(entries)
}

/// Resolve an existing regular shared image path inside `<root>/domains/<folder_name>/image/`.
pub fn resolve_domain_image(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    filename: &str,
) -> io::Result<PathBuf> {
    let folder = domain_folder_component(folder_name)?;
    let filename = validate_image_filename(filename)?;
    let dir = open_domain_dir(root, domain_id, folder, false)?;
    let image_dir = open_plain_subdir(&dir, IMAGE_DIR)?;
    let meta = image_dir.symlink_metadata(filename)?;
    if !meta.is_file() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domain image must be a plain regular file",
        ));
    }
    Ok(root
        .join(DOMAINS_DIR)
        .join(folder)
        .join(IMAGE_DIR)
        .join(filename))
}

/// Open a shared domain image for streaming HTTP download.
pub fn open_domain_image_for_read(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    filename: &str,
) -> io::Result<(std::fs::File, u64, Option<u64>)> {
    let filename = validate_image_filename(filename)?;
    let dir = open_domain_dir(root, domain_id, folder_name, false)?;
    let image_dir = open_plain_subdir(&dir, IMAGE_DIR)?;
    let meta = image_dir.symlink_metadata(filename)?;
    if !meta.is_file() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domain image must be a plain regular file",
        ));
    }
    let file = image_dir.open(filename)?;
    let file_meta = file.metadata()?;
    let mtime_unix_ms = file_meta.modified().ok().and_then(|ts| {
        ts.into_std()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    });
    Ok((file.into_std(), file_meta.len(), mtime_unix_ms))
}

/// Delete a shared image file inside `<root>/domains/<folder_name>/image/`.
pub fn delete_domain_image(
    root: &Path,
    domain_id: &str,
    folder_name: &str,
    filename: &str,
) -> io::Result<()> {
    let filename = validate_image_filename(filename)?;
    let dir = open_domain_dir(root, domain_id, folder_name, false)?;
    let image_dir = open_plain_subdir(&dir, IMAGE_DIR)?;
    let meta = image_dir.symlink_metadata(filename)?;
    if !meta.is_file() || !plain(&meta) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "domain image target must be a plain regular file",
        ));
    }
    image_dir.remove_file(filename)?;
    let rel = format!("{IMAGE_DIR}/{filename}");
    let _ = remove_hash_manifest(&dir, &rel);
    Ok(())
}

/// Parse a firmware image reference (`domain:<id>/image/<file>`, `image/<file>`, or `<file>`).
pub fn parse_image_ref(file_id: &str) -> Result<ImageRef<'_>, ResolveImageError> {
    let trimmed = file_id.trim();
    if trimmed.is_empty()
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
    {
        return Err(ResolveImageError::InvalidRef(format!(
            "'{file_id}' is not a valid image reference"
        )));
    }
    if let Some(rest) = trimmed.strip_prefix(DOMAIN_IMAGE_ID_PREFIX) {
        let Some((domain_id, sub)) = rest.split_once('/') else {
            return Err(ResolveImageError::InvalidRef(format!(
                "'{file_id}' must use 'domain:<domainId>/image/<filename>'"
            )));
        };
        let domain_id = validate_domain_ref_id(domain_id)
            .map_err(|err| ResolveImageError::InvalidRef(err.to_string()))?;
        let Some((subdir, filename)) = sub.split_once('/') else {
            return Err(ResolveImageError::InvalidRef(format!(
                "'{file_id}' must use 'domain:<domainId>/image/<filename>'"
            )));
        };
        if subdir != IMAGE_DIR || filename.contains('/') {
            return Err(ResolveImageError::InvalidRef(format!(
                "'{file_id}' must use 'domain:<domainId>/image/<filename>'"
            )));
        }
        let filename = validate_image_filename(filename)
            .map_err(|err| ResolveImageError::InvalidRef(err.to_string()))?;
        return Ok(ImageRef::DomainExplicit {
            domain_id,
            filename,
        });
    }
    if let Some((subdir, filename)) = trimmed.split_once('/') {
        if subdir != IMAGE_DIR || filename.contains('/') {
            return Err(ResolveImageError::InvalidRef(format!(
                "'{file_id}' must be '<filename>', 'image/<filename>', or 'domain:<domainId>/image/<filename>' ending with {}",
                ALLOWED_IMAGE_EXTENSIONS
                    .iter()
                    .map(|ext| format!(".{ext}"))
                    .collect::<Vec<_>>()
                    .join("/")
            )));
        }
        let filename = validate_image_filename(filename)
            .map_err(|err| ResolveImageError::InvalidRef(err.to_string()))?;
        return Ok(ImageRef::DutPrivate(filename));
    }
    let filename = validate_image_filename(trimmed)
        .map_err(|err| ResolveImageError::InvalidRef(err.to_string()))?;
    Ok(ImageRef::Bare(filename))
}

/// Resolve a firmware image reference for `dut_id` across its private folder and ancestor domains.
pub fn resolve_dut_or_inherited_image(
    root: &Path,
    dut_id: &str,
    dut_name: &str,
    topology: &DomainTopology,
    file_id: &str,
) -> Result<ResolvedImage, ResolveImageError> {
    let parsed = parse_image_ref(file_id)?;
    match parsed {
        ImageRef::DutPrivate(filename) => {
            let rel = format!("{IMAGE_DIR}/{filename}");
            match resolve_owned_file(root, dut_id, dut_name, &rel) {
                Ok(path) => Ok(ResolvedImage {
                    path,
                    scope: ImageSourceScope::Dut(dut_id.to_owned()),
                    canonical_file_id: rel,
                    basename: filename.to_owned(),
                }),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    Err(ResolveImageError::NotFound(rel))
                }
                Err(err) => Err(ResolveImageError::Io(err)),
            }
        }
        ImageRef::DomainExplicit {
            domain_id,
            filename,
        } => {
            let ancestors = topology.ancestors_of_dut(dut_id);
            if !ancestors.iter().any(|ancestor| ancestor == domain_id) {
                return Err(ResolveImageError::DomainUnauthorized {
                    domain_id: domain_id.to_owned(),
                    dut_id: dut_id.to_owned(),
                });
            }
            let Some(folder) = topology.domain_folder_name(domain_id) else {
                return Err(ResolveImageError::NotFound(format!(
                    "{DOMAIN_IMAGE_ID_PREFIX}{domain_id}/{IMAGE_DIR}/{filename}"
                )));
            };
            let canonical = format!("{DOMAIN_IMAGE_ID_PREFIX}{domain_id}/{IMAGE_DIR}/{filename}");
            match resolve_domain_image(root, domain_id, folder, filename) {
                Ok(path) => Ok(ResolvedImage {
                    path,
                    scope: ImageSourceScope::Domain {
                        domain_id: domain_id.to_owned(),
                        domain_name: folder.to_owned(),
                    },
                    canonical_file_id: canonical,
                    basename: filename.to_owned(),
                }),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    Err(ResolveImageError::NotFound(canonical))
                }
                Err(err) => Err(ResolveImageError::Io(err)),
            }
        }
        ImageRef::Bare(filename) => {
            // Prefer the DUT's private image first. Only continue fallback on `NotFound`
            // so tampering or permission errors fail closed instead of flashing a parent image.
            let private_rel = format!("{IMAGE_DIR}/{filename}");
            match resolve_owned_file(root, dut_id, dut_name, &private_rel) {
                Ok(path) => {
                    return Ok(ResolvedImage {
                        path,
                        scope: ImageSourceScope::Dut(dut_id.to_owned()),
                        canonical_file_id: private_rel,
                        basename: filename.to_owned(),
                    });
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(ResolveImageError::Io(err)),
            }
            // Fall back to legacy bare file inside DUT root directory.
            match resolve_owned_file(root, dut_id, dut_name, filename) {
                Ok(path) => {
                    return Ok(ResolvedImage {
                        path,
                        scope: ImageSourceScope::Dut(dut_id.to_owned()),
                        canonical_file_id: filename.to_owned(),
                        basename: filename.to_owned(),
                    });
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(ResolveImageError::Io(err)),
            }
            // Search ancestor domains nearest-first (`direct -> parent -> ... -> root`).
            for domain_id in topology.ancestors_of_dut(dut_id) {
                let Some(folder) = topology.domain_folder_name(&domain_id) else {
                    continue;
                };
                match resolve_domain_image(root, &domain_id, folder, filename) {
                    Ok(path) => {
                        return Ok(ResolvedImage {
                            path,
                            scope: ImageSourceScope::Domain {
                                domain_id: domain_id.clone(),
                                domain_name: folder.to_owned(),
                            },
                            canonical_file_id: format!(
                                "{DOMAIN_IMAGE_ID_PREFIX}{domain_id}/{IMAGE_DIR}/{filename}"
                            ),
                            basename: filename.to_owned(),
                        });
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(ResolveImageError::Io(err)),
                }
            }
            Err(ResolveImageError::NotFound(filename.to_owned()))
        }
    }
}
