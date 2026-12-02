//! Create / Edit DUT connection modal draft state.

use duthub_core::model::DutConfig;

/// Common serial baud rates offered as quick chips in the connection modal.
pub const STANDARD_BAUDS: &[u32] = &[9_600, 57_600, 115_200, 460_800, 921_600, 1_500_000];

/// Active text field inside the Create / Edit DUT modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionField {
    Name,
    Port,
    Baud,
}

/// Editable draft for creating or updating one [`DutConfig`] via `config.upsert_dut`.
#[derive(Debug, Clone)]
pub struct ConnectionDraft {
    pub editing_id: Option<String>,
    pub existing: Option<DutConfig>,
    pub name: String,
    pub port: String,
    pub baud_text: String,
    pub adb_enabled: bool,
    pub active_field: ConnectionField,
    pub error: Option<String>,
}

impl ConnectionDraft {
    /// Start a blank draft for creating a new DUT connection.
    #[must_use]
    pub fn new_blank(default_port: Option<&str>) -> Self {
        Self {
            editing_id: None,
            existing: None,
            name: String::new(),
            port: default_port.unwrap_or("DEMO").to_owned(),
            baud_text: "115200".to_owned(),
            adb_enabled: false,
            active_field: ConnectionField::Name,
            error: None,
        }
    }

    /// Populate a draft from an existing persisted [`DutConfig`].
    #[must_use]
    pub fn from_dut(dut: &DutConfig) -> Self {
        Self {
            editing_id: Some(dut.id.clone()),
            existing: Some(dut.clone()),
            name: dut.name.clone(),
            port: dut.serial.port.clone(),
            baud_text: dut.serial.baud.to_string(),
            adb_enabled: dut.adb.mode != "disabled" && !dut.adb.mode.is_empty(),
            active_field: ConnectionField::Name,
            error: None,
        }
    }

    /// Apply keyboard input to the currently active field.
    pub fn apply_key(&mut self, key: &str, key_char: Option<&str>) {
        if key == "tab" {
            self.active_field = match self.active_field {
                ConnectionField::Name => ConnectionField::Port,
                ConnectionField::Port => ConnectionField::Baud,
                ConnectionField::Baud => ConnectionField::Name,
            };
            return;
        }
        let target = match self.active_field {
            ConnectionField::Name => &mut self.name,
            ConnectionField::Port => &mut self.port,
            ConnectionField::Baud => &mut self.baud_text,
        };
        if key == "backspace" {
            target.pop();
        } else if let Some(ch) = key_char
            && !ch.is_empty()
            && !ch.chars().any(char::is_control)
        {
            if self.active_field == ConnectionField::Baud && !ch.chars().all(|c| c.is_ascii_digit())
            {
                return;
            }
            target.push_str(ch);
        }
    }

    /// Validate and construct the final [`DutConfig`] while preserving untouched fields.
    pub fn build(&self) -> Result<DutConfig, String> {
        let port = self.port.trim();
        if port.is_empty() {
            return Err("serial port is required (e.g. COM8, /dev/ttyUSB0, or DEMO)".to_owned());
        }
        let baud = self
            .baud_text
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&b| b > 0)
            .ok_or_else(|| "baud rate must be a positive integer".to_owned())?;
        let name = if self.name.trim().is_empty() {
            port.to_owned()
        } else {
            self.name.trim().to_owned()
        };

        let mut dut = if let Some(existing) = &self.existing {
            existing.clone()
        } else {
            let id = format!("dut-{}", uuid::Uuid::new_v4());
            serde_json::from_value::<DutConfig>(serde_json::json!({
                "id": id,
                "name": name,
                "serial": { "host": "local", "port": port, "baud": baud }
            }))
            .map_err(|err| format!("failed to construct DUT config: {err}"))?
        };

        dut.name = name;
        port.clone_into(&mut dut.serial.port);
        dut.serial.baud = baud;
        dut.adb.mode = if self.adb_enabled {
            "usb".to_owned()
        } else {
            "disabled".to_owned()
        };
        Ok(dut)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_draft_validates_and_preserves_existing_fields() {
        let mut draft = ConnectionDraft::new_blank(Some("COM8"));
        draft.name = "RK3576".into();
        draft.baud_text = "1500000".into();
        draft.adb_enabled = true;
        let dut = draft.build().expect("valid draft");
        assert_eq!(dut.name, "RK3576");
        assert_eq!(dut.serial.port, "COM8");
        assert_eq!(dut.serial.baud, 1_500_000);
        assert_eq!(dut.adb.mode, "usb");

        let mut edit = ConnectionDraft::from_dut(&dut);
        edit.port = "/dev/ttyUSB0".into();
        let updated = edit.build().expect("valid update");
        assert_eq!(updated.id, dut.id);
        assert_eq!(updated.serial.port, "/dev/ttyUSB0");
    }
}
