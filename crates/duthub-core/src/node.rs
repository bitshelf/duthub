//! First-class `DutNode` aggregation view, hardware resource conflict validator,
//! and declarative compound-recipe planner.
//!
//! `DutConfig` remains the wire/file serialization schema inside `duts.json`
//! (v1 backward compatible). [`DutNode`] projects a saved [`DutConfig`] together
//! with its owning [`DutsFile`] into a unified topology of attached hardware
//! channels (UART, relay channels, SNMP PDU, ADB/HDC, video capture, `OpenOCD`
//! probe, and HID injector) so agents address boards strictly by stable `dut_id`
//! and high-level recipes rather than raw COM ports or relay channel numbers.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::agent_access::DutAction;
use crate::model::{DutConfig, DutsFile, RelayConfig};

/// Logical role of a relay channel wired to a DUT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayRole {
    Power,
    Reset,
    Recovery,
    Maskrom,
    PowerKey,
}

/// One resolved hardware resource bound to a [`DutNode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NodeResource {
    Uart {
        host: String,
        port: String,
        baud: u32,
        format: String,
    },
    Relay {
        role: RelayRole,
        board_id: Option<String>,
        node: String,
        driver: String,
        channel: u8,
    },
    SnmpPower {
        address: String,
        outlet: u16,
    },
    Adb {
        tool: String,
        serial: String,
    },
    Capture {
        source: String,
        input: String,
    },
    OpenOcd {
        adapter: String,
        transport: String,
        target: String,
        probe_serial: String,
    },
    Hid {
        vendor_id: Option<u16>,
        product_id: Option<u16>,
        serial: String,
        usage_page: Option<u16>,
        usage: Option<u16>,
    },
}

/// High-level capabilities derived from a [`DutNode`]'s bound resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NodeCapability {
    UartConsole,
    Power,
    Reset,
    EnterLoader,
    EnterMaskrom,
    AdbShell,
    VideoCapture,
    Flash,
    ProbeDebug,
    HidInject,
}

/// Built-in compound board recipes executable via `dut_node(action="run")`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NodeRecipe {
    Reboot,
    RebootIntoLoader,
    RebootIntoMaskrom,
}

impl NodeRecipe {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reboot => "reboot",
            Self::RebootIntoLoader => "reboot_into_loader",
            Self::RebootIntoMaskrom => "reboot_into_maskrom",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "reboot" => Some(Self::Reboot),
            "reboot_into_loader" => Some(Self::RebootIntoLoader),
            "reboot_into_maskrom" => Some(Self::RebootIntoMaskrom),
            _ => None,
        }
    }
}

/// One ordered atomic step produced by [`plan_recipe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RecipeStep {
    PowerCycle,
    Reset,
    EnterLoader,
    EnterMaskrom,
}

impl RecipeStep {
    /// Minimum [`DutAction`] authorization required to execute this step.
    #[must_use]
    pub const fn required_action(self) -> DutAction {
        match self {
            Self::PowerCycle => DutAction::Power,
            Self::Reset => DutAction::Reset,
            Self::EnterLoader | Self::EnterMaskrom => DutAction::Relay,
        }
    }
}

/// Error returned when a [`DutNode`] lacks the hardware bindings required for a recipe.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RecipeError {
    #[error("recipe `{recipe}` is unavailable on DUT `{dut_id}`: missing {missing}")]
    Unavailable {
        dut_id: String,
        recipe: &'static str,
        missing: &'static str,
    },
}

/// Hardware ownership conflict detected across saved DUT entries in [`DutsFile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResourceConflict {
    DuplicateUart {
        port: String,
        dut_ids: Vec<String>,
    },
    DuplicateRelayChannel {
        board_key: String,
        channel: u8,
        dut_ids: Vec<String>,
    },
    DuplicateAdbSerial {
        tool: String,
        serial: String,
        dut_ids: Vec<String>,
    },
    DuplicateCaptureInput {
        input: String,
        dut_ids: Vec<String>,
    },
    DuplicateOpenOcdProbe {
        probe_serial: String,
        dut_ids: Vec<String>,
    },
    DuplicateHidDevice {
        device_key: String,
        dut_ids: Vec<String>,
    },
}

