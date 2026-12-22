//! Boot reference capture and split-log reference path helpers for `DaemonCore`.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use duthub_core::DutsFile;
use duthub_core::model::DutConfig;

const REFERENCE_DIR: &str = "references";
const REFERENCE_LOG: &str = "reference-boot.log";
const MAX_TEMP_CYCLE_BYTES: u64 = 256 * 1024;

/// Owner-scoped brand-new temporary capture file inside `<dut>/references/`.
///
/// Dropping this handle removes the temporary file after the writer has closed its OS handle.
#[derive(Debug)]
pub struct TempCycleFile {
    dir: duthub_core::dut_artifacts::Dir,
    name: String,
}

impl duthub_device::boot_reference::BootCycleFile for TempCycleFile {
    fn read_bytes(&self, max_bytes: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.dir
            .open(&self.name)?
            .take(max_bytes.min(MAX_TEMP_CYCLE_BYTES))
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

impl Drop for TempCycleFile {
    fn drop(&mut self) {
        let _ = self.dir.remove_file(&self.name);
    }
}

/// Create a brand-new temporary boot-learning capture file inside the DUT's owned `references/`
/// directory.
pub fn create_cycle_file(
    root: &Path,
    dut_id: &str,
    name: &str,
    cycle: usize,
) -> io::Result<(TempCycleFile, File)> {
    let (_dir_name, owner) = duthub_core::dut_artifacts::open_dut_for_write(root, dut_id, name)?;
    let dir = duthub_core::dut_artifacts::open_subdir_for_write(&owner, REFERENCE_DIR)?;
    let file_name = format!(".learn-cycle-{cycle}-{}.log", uuid::Uuid::new_v4());
    let file = dir
        .open_with(
            &file_name,
            duthub_core::dut_artifacts::OpenOptions::new()
                .write(true)
                .create_new(true),
        )?
        .into_std();
    Ok((
        TempCycleFile {
            dir,
            name: file_name,
        },
        file,
    ))
}

/// Resolve the validated non-empty boot reference file path for `dut`, if any.
#[must_use]
pub fn boot_reference_path(root: &Path, dut: &DutConfig) -> Option<PathBuf> {
    let configured = dut.serial.reference_log.as_deref()?.trim();
    if configured.is_empty() {
        return None;
    }
    let path = root.join(configured);
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        .then_some(path)
}

/// Convert an absolute boot reference file path back into a workspace-relative string.
#[must_use]
pub fn reference_path_text(root: &Path, path: &Path) -> String {
    let root = duthub_core::store::plain_path(root);
    let path = duthub_core::store::plain_path(path);
    path.strip_prefix(root)
        .unwrap_or(&path)
        .to_string_lossy()
        .into_owned()
}

/// Atomically persist captured boot reference text inside the DUT's owned `references/` directory.
pub fn save(root: &Path, dut_id: &str, name: &str, text: &str) -> io::Result<PathBuf> {
    let (dir_name, owner) = duthub_core::dut_artifacts::open_dut_for_write(root, dut_id, name)?;
    let directory = duthub_core::dut_artifacts::open_subdir_for_write(&owner, REFERENCE_DIR)?;
    let staged = format!(".reference-{}.tmp", uuid::Uuid::new_v4());
    let result = (|| {
        let mut file = directory.open_with(
            &staged,
            duthub_core::dut_artifacts::OpenOptions::new()
                .write(true)
                .create_new(true),
        )?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        directory.rename(&staged, &directory, REFERENCE_LOG)
    })();
    if result.is_err() {
        let _ = directory.remove_file(&staged);
    }
    result.map(|()| root.join(dir_name).join(REFERENCE_DIR).join(REFERENCE_LOG))
}

/// Record a learned relative reference log path on `dut_id` in `duts.json` and enable splitting.
pub fn record_learned_reference(
    file: &mut DutsFile,
    dut_id: &str,
    path: &str,
    min_similarity: Option<u8>,
) -> bool {
    let Some(dut) = file.duts.iter_mut().find(|dut| dut.id == dut_id) else {
        return false;
    };
    dut.serial.reference_log = Some(path.to_owned());
    dut.serial.split_logs = true;
    if let Some(similarity) = min_similarity {
        dut.serial.reference_similarity = Some(similarity);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_lookup_requires_a_configured_nonempty_file() {
        let mut dut: DutConfig = serde_json::from_value(serde_json::json!({
            "id": "dut-test",
            "name": "DUT Test",
            "serial": {"host": "local", "port": "COM3"}
        }))
        .expect("parse dut");
        let root = std::env::temp_dir().join(format!("duthub-boot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).expect("create temp root");

        assert_eq!(boot_reference_path(&root, &dut), None);
        let learned = save(&root, &dut.id, &dut.name, "DDR Version 1").expect("save reference");
        assert_eq!(boot_reference_path(&root, &dut), None);
        dut.serial.reference_log = Some(reference_path_text(&root, &learned));
        assert_eq!(boot_reference_path(&root, &dut), Some(learned.clone()));
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(learned)
            .expect("truncate reference");
        assert_eq!(boot_reference_path(&root, &dut), None);
        dut.serial.reference_log = Some("manual.log".to_owned());
        assert_eq!(boot_reference_path(&root, &dut), None);
        dut.serial.reference_log = Some(String::new());
        assert_eq!(boot_reference_path(&root, &dut), None);

        std::fs::remove_dir_all(root).expect("remove temp root");
    }

    #[test]
    fn record_learned_reference_updates_only_the_target_dut() {
        let mut file: DutsFile = serde_json::from_value(serde_json::json!({
            "version": 1,
            "duts": [
                {
                    "id": "dut-a",
                    "name": "DUT A",
                    "serial": {"host": "local", "port": "COM3", "referenceLog": ""}
                },
                {
                    "id": "dut-b",
                    "name": "DUT B",
                    "serial": {"host": "local", "port": "COM4", "referenceLog": "keep.log"}
                }
            ]
        }))
        .expect("parse duts");

        let learned = "DUT A/references/reference-boot.log";
        assert!(record_learned_reference(
            &mut file,
            "dut-a",
            learned,
            Some(92)
        ));
        assert!(!record_learned_reference(
            &mut file,
            "dut-missing",
            learned,
            Some(92)
        ));
        assert_eq!(file.duts[0].serial.reference_log.as_deref(), Some(learned));
        assert!(file.duts[0].serial.split_logs);
        assert_eq!(file.duts[0].serial.reference_similarity, Some(92));
        assert_eq!(
            file.duts[1].serial.reference_log.as_deref(),
            Some("keep.log")
        );
        assert!(!file.duts[1].serial.split_logs);
    }

    #[test]
    fn temp_cycle_file_reads_written_bytes_and_cleans_up_on_drop() {
        use duthub_device::boot_reference::BootCycleFile as _;

        let root = std::env::temp_dir().join(format!("duthub-cycle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).expect("create temp root");
        let refs_dir = root.join("DUT Cycle").join(REFERENCE_DIR);
        {
            let (temp, mut file) =
                create_cycle_file(&root, "dut-cycle", "DUT Cycle", 1).expect("create cycle file");
            file.write_all(b"DDR Version 1\nU-Boot SPL\n")
                .expect("write cycle bytes");
            file.sync_all().expect("sync cycle file");
            drop(file);
            assert_eq!(
                temp.read_bytes(1024).expect("read cycle bytes"),
                b"DDR Version 1\nU-Boot SPL\n"
            );
            assert_eq!(std::fs::read_dir(&refs_dir).expect("read refs").count(), 1);
        }
        assert_eq!(std::fs::read_dir(&refs_dir).expect("read refs").count(), 0);
        std::fs::remove_dir_all(root).expect("remove temp root");
    }
}
