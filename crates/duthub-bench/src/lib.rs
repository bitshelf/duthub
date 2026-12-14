//! Deterministic realistic benchmark corpora shared by `duthub-bench` harnesses.

#![forbid(unsafe_code)]

use duthub_core::DutsFile;
use duthub_core::model::DutConfig;
use duthub_device::highlight::CompiledRule;

/// Build a deterministic ANSI-colored embedded Linux boot log of approximately `target_bytes`.
#[must_use]
pub fn sample_ansi_boot_log(target_bytes: usize) -> Vec<u8> {
    const LINES: &[&str] = &[
        "\x1b[32m[    0.000000]\x1b[0m Booting Linux on physical CPU 0x0000000000 [0x412fd050]\r\n",
        "\x1b[36m[    0.142819]\x1b[0m Machine model: Rockchip RK3576 EVB1 V10 Board\r\n",
        "\x1b[33m[    0.581204]\x1b[0m mmc0: new HS400 Enhanced strobe MMC card at address 0001\r\n",
        "\x1b[31m[    1.104592]\x1b[0m rk_gmac-dwmac 2a220000.ethernet: deferred probe pending\r\n",
        "[    1.894021] systemd[1]: Started Serial Getty on ttyFIQ0.\r\n",
        "\x1b[1;32mroot@rk3576-evb\x1b[0m:\x1b[1;34m/var/log\x1b[0m# dmesg | grep -i error\r\n",
    ];
    let mut buf = Vec::with_capacity(target_bytes + 128);
    let mut idx = 0usize;
    while buf.len() < target_bytes {
        buf.extend_from_slice(LINES[idx % LINES.len()].as_bytes());
        idx += 1;
    }
    buf
}

/// Build a deterministic 4 KiB garbled baud-mismatch byte buffer (~12% unexpected C0 controls).
#[must_use]
pub fn sample_garbled_rx(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| match i % 8 {
            0 => 0x01,
            3 => 0x7f,
            _ => b'A' + u8::try_from(i % 26).unwrap_or(0),
        })
        .collect()
}

/// Build realistic serial log lines and compiled highlight rules for regex benchmarks.
#[must_use]
pub fn sample_highlight_corpus() -> (Vec<String>, Vec<CompiledRule>) {
    let lines = (0..120)
        .map(|i| match i % 4 {
            0 => format!("[  {i:>3}.120400] ERROR: i2c-rk3x 2ac40000.i2c: timeout, ipd=0x10"),
            1 => format!("[  {i:>3}.240812] WARN: thermal_zone0: temperature 78400 mC"),
            2 => format!(
                "[  {i:>3}.390115] INFO: eth0: Link is Up - 1Gbps/Full - flow control rx/tx"
            ),
            _ => format!("root@board-a:~# uname -r && ip addr show eth0 # iter={i}"),
        })
        .collect();

    let rules = [
        (r"\bERROR\b.*", "#f87171"),
        (r"\bWARN\b.*", "#fbbf24"),
        (r"root@[^\s#]+#", "#34d399"),
        (r"\b0x[0-9a-fA-F]+\b", "#60a5fa"),
    ]
    .into_iter()
    .map(|(pat, color)| CompiledRule {
        regex: fancy_regex::Regex::new(pat).expect("valid static regex"),
        color: color.to_owned(),
    })
    .collect();

    (lines, rules)
}

/// Build a realistic `DutsFile` containing `count` configured `DutNode` entries.
#[must_use]
pub fn sample_duts_file(count: usize) -> DutsFile {
    let mut file = duthub_core::store::default_duts();
    for i in 0..count {
        let dut: DutConfig = serde_json::from_value(serde_json::json!({
            "id": format!("board-{i:02}"),
            "name": format!("RK3576 Bench Board #{i:02}"),
            "serial": {
                "host": "local",
                "port": format!("/dev/ttyUSB{i}"),
                "baud": 1_500_000
            },
            "relay": {
                "mode": "usb_serial",
                "host": "local",
                "node": format!("/dev/ttyACM{}", i / 4),
                "driver": "ch340",
                "channels": {
                    "power": u8::try_from((i % 4) + 1).unwrap_or(1),
                    "reset": u8::try_from(((i + 1) % 4) + 5).unwrap_or(5),
                    "download": u8::try_from(((i + 2) % 4) + 9).unwrap_or(9)
                }
            },
            "openocd": {
                "enabled": true,
                "host": "127.0.0.1",
                "tclPort": 6666 + u16::try_from(i).unwrap_or(0)
            }
        }))
        .expect("valid synthetic DutConfig");
        file.duts.push(dut);
    }
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_corpora_are_non_empty_and_valid() {
        assert!(sample_ansi_boot_log(4096).len() >= 4096);
        assert_eq!(sample_garbled_rx(4096).len(), 4096);
        let (lines, rules) = sample_highlight_corpus();
        assert_eq!(lines.len(), 120);
        assert_eq!(rules.len(), 4);
        let file = sample_duts_file(16);
        assert_eq!(file.duts.len(), 16);
    }
}
