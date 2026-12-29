//! Code-isolated flashing drivers, stateless target selection, and read-only probe allowlisting.
//!
//! All execution uses explicit argv arrays with zero shell interpolation. SoC-specific flags,
//! listing parsers, and gadget exclusions live inside each [`FlashDriver`] implementation under
//! [`drivers`].

#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use duthub_core::model::{FlashDriverKind, FlashToolPreset};
use duthub_core::process::{ProcessRunner, RealProcessRunner, resolve_executable};
use duthub_core::{DeviceError, DeviceResult, ProcessResult};

pub mod driver;
pub mod drivers;
pub mod selector;

pub use driver::{
    FlashDevice, FlashDeviceExclusion, FlashDeviceMode, FlashDriver, FlashDriverSpec,
    FlashListOutcome,
};
pub use drivers::driver_for;
pub use selector::{
    FlashSelectionSource, FlashTargetResolution, select_flash_target, validate_target_id,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(12);

/// Allowlist of read-only probe flags (`.specify/specs/004-security-sandbox/spec.md` #4).
pub const SAFE_ARGS: [&str; 6] = ["--help", "-h", "--version", "-V", "-v", "-?"];

#[must_use]
pub fn is_safe_args(args: &[String]) -> bool {
    !args.is_empty() && args.iter().all(|a| SAFE_ARGS.contains(&a.as_str()))
}

/// Facade dispatching flashing operations through the configured [`FlashDriver`].
pub struct FlashTester {
    runner: Arc<dyn ProcessRunner>,
}

impl std::fmt::Debug for FlashTester {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlashTester").finish_non_exhaustive()
    }
}

