//! Headless alert notification center (`AlertItem` queue, deduplication,
//! per-DUT enable/disable, and per-source suppression).
//!
//! `AlertCenter` lives in `duthub-core` so `duthubd` owns the canonical alert
//! queue and pushes structured [`AlertItem`] events over IPC/SSH to connected
//! thin clients (GPUI / TUI). Clients localize [`AlertText::Templated`] using
//! their own locale catalog while displaying [`AlertText::Raw`] verbatim.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::model::AlertSettings;

/// Deduplication window for the same `(dut_id, source)`.
pub const DEDUP_WINDOW: Duration = Duration::from_secs(30);

/// Global pending-queue cap. When reached, only items of the *same* source are
/// evicted (oldest first) so a noisy source can never displace device alerts.
pub const MAX_PENDING: usize = 64;

/// Per-source pending quota.
pub const MAX_PENDING_PER_SOURCE: usize = 16;

/// Stable source of an alert (persisted in settings suppression lists).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AlertSource {
    Heartbeat,
    Serial,
    Control,
    Flash,
    Agent,
    Relay,
    AgentNotice,
    SerialGarbled,
    Media,
    UsbDebug,
    /// A DUT folder is owned by a DUT that is no longer configured and waits
    /// for the operator to hand it over.
    DutDirectory,
}

impl AlertSource {
    /// All alert sources selectable in settings and suppression UIs.
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::DutDirectory,
            Self::UsbDebug,
            Self::Media,
            Self::Relay,
            Self::Heartbeat,
            Self::Serial,
            Self::Control,
            Self::Flash,
            Self::Agent,
            Self::SerialGarbled,
            Self::AgentNotice,
        ]
    }

    /// Stable key persisted in `settings.json` / `duts.json`.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Heartbeat => "heartbeat",
            Self::Serial => "serial",
            Self::Control => "control",
            Self::Flash => "flash",
            Self::Agent => "agent",
            Self::Relay => "relay",
            Self::AgentNotice => "agentNotice",
            Self::SerialGarbled => "serialGarbled",
            Self::Media => "media",
            Self::UsbDebug => "usbDebug",
            Self::DutDirectory => "dutDirectory",
        }
    }

    /// Restore a source from its persisted key; unknown keys return `None`.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "heartbeat" => Some(Self::Heartbeat),
            "serial" => Some(Self::Serial),
            "control" => Some(Self::Control),
            "flash" => Some(Self::Flash),
            "agent" => Some(Self::Agent),
            "relay" => Some(Self::Relay),
            "agentNotice" => Some(Self::AgentNotice),
            "serialGarbled" => Some(Self::SerialGarbled),
            "media" => Some(Self::Media),
            "usbDebug" => Some(Self::UsbDebug),
            "dutDirectory" => Some(Self::DutDirectory),
            _ => None,
        }
    }
}

/// Severity of one alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertLevel {
    Info,
    #[default]
    Warning,
    Error,
}

/// Localizable template identifier rendered on thin clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AlertCode {
    HeartbeatLost,
    ControlFailed,
    RelayBoardOffline,
    MediaDisconnected,
    UsbDebugDisconnected,
    SerialOpenFailed,
    SerialGarbled,
    AgentNotice,
    /// A DUT folder still carries the owner marker of a removed DUT; the
    /// operator decides whether the configured DUT takes it over.
    DutDirectoryOrphaned,
    /// A protected operation ended with an unknown outcome and locked the DUT
    /// until the operator inspects hardware and marks it safe to recover.
    NeedsInspection,
}

/// Structured alert message carried over IPC so remote clients render in their
/// own locale without translating agent-submitted or raw driver text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AlertText {
    /// Raw text (agent `notify_user` or driver diagnostics), never translated.
    Raw { title: String, detail: String },
    /// Localizable client template with named interpolation arguments.
    Templated {
        code: AlertCode,
        #[serde(default)]
        args: Vec<(String, String)>,
    },
}

impl AlertText {
    /// Construct a raw non-translated alert payload.
    #[must_use]
    pub fn raw(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Raw {
            title: title.into(),
            detail: detail.into(),
        }
    }

    /// Construct a client-localizable templated alert payload.
    #[must_use]
    pub fn templated(code: AlertCode, args: Vec<(String, String)>) -> Self {
        Self::Templated { code, args }
    }

