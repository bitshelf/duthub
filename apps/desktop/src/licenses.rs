//! License notices for third-party assets compiled into the desktop binaries.
//!
//! Both the OFL and the ISC/MIT notices must accompany every distributed copy
//! of the bundled font and icon set, so their full texts are embedded in the
//! executable and rendered in Settings > About.

/// One bundled third-party asset together with its complete license text.
#[derive(Debug)]
pub struct BundledLicense {
    /// Asset or upstream project name shown in the About page.
    pub component: &'static str,
    /// Human-readable license name.
    pub license: &'static str,
    /// Complete license text shipped with the executable.
    pub text: &'static str,
}

/// Third-party assets embedded in the executable, with their notices.
pub const BUNDLED_LICENSES: &[BundledLicense] = &[
    BundledLicense {
        component: "Cascadia Mono",
        license: "SIL OFL 1.1",
        text: include_str!("../../../assets/fonts/cascadia-mono/OFL.txt"),
    },
    BundledLicense {
        component: "Symbols Nerd Font",
        license: "MIT / SIL OFL 1.1 / Apache-2.0 / CC BY 4.0",
        text: include_str!("../../../assets/fonts/nerd-fonts/LICENSE.txt"),
    },
    BundledLicense {
        component: "Lucide icons",
        license: "ISC / MIT",
        text: include_str!("../../../assets/licenses/lucide.txt"),
    },
    BundledLicense {
        component: "libghostty-vt",
        license: "MIT",
        text: include_str!("../../../assets/licenses/libghostty-vt.txt"),
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_license_texts_are_complete() {
        for entry in BUNDLED_LICENSES {
            assert!(
                entry.text.len() > 512,
                "{} notice is unexpectedly short",
                entry.component
            );
            assert!(
                entry.text.contains("Permission") || entry.text.contains("SIL OPEN FONT LICENSE"),
                "{} notice does not contain a grant clause",
                entry.component
            );
        }
        let ofl = BUNDLED_LICENSES
            .iter()
            .find(|entry| entry.component == "Cascadia Mono")
            .map(|entry| entry.text);
        assert!(ofl.is_some_and(|text| text.contains("Reserved Font Name")));
        let nerd = BUNDLED_LICENSES
            .iter()
            .find(|entry| entry.component == "Symbols Nerd Font")
            .map(|entry| entry.text);
        assert!(
            nerd.is_some_and(|text| {
                text.contains("Ryan L McIntyre") && text.contains("Codicons")
            })
        );
    }
}