/// Serializable summary of a resolved [`DutNode`] for IPC and MCP `dut_node(describe)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DutNodeSummary {
    pub dut_id: String,
    pub name: String,
    pub resources: Vec<NodeResource>,
    pub capabilities: Vec<NodeCapability>,
    pub recipes: Vec<NodeRecipe>,
}

/// Aggregated topology view over a single DUT inside a [`DutsFile`].
#[derive(Debug, Clone, Copy)]
pub struct DutNode<'a> {
    file: &'a DutsFile,
    dut: &'a DutConfig,
}

impl<'a> DutNode<'a> {
    #[must_use]
    pub const fn new(file: &'a DutsFile, dut: &'a DutConfig) -> Self {
        Self { file, dut }
    }

    #[must_use]
    pub fn id(&self) -> &'a str {
        &self.dut.id
    }

    #[must_use]
    pub fn name(&self) -> &'a str {
        &self.dut.name
    }

    #[must_use]
    pub const fn config(&self) -> &'a DutConfig {
        self.dut
    }

    /// Resolve all hardware resources bound to this node.
    #[must_use]
    pub fn resources(&self) -> Vec<NodeResource> {
        let mut out = Vec::new();
        if !self.dut.serial.port.trim().is_empty() {
            out.push(NodeResource::Uart {
                host: self.dut.serial.host.clone(),
                port: self.dut.serial.port.clone(),
                baud: self.dut.serial.baud,
                format: self.dut.serial.format.clone(),
            });
        }

        let board_id = match &self.dut.relay {
            RelayConfig::UsbBoard { board_id, .. } => Some(board_id.clone()),
            _ => None,
        };
        match self.file.resolve_relay(&self.dut.relay) {
            RelayConfig::UsbSerial {
                node,
                driver,
                channels,
                ..
            } => {
                for (role, channel) in [
                    (RelayRole::Power, channels.power),
                    (RelayRole::Reset, channels.reset),
                    (RelayRole::Recovery, channels.recovery),
                    (RelayRole::Maskrom, channels.maskrom),
                    (RelayRole::PowerKey, channels.power_key),
                ] {
                    if let Some(ch) = channel {
                        out.push(NodeResource::Relay {
                            role,
                            board_id: board_id.clone(),
                            node: node.clone(),
                            driver: driver.clone(),
                            channel: ch,
                        });
                    }
                }
            }
            RelayConfig::SnmpPdu { snmp, outlets } => {
                if !snmp.address.trim().is_empty() {
                    out.push(NodeResource::SnmpPower {
                        address: snmp.address,
                        outlet: outlets.power,
                    });
                }
            }
            RelayConfig::Disabled | RelayConfig::UsbBoard { .. } => {}
        }

        if self.dut.adb.mode != "disabled" && !self.dut.adb.serial.trim().is_empty() {
            out.push(NodeResource::Adb {
                tool: self.dut.adb.tool.clone(),
                serial: self.dut.adb.serial.clone(),
            });
        }

        if self.dut.media.hdmi.has_video() {
            out.push(NodeResource::Capture {
                source: "hdmi".to_owned(),
                input: self.dut.media.hdmi.video.clone(),
            });
        }
        if self.dut.media.camera.has_video() {
            out.push(NodeResource::Capture {
                source: "camera".to_owned(),
                input: self.dut.media.camera.video.clone(),
            });
        }

        if self.dut.openocd.enabled {
            out.push(NodeResource::OpenOcd {
                adapter: self.dut.openocd.adapter.clone(),
                transport: self.dut.openocd.transport.clone(),
                target: self.dut.openocd.target.clone(),
                probe_serial: self.dut.openocd.probe_serial.clone(),
            });
        }

        if self.dut.hid.enabled {
            out.push(NodeResource::Hid {
                vendor_id: self.dut.hid.vendor_id,
                product_id: self.dut.hid.product_id,
                serial: self.dut.hid.serial.clone(),
                usage_page: self.dut.hid.usage_page,
                usage: self.dut.hid.usage,
            });
        }

        out
    }

    fn relay_flags(&self) -> (bool, bool, bool, bool) {
        match self.file.resolve_relay(&self.dut.relay) {
            RelayConfig::UsbSerial { channels, .. } => (
                channels.power.is_some(),
                channels.reset.is_some(),
                channels.recovery.is_some(),
                channels.maskrom.is_some(),
            ),
            RelayConfig::SnmpPdu { snmp, .. } => {
                (!snmp.address.trim().is_empty(), false, false, false)
            }
            RelayConfig::Disabled | RelayConfig::UsbBoard { .. } => (false, false, false, false),
        }
    }

    /// Capabilities inferred from the node's saved bindings.
    #[must_use]
    pub fn capabilities(&self) -> Vec<NodeCapability> {
        let mut caps = Vec::new();
        if !self.dut.serial.port.trim().is_empty() {
            caps.push(NodeCapability::UartConsole);
        }
        let (has_power, has_reset, has_recovery, has_maskrom) = self.relay_flags();
        if has_power {
            caps.push(NodeCapability::Power);
        }
        if has_reset {
            caps.push(NodeCapability::Reset);
        }
        if has_recovery && (has_reset || has_power) {
            caps.push(NodeCapability::EnterLoader);
        }
        if has_maskrom && (has_reset || has_power) {
            caps.push(NodeCapability::EnterMaskrom);
        }
        if self.dut.adb.mode != "disabled" {
            caps.push(NodeCapability::AdbShell);
        }
        if self.dut.media.hdmi.has_video() || self.dut.media.camera.has_video() {
            caps.push(NodeCapability::VideoCapture);
        }
        if !self.dut.flash.executable.trim().is_empty()
            || self
                .dut
                .flash
                .preset_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
        {
            caps.push(NodeCapability::Flash);
        }
        if self.dut.openocd.enabled {
            caps.push(NodeCapability::ProbeDebug);
        }
        if self.dut.hid.enabled {
            caps.push(NodeCapability::HidInject);
        }
        caps
    }

    /// Recipes that can currently be planned on this node.
    #[must_use]
    pub fn recipes(&self) -> Vec<NodeRecipe> {
        [
            NodeRecipe::Reboot,
            NodeRecipe::RebootIntoLoader,
            NodeRecipe::RebootIntoMaskrom,
        ]
        .into_iter()
        .filter(|recipe| plan_recipe(self, *recipe).is_ok())
        .collect()
    }

    /// Build a serializable summary snapshot for IPC or MCP `dut_node(describe)`.
    #[must_use]
    pub fn summary(&self) -> DutNodeSummary {
        DutNodeSummary {
            dut_id: self.dut.id.clone(),
            name: self.dut.name.clone(),
            resources: self.resources(),
            capabilities: self.capabilities(),
            recipes: self.recipes(),
        }
    }
}