    /// Fallback English summary when no UI locale catalog is loaded (e.g. TUI or logs).
    #[must_use]
    pub fn fallback_english(&self) -> (String, String) {
        match self {
            Self::Raw { title, detail } => (title.clone(), detail.clone()),
            Self::Templated { code, args } => {
                let lookup = |k: &str| {
                    args.iter()
                        .find(|(key, _)| key == k)
                        .map_or("", |(_, value)| value.as_str())
                };
                match code {
                    AlertCode::HeartbeatLost => (
                        "Heartbeat lost".to_owned(),
                        format!("{} heartbeat lost: {}", lookup("dut"), lookup("detail")),
                    ),
                    AlertCode::ControlFailed => (
                        "Control failed".to_owned(),
                        format!(
                            "{} {} failed: {}",
                            lookup("dut"),
                            lookup("action"),
                            lookup("error")
                        ),
                    ),
                    AlertCode::RelayBoardOffline => (
                        "Relay board offline".to_owned(),
                        format!("{} offline: {}", lookup("board"), lookup("detail")),
                    ),
                    AlertCode::MediaDisconnected => (
                        "Capture device disconnected".to_owned(),
                        format!(
                            "{} {} disconnected ({})",
                            lookup("dut"),
                            lookup("source"),
                            lookup("device")
                        ),
                    ),
                    AlertCode::UsbDebugDisconnected => (
                        "USB debug disconnected".to_owned(),
                        format!(
                            "{} {} disconnected ({})",
                            lookup("dut"),
                            lookup("tool"),
                            lookup("serial")
                        ),
                    ),
                    AlertCode::SerialOpenFailed => (
                        "Serial open failed".to_owned(),
                        format!("{} failed to open {}", lookup("dut"), lookup("port")),
                    ),
                    AlertCode::SerialGarbled => (
                        "Garbled serial output".to_owned(),
                        format!(
                            "{} detected garbled RX bytes ({})",
                            lookup("dut"),
                            lookup("detail")
                        ),
                    ),
                    AlertCode::AgentNotice => {
                        let title = lookup("title");
                        let title = if title.is_empty() {
                            "Agent notice"
                        } else {
                            title
                        };
                        (title.to_owned(), lookup("message").to_owned())
                    }
                    AlertCode::DutDirectoryOrphaned => (
                        format!("{} folder ownership needs a decision", lookup("dut")),
                        format!(
                            "Folder '{}' belongs to a removed DUT ({}). Take it over to let {} inherit its logs and files; until then, Agent file and feedback calls for this folder are rejected.",
                            lookup("directory"),
                            lookup("owner"),
                            lookup("dut")
                        ),
                    ),
                    AlertCode::NeedsInspection => (
                        format!("{} requires manual safety inspection", lookup("dut")),
                        format!(
                            "Previous protected operation ({}) ended with an unknown outcome. Serial output/prompt may remain visible (read-only), but all serial, ADB, and hardware writes are intercepted until you inspect the hardware and click 'Mark safe & recover'.",
                            lookup("op")
                        ),
                    ),
                }
            }
        }
    }
}

/// Read-only summary of the newest presentable alert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertSummary {
    pub source: AlertSource,
    pub level: AlertLevel,
    pub text: AlertText,
}

/// Reason [`AlertCenter::report_checked_for`] declined an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportRejection {
    Disabled,
    Suppressed,
    Duplicate,
    Capacity,
}

/// One queued alert entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertItem {
    pub id: u64,
    pub text: AlertText,
    pub source: AlertSource,
    pub level: AlertLevel,
    pub at: u64,
    pub dut_id: String,
    /// Number of repeated reports folded into this item while hidden.
    #[serde(default)]
    pub repeat: u32,
}

/// Canonical headless alert queue, deduplication window, and suppression mirror.
#[derive(Debug, Default)]
pub struct AlertCenter {
    next_id: u64,
    items: Vec<AlertItem>,
    last_accepted: HashMap<(String, AlertSource), u64>,
    by_dut: BTreeMap<String, AlertSettings>,
    suppressed: HashSet<AlertSource>,
    generation: u64,
    merge_duplicates: bool,
}