impl FlashTester {
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self { runner }
    }

    #[must_use]
    pub fn real() -> Self {
        Self::new(Arc::new(RealProcessRunner))
    }

    /// Probe a flash executable using the built-in driver's read-only check.
    pub fn probe_driver(
        &self,
        driver: FlashDriverKind,
        executable_spec: &str,
    ) -> DeviceResult<ProcessResult> {
        let exe = resolve_executable(executable_spec)?;
        driver_for(driver)?.probe(self.runner.as_ref(), &exe)
    }

    /// Probe a saved flash preset using its configured driver.
    pub fn probe_preset(&self, preset: &FlashToolPreset) -> DeviceResult<ProcessResult> {
        self.probe_driver(preset.driver, &preset.executable)
    }

    /// Run a read-only test using allowlisted flags and return the real [`ProcessResult`].
    pub fn run_test(&self, executable_spec: &str, args: &[String]) -> DeviceResult<ProcessResult> {
        if !is_safe_args(args) {
            return Err(DeviceError::Invalid(format!(
                "test arguments must be in {SAFE_ARGS:?}"
            )));
        }
        let exe = resolve_executable(executable_spec)?;
        self.runner.run(&exe, args, TEST_TIMEOUT)
    }

    /// Enumerate connected flashing devices using a driver and executable path/name.
    pub fn list_devices_driver(
        &self,
        driver: FlashDriverKind,
        executable_spec: &str,
    ) -> DeviceResult<FlashListOutcome> {
        let exe = resolve_executable(executable_spec)?;
        driver_for(driver)?.list_devices(self.runner.as_ref(), &exe)
    }

    /// Enumerate connected flashing devices using a saved preset.
    pub fn list_devices_preset(&self, preset: &FlashToolPreset) -> DeviceResult<FlashListOutcome> {
        self.list_devices_driver(preset.driver, &preset.executable)
    }

    /// Flash a pre-verified firmware image using the preset's driver adapter.
    pub fn upgrade_firmware_preset(
        &self,
        preset: &FlashToolPreset,
        verified_image: &Path,
        target_id: Option<&str>,
    ) -> DeviceResult<ProcessResult> {
        let exe = resolve_executable(&preset.executable)?;
        driver_for(preset.driver)?.flash_image(
            self.runner.as_ref(),
            &exe,
            verified_image,
            target_id,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    type RunnerCall = (PathBuf, Vec<String>, Duration);

    #[derive(Default)]
    struct MockRunner {
        calls: Mutex<Vec<RunnerCall>>,
        response: Mutex<Option<ProcessResult>>,
    }

    impl ProcessRunner for MockRunner {
        fn run(
            &self,
            exe: &Path,
            args: &[String],
            timeout: Duration,
        ) -> DeviceResult<ProcessResult> {
            self.calls
                .lock()
                .unwrap()
                .push((exe.to_path_buf(), args.to_vec(), timeout));
            Ok(self
                .response
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(ProcessResult {
                    exit_code: Some(0),
                    stdout: "upgrade_tool 2.46\n".into(),
                    stderr: String::new(),
                    elapsed_ms: 5,
                }))
        }
    }

    #[test]
    fn rejects_non_allowlisted_flags_without_spawning() {
        let runner = Arc::new(MockRunner::default());
        let tester = FlashTester::new(runner.clone());
        let err = tester
            .run_test("upgrade_tool", &["--list".to_owned()])
            .unwrap_err();
        assert!(matches!(err, DeviceError::Invalid(_)));
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn runs_safe_test_and_probe_driver() {
        let runner = Arc::new(MockRunner::default());
        let tester = FlashTester::new(runner.clone());
        let exe = std::env::current_exe().unwrap();
        let exe_str = exe.to_str().unwrap();

        let result = tester.run_test(exe_str, &["--help".to_owned()]).unwrap();
        assert!(result.stdout.contains("upgrade_tool"));

        let preset = FlashToolPreset {
            id: "preset-rk".into(),
            name: "RK".into(),
            driver: FlashDriverKind::RockchipUpgradeTool,
            executable: exe_str.to_owned(),
        };
        tester.probe_preset(&preset).unwrap();
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, ["--help"]);
        assert_eq!(calls[1].1, ["--help"]);
    }

    #[test]
    fn rockchip_driver_excludes_oh_gadget_and_non_empty_maskrom_serial() {
        let driver = driver_for(FlashDriverKind::RockchipUpgradeTool).unwrap();
        let oh_only = "List of rockusb connected(1)\r\nDevNo=1\tVid=0x2207,Pid=0x5000,LocationID=212\tMode=Maskrom\tSerialNo=ff01ff123456\r\n";
        let pre = select_flash_target(driver.parse_devices(oh_only, ""), None);
        assert_eq!(pre.devices.len(), 1);
        assert_eq!(pre.candidates, []);
        assert!(!pre.in_download);
        assert_eq!(
            pre.devices[0].excluded_reason,
            Some(FlashDeviceExclusion::ExcludedVidPid {
                vid_pid: "2207:5000".into()
            })
        );

        let mixed = "DevNo=1\tVid=0x2207,Pid=0x350b,LocationID=101\tMode=Maskrom\tSerialNo=gadget99\n\
                     DevNo=2\tVid=0x2207,Pid=0x350e,LocationID=202\tMode=Loader\tSerialNo=abc123\n";
        let res = select_flash_target(driver.parse_devices(mixed, ""), None);
        assert_eq!(res.devices.len(), 2);
        assert_eq!(
            res.devices[0].excluded_reason,
            Some(FlashDeviceExclusion::NonEmptySerial {
                mode: "Maskrom".into()
            })
        );
        assert!(res.devices[1].flashable);
        assert_eq!(res.devices[1].mode, FlashDeviceMode::Download);
        assert_eq!(res.devices[1].mode_raw, "Loader");
        assert!(res.in_download);
        assert_eq!(res.target_id.as_deref(), Some("202"));
        assert_eq!(res.selection_source, FlashSelectionSource::SingleCandidate);

        // Duplicate matching explicit target_id must be flagged ambiguous rather than picking first.
        let dup = "DevNo=1\tVid=0x2207,Pid=0x350b,LocationID=5555\tMode=Maskrom\tSerialNo=\n\
                   DevNo=2\tVid=0x2207,Pid=0x350b,LocationID=5555\tMode=Maskrom\tSerialNo=\n";
        let dup_res = select_flash_target(driver.parse_devices(dup, ""), Some("5555"));
        assert!(dup_res.ambiguous);
        assert!(dup_res.selected.is_none());
        assert_eq!(dup_res.selection_source, FlashSelectionSource::Ambiguous);

        // Underscore-prefixed tokens must not trigger Mode= key matching.
        assert_eq!(driver.parse_devices("foo_Mode=Loader\n", ""), []);
    }

    #[test]
    fn rockchip_driver_parses_abbreviated_lines_and_handles_ambiguous_targets() {
        let driver = driver_for(FlashDriverKind::RockchipUpgradeTool).unwrap();
        let abbr = "List of rockusb connected(1)\nMode=MASKROM\n";
        let abbr_res = select_flash_target(driver.parse_devices(abbr, ""), None);
        assert!(abbr_res.in_download);
        assert_eq!(abbr_res.devices[0].mode_raw, "MASKROM");

        let two = "DevNo=1\tVid=0x2207,Pid=0x350b,LocationID=1111\tMode=Maskrom\tSerialNo=\n\
                   DevNo=2\tVid=0x2207,Pid=0x350b,LocationID=2222\tMode=Maskrom\tSerialNo=\n";
        let ambig = select_flash_target(driver.parse_devices(two, ""), None);
        assert!(ambig.ambiguous);
        assert!(ambig.selected.is_none());
        assert!(!ambig.in_download);
        assert_eq!(ambig.selection_source, FlashSelectionSource::Ambiguous);

        let explicit = select_flash_target(driver.parse_devices(two, ""), Some("2222"));
        assert!(!explicit.ambiguous);
        assert!(explicit.in_download);
        assert_eq!(explicit.target_id.as_deref(), Some("2222"));
        assert_eq!(
            explicit.selection_source,
            FlashSelectionSource::ExplicitTarget
        );

        let missing = select_flash_target(driver.parse_devices(two, ""), Some("9999"));
        assert!(missing.selected.is_none());
        assert_eq!(missing.selection_source, FlashSelectionSource::None);
    }

    #[test]
    fn rockchip_driver_passes_target_flag_and_rejects_injection() {
        let mock = Arc::new(MockRunner::default());
        let tester = FlashTester::new(mock.clone());
        let exe = std::env::current_exe().unwrap();
        let preset = FlashToolPreset {
            id: "preset-rk".into(),
            name: "upgrade_tool".into(),
            driver: FlashDriverKind::RockchipUpgradeTool,
            executable: exe.to_string_lossy().into_owned(),
        };

        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("update.img");
        std::fs::write(&img, b"img").unwrap();

        tester
            .upgrade_firmware_preset(&preset, &img, Some("3133"))
            .unwrap();
        let calls = mock.calls.lock().unwrap();
        assert_eq!(
            calls[0].1,
            vec![
                "-s".to_owned(),
                "3133".to_owned(),
                "uf".to_owned(),
                img.to_string_lossy().into_owned()
            ]
        );

        assert!(validate_target_id("-evil").is_err());
        assert!(validate_target_id("3133;reboot").is_err());
        assert!(validate_target_id("../bad").is_err());
    }

    /// Minimal test-only driver proving `selector` and `FlashDriver` carry zero Rockchip coupling.
    struct StubAllwinnerDriver;

    impl FlashDriver for StubAllwinnerDriver {
        fn spec(&self) -> FlashDriverSpec {
            FlashDriverSpec {
                kind: FlashDriverKind::RockchipUpgradeTool,
                soc_vendor: "Allwinner",
                default_name: "xfel",
                default_executable: "xfel",
                allowed_image_extensions: &["fex", "img"],
                supports_target_select: true,
            }
        }

        fn probe(&self, runner: &dyn ProcessRunner, exe: &Path) -> DeviceResult<ProcessResult> {
            runner.run(exe, &["version".to_owned()], PROBE_TIMEOUT_STUB)
        }

        fn list_devices(
            &self,
            runner: &dyn ProcessRunner,
            exe: &Path,
        ) -> DeviceResult<FlashListOutcome> {
            let process = runner.run(exe, &["list".to_owned()], PROBE_TIMEOUT_STUB)?;
            let devices = self.parse_devices(&process.stdout, &process.stderr);
            Ok(FlashListOutcome { process, devices })
        }

        fn parse_devices(&self, stdout: &str, _stderr: &str) -> Vec<FlashDevice> {
            stdout
                .lines()
                .filter_map(|line| {
                    let trimmed = line.trim();
                    let target = trimmed.strip_prefix("FEL:")?;
                    Some(FlashDevice {
                        dev_no: None,
                        vid: Some("1f3a".into()),
                        pid: Some("efe8".into()),
                        target_id: Some(target.to_owned()),
                        mode: FlashDeviceMode::Download,
                        mode_raw: "FEL".into(),
                        serial_no: None,
                        flashable: true,
                        excluded_reason: None,
                        raw_line: trimmed.to_owned(),
                    })
                })
                .collect()
        }

        fn flash_image(
            &self,
            runner: &dyn ProcessRunner,
            exe: &Path,
            verified_image: &Path,
            target_id: Option<&str>,
        ) -> DeviceResult<ProcessResult> {
            let mut args = vec!["write-image".to_owned()];
            if let Some(tid) = target_id {
                args.push(validate_target_id(tid)?);
            }
            args.push(verified_image.to_string_lossy().into_owned());
            runner.run(exe, &args, PROBE_TIMEOUT_STUB)
        }
    }

    const PROBE_TIMEOUT_STUB: Duration = Duration::from_secs(5);

    #[test]
    fn stub_non_rockchip_driver_works_through_generic_selector() {
        let driver = StubAllwinnerDriver;
        assert_eq!(driver.spec().soc_vendor, "Allwinner");
        assert_eq!(driver.spec().allowed_image_extensions, &["fex", "img"]);
        let devices = driver.parse_devices("FEL:usb-1-2\n", "");
        let resolution = select_flash_target(devices, None);
        assert!(resolution.in_download);
        assert_eq!(resolution.target_id.as_deref(), Some("usb-1-2"));
        assert_eq!(resolution.devices[0].mode_raw, "FEL");
    }
}
