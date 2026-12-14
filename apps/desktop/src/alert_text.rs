//! Pure localization of structured [`duthub_core::alerts::AlertItem`] payloads.

use duthub_core::alerts::{AlertCode, AlertItem, AlertText};

use crate::i18n::{Lang, format_template, t};

/// Render an [`AlertItem`] into localized `(title, detail)` text for UI banners and tray toasts.
#[must_use]
pub fn localize_alert(item: &AlertItem, lang: Lang) -> (String, String) {
    match &item.text {
        AlertText::Raw { title, detail } => (title.clone(), detail.clone()),
        AlertText::Templated { code, args } => {
            let arg_pairs: Vec<(&str, &str)> =
                args.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            if let Some((title_key, detail_key)) = code_keys(*code) {
                let raw_title = t(lang, title_key);
                let raw_detail = t(lang, detail_key);
                if raw_title != "(i18n missing)" && raw_detail != "(i18n missing)" {
                    return (
                        format_template(raw_title, &arg_pairs),
                        format_template(raw_detail, &arg_pairs),
                    );
                }
            }
            item.text.fallback_english()
        }
    }
}

const fn code_keys(code: AlertCode) -> Option<(&'static str, &'static str)> {
    match code {
        AlertCode::HeartbeatLost => Some(("alertHeartbeatLostTitle", "alertHeartbeatLostDetail")),
        AlertCode::ControlFailed => Some(("alertControlFailedTitle", "alertControlFailedDetail")),
        AlertCode::RelayBoardOffline => Some((
            "alertRelayBoardOfflineTitle",
            "alertRelayBoardOfflineDetail",
        )),
        AlertCode::MediaDisconnected => Some((
            "alertMediaDisconnectedTitle",
            "alertMediaDisconnectedDetail",
        )),
        AlertCode::UsbDebugDisconnected => Some((
            "alertUsbDebugDisconnectedTitle",
            "alertUsbDebugDisconnectedDetail",
        )),
        AlertCode::SerialOpenFailed => {
            Some(("alertSerialOpenFailedTitle", "alertSerialOpenFailedDetail"))
        }
        AlertCode::SerialGarbled => Some(("alertSerialGarbledTitle", "alertSerialGarbledDetail")),
        AlertCode::AgentNotice => Some(("alertAgentNoticeTitle", "alertAgentNoticeDetail")),
        AlertCode::DutDirectoryOrphaned => {
            Some(("alertDutDirectoryTitle", "alertDutDirectoryDetail"))
        }
        AlertCode::NeedsInspection => {
            Some(("alertNeedsInspectionTitle", "alertNeedsInspectionDetail"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duthub_core::alerts::{AlertLevel, AlertSource};

    #[test]
    fn raw_alerts_pass_through_verbatim() {
        let item = AlertItem {
            id: 1,
            dut_id: "board-a".into(),
            source: AlertSource::Heartbeat,
            level: AlertLevel::Error,
            text: AlertText::Raw {
                title: "Board offline".into(),
                detail: "3 probes missed".into(),
            },
            at: 0,
            repeat: 1,
        };
        let (title, detail) = localize_alert(&item, Lang::EN_US);
        assert_eq!(title, "Board offline");
        assert_eq!(detail, "3 probes missed");
    }

    #[test]
    fn dut_directory_alert_renders_in_both_locales() {
        let item = AlertItem {
            id: 2,
            dut_id: "dut-live".into(),
            source: AlertSource::DutDirectory,
            level: AlertLevel::Warning,
            text: AlertText::templated(
                AlertCode::DutDirectoryOrphaned,
                vec![
                    ("dut".into(), "RK3576".into()),
                    ("directory".into(), "RK3576".into()),
                    ("owner".into(), "dut-dead".into()),
                ],
            ),
            at: 0,
            repeat: 0,
        };
        for (name, lang) in [("zh-CN", Lang::ZH_CN), ("en-US", Lang::EN_US)] {
            let (title, detail) = localize_alert(&item, lang);
            assert!(title.contains("RK3576"), "{name} title: {title}");
            assert!(detail.contains("dut-dead"), "{name} detail: {detail}");
            assert!(
                !title.contains("i18n missing") && !detail.contains("i18n missing"),
                "{name}: {title} / {detail}"
            );
        }
    }

    #[test]
    fn needs_inspection_alert_renders_in_both_locales() {
        let item = AlertItem {
            id: 3,
            dut_id: "dut-insp".into(),
            source: AlertSource::Flash,
            level: AlertLevel::Error,
            text: AlertText::templated(
                AlertCode::NeedsInspection,
                vec![
                    ("dut".into(), "DUT-0001".into()),
                    ("op".into(), "flash_update image/update.img".into()),
                ],
            ),
            at: 0,
            repeat: 0,
        };
        for (name, lang) in [("zh-CN", Lang::ZH_CN), ("en-US", Lang::EN_US)] {
            let (title, detail) = localize_alert(&item, lang);
            assert!(title.contains("DUT-0001"), "{name} title: {title}");
            assert!(
                detail.contains("flash_update image/update.img"),
                "{name} detail: {detail}"
            );
            assert!(
                !title.contains("i18n missing") && !detail.contains("i18n missing"),
                "{name}: {title} / {detail}"
            );
        }
    }
}