/// Plan an ordered list of atomic [`RecipeStep`]s for `recipe` on `node`.
pub fn plan_recipe(node: &DutNode<'_>, recipe: NodeRecipe) -> Result<Vec<RecipeStep>, RecipeError> {
    let (has_power, has_reset, has_recovery, has_maskrom) = node.relay_flags();
    match recipe {
        NodeRecipe::Reboot => {
            if has_power {
                Ok(vec![RecipeStep::PowerCycle])
            } else if has_reset {
                Ok(vec![RecipeStep::Reset])
            } else {
                Err(RecipeError::Unavailable {
                    dut_id: node.id().to_owned(),
                    recipe: recipe.as_str(),
                    missing: "relay power or reset channel",
                })
            }
        }
        NodeRecipe::RebootIntoLoader => {
            if has_recovery && (has_reset || has_power) {
                Ok(vec![RecipeStep::EnterLoader])
            } else {
                Err(RecipeError::Unavailable {
                    dut_id: node.id().to_owned(),
                    recipe: recipe.as_str(),
                    missing: "relay recovery plus reset or power channel",
                })
            }
        }
        NodeRecipe::RebootIntoMaskrom => {
            if has_maskrom && (has_reset || has_power) {
                Ok(vec![RecipeStep::EnterMaskrom])
            } else {
                Err(RecipeError::Unavailable {
                    dut_id: node.id().to_owned(),
                    recipe: recipe.as_str(),
                    missing: "relay maskrom plus reset or power channel",
                })
            }
        }
    }
}

