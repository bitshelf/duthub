//! Desktop message catalogs keyed by stable IDs (`zh-CN.json` and `en-US.json`).
//!
//! Device output and user-provided values are treated as opaque payloads.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Locale {
    code: &'static str,
    name: &'static str,
    kit: &'static str,
    source: &'static str,
    catalog: OnceLock<HashMap<String, String>>,
}

impl Locale {
    const fn new(
        code: &'static str,
        name: &'static str,
        kit: &'static str,
        source: &'static str,
    ) -> Self {
        Self {
            code,
            name,
            kit,
            source,
            catalog: OnceLock::new(),
        }
    }

    fn messages(&self) -> &HashMap<String, String> {
        self.catalog
            .get_or_init(|| serde_json::from_str(self.source).expect("valid locale resource"))
    }
}

static CHINESE: Locale = Locale::new(
    "zh-CN",
    "简体中文",
    "zh-CN",
    include_str!("../locales/zh-CN.json"),
);
static ENGLISH: Locale = Locale::new(
    "en-US",
    "English",
    "en",
    include_str!("../locales/en-US.json"),
);
static LOCALES: &[&Locale] = &[&CHINESE, &ENGLISH];
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Active UI language selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lang(usize);

impl Lang {
    /// Simplified Chinese locale.
    pub const ZH_CN: Self = Self(0);
    /// English (United States) locale.
    pub const EN_US: Self = Self(1);

    /// Resolve a persisted language setting (`"system"`, `"zh-CN"`, `"en-US"`).
    #[must_use]
    pub fn from_setting(value: &str) -> Self {
        let value = value.trim();
        let system = (value.is_empty() || value == "system")
            .then(sys_locale::get_locale)
            .flatten();
        let value = system.as_deref().unwrap_or(value);
        let requested = value.split(['-', '_']).next().unwrap_or_default();
        Self(
            LOCALES
                .iter()
                .position(|locale| locale.code.eq_ignore_ascii_case(value))
                .or_else(|| {
                    LOCALES.iter().position(|locale| {
                        locale
                            .code
                            .split('-')
                            .next()
                            .is_some_and(|language| language.eq_ignore_ascii_case(requested))
                    })
                })
                .unwrap_or(1),
        )
    }

    /// Return the currently active language.
    #[must_use]
    pub fn current() -> Self {
        Self(ACTIVE.load(Ordering::Relaxed))
    }

    /// Return the BCP-47 locale tag (`"zh-CN"` or `"en-US"`).
    #[must_use]
    pub fn code(self) -> &'static str {
        LOCALES[self.0].code
    }

    /// Activate this locale for both `duthub-desktop` and `gpui-kit`.
    pub fn activate(self) {
        ACTIVE.store(self.0, Ordering::Relaxed);
        gpui_kit::component::set_locale(LOCALES[self.0].kit);
    }

    /// Toggle between Simplified Chinese and English.
    #[must_use]
    pub const fn toggled(self) -> Self {
        if self.0 == 0 {
            Self::EN_US
        } else {
            Self::ZH_CN
        }
    }
}

/// Available language options for settings dropdowns.
#[must_use]
pub fn language_options(lang: Lang) -> Vec<(&'static str, &'static str)> {
    std::iter::once(("system", t(lang, "systemLanguage")))
        .chain(LOCALES.iter().map(|locale| (locale.code, locale.name)))
        .collect()
}

/// Look up a stable translation key in `lang`, falling back to `en-US` then `zh-CN`.
#[must_use]
pub fn t(lang: Lang, key: &str) -> &'static str {
    LOCALES[lang.0]
        .messages()
        .get(key)
        .filter(|text| !text.is_empty())
        .or_else(|| LOCALES[1].messages().get(key))
        .or_else(|| LOCALES[0].messages().get(key))
        .map_or("(i18n missing)", String::as_str)
}

/// Look up a stable translation key in the currently active language.
#[must_use]
pub fn label(key: &str) -> &'static str {
    t(Lang::current(), key)
}

/// Format a localized template substituting `{key}` placeholders.
#[must_use]
pub fn message(key: &str, arguments: &[(&str, &str)]) -> String {
    format_template(label(key), arguments)
}

/// Substitute `{name}` placeholders in `template`.
#[must_use]
pub fn format_template(template: &str, arguments: &[(&str, &str)]) -> String {
    let mut out = template.to_owned();
    for (name, value) in arguments {
        let needle = format!("{{{name}}}");
        if out.contains(&needle) {
            out = out.replace(&needle, value);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_size_and_lookup() {
        assert!(LOCALES[0].messages().len() >= 90);
        assert_eq!(t(Lang::ZH_CN, "connectionTitle"), "连接管理");
        assert!(
            t(Lang::EN_US, "connectionTitle")
                .to_lowercase()
                .contains("connection")
        );
        assert_eq!(t(Lang::ZH_CN, "missing-key"), "(i18n missing)");
    }

    #[test]
    fn monitor_action_keys_exist_in_both_catalogs() {
        let keys = [
            "captureScreenshot",
            "recordVideo",
            "stopRecording",
            "captureScreenshotSaved",
            "captureScreenshotCopied",
            "captureScreenshotCopyFailed",
            "captureNoSignal",
            "captureRecordingStarted",
            "captureRecordingSaved",
            "captureRecordingStopped",
            "captureExternalPreview",
            "captureExternalOpened",
            "monitorFloat",
            "monitorFullscreen",
            "monitorFloating",
            "waitingForVideo",
            "monitorNotConnected",
            "monitorPreviewError",
            "monitorNoSignal",
            "monitorStalled",
            "retry",
        ];
        for locale in LOCALES {
            for key in keys {
                assert!(
                    locale
                        .messages()
                        .get(key)
                        .is_some_and(|value| !value.is_empty()),
                    "{}: {key}",
                    locale.code
                );
            }
        }
    }

    #[test]
    fn shipped_catalogs_cover_the_same_keys() {
        let expected = LOCALES[1].messages();
        for locale in LOCALES {
            assert_eq!(locale.messages().len(), expected.len(), "{}", locale.code);
            for key in expected.keys() {
                assert!(
                    locale
                        .messages()
                        .get(key)
                        .is_some_and(|value| !value.is_empty()),
                    "{}: {key}",
                    locale.code
                );
            }
        }
        assert_eq!(Lang::from_setting("en_GB"), Lang::EN_US);
        assert_eq!(Lang::from_setting("zh-Hans"), Lang::ZH_CN);
    }
}
