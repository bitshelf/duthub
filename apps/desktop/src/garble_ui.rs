//! Pure helpers for serial garbled-byte status transitions and display formatting.

use duthub_core::ipc::GarbleLevel;

/// Raise a UI alert only when entering `Garbled` from another state.
#[must_use]
pub fn alert_on_transition(previous: GarbleLevel, next: GarbleLevel) -> bool {
    next == GarbleLevel::Garbled && previous != GarbleLevel::Garbled
}

/// Format permille as a one-decimal percentage string (`605` -> `"60.5"`).
#[must_use]
pub fn control_percent_text(permille: u16) -> String {
    format!("{}.{}", permille / 10, permille % 10)
}

#[cfg(test)]
mod tests {
    use super::{alert_on_transition, control_percent_text};
    use duthub_core::ipc::GarbleLevel;

    #[test]
    fn alert_fires_only_on_entry_to_garbled() {
        assert!(alert_on_transition(
            GarbleLevel::Clean,
            GarbleLevel::Garbled
        ));
        assert!(alert_on_transition(
            GarbleLevel::Watch,
            GarbleLevel::Garbled
        ));
        assert!(!alert_on_transition(
            GarbleLevel::Garbled,
            GarbleLevel::Garbled
        ));
        assert!(!alert_on_transition(
            GarbleLevel::Garbled,
            GarbleLevel::Watch
        ));
        assert!(!alert_on_transition(GarbleLevel::Clean, GarbleLevel::Watch));
        assert!(!alert_on_transition(GarbleLevel::Watch, GarbleLevel::Clean));
    }

    #[test]
    fn percent_text_uses_one_decimal_without_floats() {
        assert_eq!(control_percent_text(0), "0.0");
        assert_eq!(control_percent_text(7), "0.7");
        assert_eq!(control_percent_text(30), "3.0");
        assert_eq!(control_percent_text(605), "60.5");
        assert_eq!(control_percent_text(1000), "100.0");
        assert_eq!(control_percent_text(1234), "123.4");
    }
}