/// Compute the union of [`DutAction`] grants required to execute `steps`.
#[must_use]
pub fn required_actions(steps: &[RecipeStep]) -> BTreeSet<DutAction> {
    steps.iter().map(|step| step.required_action()).collect()
}

fn normalize_device_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

/// Validate that no two saved DUTs claim ownership of the same physical resource.
#[must_use]
pub fn validate_node_resources(file: &DutsFile) -> Vec<ResourceConflict> {
    let mut uarts: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    let mut relays: BTreeMap<(String, u8), Vec<String>> = BTreeMap::new();
    let mut adbs: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let mut captures: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    let mut probes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut hids: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for dut in &file.duts {
        let port = dut.serial.port.trim();
        if !port.is_empty() {
            let key = normalize_device_key(port);
            uarts
                .entry(key)
                .or_insert_with(|| (port.to_owned(), Vec::new()))
                .1
                .push(dut.id.clone());
        }

        if let RelayConfig::UsbSerial { node, channels, .. } = file.resolve_relay(&dut.relay) {
            let board_key = normalize_device_key(&node);
            if !board_key.is_empty() {
                for ch in channels.assigned() {
                    relays
                        .entry((board_key.clone(), ch))
                        .or_default()
                        .push(dut.id.clone());
                }
            }
        }

        if dut.adb.mode != "disabled" {
            let serial = dut.adb.serial.trim();
            if !serial.is_empty() {
                adbs.entry((dut.adb.tool.clone(), serial.to_owned()))
                    .or_default()
                    .push(dut.id.clone());
            }
        }

        for video in [
            dut.media
                .hdmi
                .has_video()
                .then_some(dut.media.hdmi.video.as_str()),
            dut.media
                .camera
                .has_video()
                .then_some(dut.media.camera.video.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            let key = normalize_device_key(video);
            captures
                .entry(key)
                .or_insert_with(|| (video.trim().to_owned(), Vec::new()))
                .1
                .push(dut.id.clone());
        }

        if dut.openocd.enabled && !dut.openocd.probe_serial.trim().is_empty() {
            probes
                .entry(dut.openocd.probe_serial.trim().to_owned())
                .or_default()
                .push(dut.id.clone());
        }

        if dut.hid.enabled {
            let vid = dut.hid.vendor_id.unwrap_or(0);
            let pid = dut.hid.product_id.unwrap_or(0);
            let serial = dut.hid.serial.trim();
            if vid != 0 || pid != 0 || !serial.is_empty() {
                let key = format!("{vid:04x}:{pid:04x}:{serial}");
                hids.entry(key).or_default().push(dut.id.clone());
            }
        }
    }

    let mut conflicts = Vec::new();
    for (_, (port, dut_ids)) in uarts {
        if dut_ids.len() > 1 {
            conflicts.push(ResourceConflict::DuplicateUart { port, dut_ids });
        }
    }
    for ((board_key, channel), dut_ids) in relays {
        if dut_ids.len() > 1 {
            conflicts.push(ResourceConflict::DuplicateRelayChannel {
                board_key,
                channel,
                dut_ids,
            });
        }
    }
    for ((tool, serial), dut_ids) in adbs {
        if dut_ids.len() > 1 {
            conflicts.push(ResourceConflict::DuplicateAdbSerial {
                tool,
                serial,
                dut_ids,
            });
        }
    }
    for (_, (input, dut_ids)) in captures {
        if dut_ids.len() > 1 {
            conflicts.push(ResourceConflict::DuplicateCaptureInput { input, dut_ids });
        }
    }
    for (probe_serial, dut_ids) in probes {
        if dut_ids.len() > 1 {
            conflicts.push(ResourceConflict::DuplicateOpenOcdProbe {
                probe_serial,
                dut_ids,
            });
        }
    }
    for (device_key, dut_ids) in hids {
        if dut_ids.len() > 1 {
            conflicts.push(ResourceConflict::DuplicateHidDevice {
                device_key,
                dut_ids,
            });
        }
    }
    conflicts
}