/// Current Unix timestamp in milliseconds.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl AlertCenter {
    pub fn set_dut_settings(&mut self, settings: &BTreeMap<String, AlertSettings>) {
        self.by_dut.clone_from(settings);
    }

    #[must_use]
    pub fn enabled_for(&self, dut_id: &str) -> bool {
        self.by_dut
            .get(dut_id)
            .is_none_or(|settings| settings.enabled)
    }

    #[must_use]
    pub fn is_suppressed_for(&self, dut_id: &str, source: AlertSource) -> bool {
        match self.by_dut.get(dut_id) {
            Some(settings) => settings
                .suppressed_sources
                .iter()
                .any(|key| key == source.key()),
            None => self.suppressed.contains(&source),
        }
    }

    fn allows(&self, dut_id: &str, source: AlertSource) -> bool {
        self.enabled_for(dut_id) && !self.is_suppressed_for(dut_id, source)
    }

    /// Report a structured [`AlertText`] with default [`AlertLevel::Warning`].
    pub fn report_text_for(
        &mut self,
        dut_id: &str,
        source: AlertSource,
        level: AlertLevel,
        text: AlertText,
    ) -> Result<AlertItem, ReportRejection> {
        self.report_text_at_for(now_ms(), dut_id, source, level, text)
    }

    /// Report a raw `(title, detail)` alert with default [`AlertLevel::Warning`].
    pub fn report_for(
        &mut self,
        dut_id: &str,
        source: AlertSource,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> bool {
        self.report_text_at_for(
            now_ms(),
            dut_id,
            source,
            AlertLevel::Warning,
            AlertText::raw(title, detail),
        )
        .is_ok()
    }

    /// Checked report with raw `(title, detail)`.
    pub fn report_checked_for(
        &mut self,
        dut_id: &str,
        source: AlertSource,
        level: AlertLevel,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Result<AlertItem, ReportRejection> {
        self.report_text_at_for(
            now_ms(),
            dut_id,
            source,
            level,
            AlertText::raw(title, detail),
        )
    }

    /// Clear deduplication state for `(dut_id, source)` after device recovery.
    pub fn clear_dedup_for(&mut self, dut_id: &str, source: AlertSource) {
        self.last_accepted.remove(&(dut_id.to_owned(), source));
    }

    /// Drop pending queued alerts matching `(dut_id, source)`.
    pub fn drop_source_for(&mut self, dut_id: &str, source: AlertSource) -> usize {
        let before = self.items.len();
        self.items
            .retain(|item| !(item.dut_id == dut_id && item.source == source));
        before - self.items.len()
    }

    /// Non-mutating pre-flight in fixed order (`enabled -> suppressed -> dedup -> capacity`).
    pub fn check_report(
        &self,
        dut_id: &str,
        source: AlertSource,
        now_ms_val: u64,
    ) -> Result<(), ReportRejection> {
        self.rejection(now_ms_val, dut_id, source)
    }

    fn rejection(
        &self,
        now_ms_val: u64,
        dut_id: &str,
        source: AlertSource,
    ) -> Result<(), ReportRejection> {
        if !self.enabled_for(dut_id) {
            return Err(ReportRejection::Disabled);
        }
        if self.is_suppressed_for(dut_id, source) {
            return Err(ReportRejection::Suppressed);
        }
        if let Some(last) = self.last_accepted.get(&(dut_id.to_owned(), source))
            && now_ms_val.saturating_sub(*last)
                < u64::try_from(DEDUP_WINDOW.as_millis()).unwrap_or(u64::MAX)
        {
            return Err(ReportRejection::Duplicate);
        }
        if self.merge_duplicates
            && self
                .items
                .iter()
                .any(|item| item.dut_id == dut_id && item.source == source)
        {
            return Ok(());
        }
        let source_count = self
            .items
            .iter()
            .filter(|item| item.source == source)
            .count();
        if source_count >= MAX_PENDING_PER_SOURCE {
            return Err(ReportRejection::Capacity);
        }
        if self.items.len() >= MAX_PENDING && source_count == 0 {
            return Err(ReportRejection::Capacity);
        }
        Ok(())
    }

    /// Checked report with an injectable clock. Returns the accepted or merged [`AlertItem`].
    pub fn report_text_at_for(
        &mut self,
        now_ms_val: u64,
        dut_id: &str,
        source: AlertSource,
        level: AlertLevel,
        text: AlertText,
    ) -> Result<AlertItem, ReportRejection> {
        self.rejection(now_ms_val, dut_id, source)?;
        let key = (dut_id.to_owned(), source);
        self.last_accepted.insert(key, now_ms_val);
        self.generation = self.generation.wrapping_add(1);
        if self.merge_duplicates
            && let Some(item) = self
                .items
                .iter_mut()
                .find(|item| item.dut_id == dut_id && item.source == source)
        {
            item.text = text;
            item.level = level;
            item.at = now_ms_val;
            item.repeat = item.repeat.saturating_add(1);
            return Ok(item.clone());
        }
        while self.items.len() >= MAX_PENDING {
            let Some(position) = self.items.iter().position(|item| item.source == source) else {
                return Err(ReportRejection::Capacity);
            };
            self.items.remove(position);
        }
        self.next_id += 1;
        let item = AlertItem {
            id: self.next_id,
            text,
            source,
            level,
            at: now_ms_val,
            dut_id: dut_id.to_owned(),
            repeat: 0,
        };
        self.items.push(item.clone());
        Ok(item)
    }

    pub fn set_merge_duplicates(&mut self, merge: bool) {
        self.merge_duplicates = merge;
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn latest(&self) -> Option<AlertSummary> {
        self.items
            .iter()
            .rev()
            .find(|item| self.allows(&item.dut_id, item.source))
            .map(|item| AlertSummary {
                source: item.source,
                level: item.level,
                text: item.text.clone(),
            })
    }

    /// Snapshot all currently presentable pending items (used on IPC hello/resync).
    #[must_use]
    pub fn pending_items(&self) -> Vec<AlertItem> {
        self.items
            .iter()
            .filter(|item| self.allows(&item.dut_id, item.source))
            .cloned()
            .collect()
    }

    pub fn set_suppressed_sources(&mut self, keys: &[String]) {
        self.suppressed = keys
            .iter()
            .filter_map(|key| AlertSource::from_key(key))
            .collect();
    }

    pub fn suppress(&mut self, source: AlertSource) -> bool {
        self.suppressed.insert(source)
    }

    pub fn resume(&mut self, source: AlertSource) -> bool {
        self.suppressed.remove(&source)
    }

    #[must_use]
    pub fn suppressed_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.suppressed.iter().map(|s| s.key().to_owned()).collect();
        keys.sort();
        keys
    }

    #[must_use]
    pub fn is_suppressed(&self, source: AlertSource) -> bool {
        self.suppressed.contains(&source)
    }

    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.items.len()
    }

    /// Acknowledge all currently queued alerts.
    pub fn acknowledge_pending(&mut self) {
        self.items.clear();
    }

    /// Acknowledge a single alert by its monotonic ID; returns `true` if removed.
    pub fn acknowledge_id(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|item| item.id != id);
        self.items.len() != before
    }

    /// Drop all pending items for a source across all DUTs.
    pub fn drop_source(&mut self, source: AlertSource) -> usize {
        let before = self.items.len();
        self.items.retain(|item| item.source != source);
        before - self.items.len()
    }

    /// Dequeue the next presentable alert, skipping suppressed or disabled entries.
    pub fn pop_next(&mut self) -> Option<AlertItem> {
        while !self.items.is_empty() {
            let item = self.items.remove(0);
            if self.allows(&item.dut_id, item.source) {
                return Some(item);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_window_and_clear_recovery() {
        let mut center = AlertCenter::default();
        let t0 = 1_000_000;
        assert!(
            center
                .report_text_at_for(
                    t0,
                    "dut-a",
                    AlertSource::Heartbeat,
                    AlertLevel::Warning,
                    AlertText::templated(
                        AlertCode::HeartbeatLost,
                        vec![
                            ("dut".into(), "Board A".into()),
                            ("detail".into(), "timeout".into())
                        ],
                    ),
                )
                .is_ok()
        );
        assert_eq!(
            center.report_text_at_for(
                t0 + 5_000,
                "dut-a",
                AlertSource::Heartbeat,
                AlertLevel::Warning,
                AlertText::raw("dup", "dup"),
            ),
            Err(ReportRejection::Duplicate)
        );
        center.clear_dedup_for("dut-a", AlertSource::Heartbeat);
        assert!(
            center
                .report_text_at_for(
                    t0 + 6_000,
                    "dut-a",
                    AlertSource::Heartbeat,
                    AlertLevel::Error,
                    AlertText::raw("recovered-then-lost", "detail"),
                )
                .is_ok()
        );
        assert_eq!(center.pending_len(), 2);
    }

    #[test]
    fn alert_item_json_roundtrip_preserves_template() {
        let item = AlertItem {
            id: 7,
            text: AlertText::templated(
                AlertCode::ControlFailed,
                vec![
                    ("dut".into(), "RK3576".into()),
                    ("action".into(), "reset".into()),
                    ("error".into(), "relay busy".into()),
                ],
            ),
            source: AlertSource::Control,
            level: AlertLevel::Error,
            at: 1_760_000_000_000,
            dut_id: "dut-1".into(),
            repeat: 2,
        };
        let encoded = serde_json::to_string(&item).unwrap();
        let decoded: AlertItem = serde_json::from_str(&encoded).unwrap();
        assert_eq!(item, decoded);
        let (title, detail) = decoded.text.fallback_english();
        assert!(title.contains("Control"));
        assert!(detail.contains("RK3576"));
    }

    #[test]
    fn per_source_quota_protects_other_sources() {
        let mut center = AlertCenter::default();
        for idx in 0..MAX_PENDING_PER_SOURCE {
            let t = 1_000_000 + u64::try_from(idx).unwrap() * 60_000;
            assert!(
                center
                    .report_text_at_for(
                        t,
                        "dut-1",
                        AlertSource::AgentNotice,
                        AlertLevel::Info,
                        AlertText::raw("n", "d"),
                    )
                    .is_ok()
            );
        }
        assert_eq!(
            center.report_text_at_for(
                5_000_000,
                "dut-1",
                AlertSource::AgentNotice,
                AlertLevel::Info,
                AlertText::raw("n", "d"),
            ),
            Err(ReportRejection::Capacity)
        );
        // Different source still admitted.
        assert!(
            center
                .report_text_at_for(
                    5_000_000,
                    "dut-1",
                    AlertSource::Heartbeat,
                    AlertLevel::Error,
                    AlertText::raw("hb", "lost"),
                )
                .is_ok()
        );
    }

    #[test]
    fn dut_directory_alert_source_round_trips_and_renders_fallback_text() {
        assert_eq!(AlertSource::DutDirectory.key(), "dutDirectory");
        assert_eq!(
            AlertSource::from_key("dutDirectory"),
            Some(AlertSource::DutDirectory)
        );
        assert!(AlertSource::all().contains(&AlertSource::DutDirectory));

        let text = AlertText::templated(
            AlertCode::DutDirectoryOrphaned,
            vec![
                ("dut".into(), "RK3576".into()),
                ("directory".into(), "RK3576".into()),
                ("owner".into(), "dut-dead".into()),
            ],
        );
        let (title, detail) = text.fallback_english();
        assert_eq!(title, "RK3576 folder ownership needs a decision");
        assert!(detail.contains("'RK3576' belongs to a removed DUT (dut-dead)"));
        assert!(detail.contains("Take it over"));
    }

    #[test]
    fn needs_inspection_alert_roundtrips_and_explains_read_only_serial() {
        let item = AlertItem {
            id: 9,
            text: AlertText::templated(
                AlertCode::NeedsInspection,
                vec![
                    ("dut".into(), "DUT-0001".into()),
                    ("op".into(), "flash_update image/update.img".into()),
                ],
            ),
            source: AlertSource::Flash,
            level: AlertLevel::Error,
            at: 100,
            dut_id: "dut-1".into(),
            repeat: 0,
        };
        let encoded = serde_json::to_string(&item).unwrap();
        let decoded: AlertItem = serde_json::from_str(&encoded).unwrap();
        assert_eq!(item, decoded);
        let (title, detail) = decoded.text.fallback_english();
        assert!(title.contains("DUT-0001"), "{title}");
        assert!(detail.contains("flash_update image/update.img"), "{detail}");
        assert!(detail.contains("read-only"), "{detail}");
        assert!(detail.contains("Mark safe & recover"), "{detail}");
    }
}
