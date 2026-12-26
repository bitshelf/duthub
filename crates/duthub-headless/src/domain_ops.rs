//! Domain hierarchy, shared image, and domain MCP management operations on [`DaemonCore`].

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use duthub_core::agent_access::{AgentListener, EndpointScope};
use duthub_core::domain::{
    DeletedDomainReport, DomainTopology, DutDomain, ISOLATED_DOMAIN_ID, ROOT_DOMAIN_ID,
    generate_domain_id, is_builtin_domain_id, validate_domain_id,
};
use duthub_core::domain_artifacts::{
    self, DomainImageEntry, commit_domain_image_upload_temp, create_domain_image_upload_temp,
    delete_domain_image, ensure_domain_image_dir, list_domain_images, record_domain_file_hash,
    remove_domain_image_upload_temp, take_over_orphaned_domain_dir,
};
use duthub_core::dut_artifacts::validate_image_filename;
use duthub_core::keys::delete_mcp_token_with;
use duthub_core::util::lock_unpoisoned;
use sha2::{Digest, Sha256};

use crate::cleanup::{self, CleanupStep, DomainCleanupOps};
use crate::config::{ConfigError, ConfigKind, ConfigRevisions};
use crate::core::DaemonCore;

/// MCP endpoint state for one domain returned by [`DaemonCore::list_domains`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainMcpStatus {
    pub enabled: bool,
    pub loopback_only: bool,
    pub port: u16,
    pub credential_id: Option<String>,
    pub listener_id: Option<String>,
    pub running: bool,
    pub url: Option<String>,
    pub error: Option<String>,
}

/// Complete domain view returned by [`DaemonCore::list_domains`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainDetail {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub path: String,
    pub depth: usize,
    pub description: String,
    pub is_root: bool,
    pub is_isolated: bool,
    pub allowed_actions: Option<Vec<String>>,
    pub effective_actions: Vec<String>,
    pub direct_dut_ids: Vec<String>,
    pub effective_dut_ids: Vec<String>,
    pub child_domain_ids: Vec<String>,
    pub mcp: DomainMcpStatus,
}

/// Shared image metadata returned by [`DaemonCore::list_domain_images`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainImageInfo {
    pub id: String,
    pub filename: String,
    pub domain_id: String,
    pub domain_name: String,
    pub bytes: u64,
    pub mtime_unix_ms: Option<u64>,
    pub sha256: Option<String>,
    pub inherited: bool,
}

impl DomainImageInfo {
    fn from_entry(entry: DomainImageEntry, inherited: bool) -> Self {
        Self {
            id: entry.id,
            filename: entry.filename,
            domain_id: entry.domain_id,
            domain_name: entry.domain_name,
            bytes: entry.bytes,
            mtime_unix_ms: entry.mtime_unix_ms,
            sha256: entry.sha256,
            inherited,
        }
    }
}

impl DaemonCore {
    /// Return every domain in deterministic tree order starting with built-in `"root"`.
    #[must_use]
    pub fn list_domains(&self) -> Vec<DomainDetail> {
        let duts = self.config().duts();
        let settings = self.config().settings();
        let topology = DomainTopology::from_duts(&duts);
        let lan_ip = self.preferred_lan_ipv4();
        let handles = lock_unpoisoned(self.mcp_handles());

        let mut ordered = Vec::new();
        let mut stack = vec![ROOT_DOMAIN_ID.to_owned()];
        while let Some(domain_id) = stack.pop() {
            let is_root = domain_id == ROOT_DOMAIN_ID;
            let domain = topology.domain(&domain_id);
            let name = if is_root {
                "Global".to_owned()
            } else {
                domain.map_or_else(|| domain_id.clone(), |d| d.name.clone())
            };
            let parent_id = if is_root {
                None
            } else {
                topology.parent_of(&domain_id).map(str::to_owned)
            };
            let description = domain.map_or_else(String::new, |d| d.description.clone());
            let allowed_actions = domain.and_then(|d| {
                d.allowed_actions
                    .as_ref()
                    .map(|list| list.iter().map(|a| a.as_str().to_owned()).collect())
            });
            let effective_actions = topology
                .effective_actions(&domain_id)
                .iter()
                .map(|a| a.as_str().to_owned())
                .collect();
            let direct_dut_ids = topology
                .direct_dut_ids(&domain_id)
                .iter()
                .cloned()
                .collect();
            let effective_dut_ids = topology
                .effective_dut_ids(&domain_id)
                .iter()
                .cloned()
                .collect();
            let child_domain_ids = topology.child_domain_ids(&domain_id).to_vec();

            let mcp = if is_root {
                let enabled = settings.agent_access.enabled;
                let loopback_only = !settings.agent_access.lan_access;
                let port = settings.agent_access.http_port;
                let scope = EndpointScope::root_domain();
                let running = handles.listener_running("main", &scope);
                let error = (!running)
                    .then(|| handles.failure_for_port(port).map(str::to_owned))
                    .flatten();
                let host = if enabled && !loopback_only {
                    lan_ip.map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string())
                } else {
                    "127.0.0.1".to_owned()
                };
                let url = Some(format!("http://{host}:{port}/mcp"));
                let cred_id = settings
                    .agent_access
                    .credential_for_domain(ROOT_DOMAIN_ID)
                    .map(|c| c.id.clone());
                DomainMcpStatus {
                    enabled,
                    loopback_only,
                    port,
                    credential_id: cred_id,
                    listener_id: None,
                    running,
                    url,
                    error,
                }
            } else {
                let enabled = !duts.disabled_mcp_domains.contains(&domain_id);
                let loopback_only = duts.mcp_loopback_only_domains.contains(&domain_id);
                let listener = settings.agent_access.listener_for_domain(&domain_id);
                let listener_id = listener.map(|l| l.id.clone());
                let configured_port = listener.map_or(0, |l| l.port);
                let scope = EndpointScope::domain(&domain_id);
                let running = listener_id
                    .as_deref()
                    .is_some_and(|id| handles.listener_running(id, &scope));
                let port = if configured_port == 0 {
                    listener_id
                        .as_deref()
                        .and_then(|id| handles.bound_port_for_domain_listener(id))
                        .unwrap_or(0)
                } else {
                    configured_port
                };
                let error = (!running && port != 0)
                    .then(|| handles.failure_for_port(port).map(str::to_owned))
                    .flatten();
                let cred_id = settings
                    .agent_access
                    .credential_for_domain(&domain_id)
                    .map(|c| c.id.clone());
                let url = (enabled && port != 0).then(|| {
                    let host = if settings.agent_access.lan_access && !loopback_only {
                        lan_ip.map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string())
                    } else {
                        "127.0.0.1".to_owned()
                    };
                    format!("http://{host}:{port}/mcp")
                });
                DomainMcpStatus {
                    enabled,
                    loopback_only,
                    port,
                    credential_id: cred_id,
                    listener_id,
                    running,
                    url,
                    error,
                }
            };

            ordered.push(DomainDetail {
                id: domain_id.clone(),
                name,
                parent_id,
                path: topology.domain_path_display(&domain_id),
                depth: topology.depth(&domain_id),
                description,
                is_root,
                is_isolated: false,
                allowed_actions,
                effective_actions,
                direct_dut_ids,
                effective_dut_ids,
                child_domain_ids: child_domain_ids.clone(),
                mcp,
            });

            // Reverse push so DFS visits children in deterministic sorted order.
            for child in child_domain_ids.into_iter().rev() {
                stack.push(child);
            }
        }
        // Append built-in `isolated` sibling at the top level (never under `root`).
        let iso_duts: Vec<String> = topology
            .direct_dut_ids(ISOLATED_DOMAIN_ID)
            .iter()
            .cloned()
            .collect();
        ordered.push(DomainDetail {
            id: ISOLATED_DOMAIN_ID.to_owned(),
            name: "Isolated".to_owned(),
            parent_id: None,
            path: "/isolated".to_owned(),
            depth: 0,
            description: String::new(),
            is_root: false,
            is_isolated: true,
            allowed_actions: None,
            effective_actions: Vec::new(),
            direct_dut_ids: iso_duts.clone(),
            effective_dut_ids: iso_duts,
            child_domain_ids: Vec::new(),
            mcp: DomainMcpStatus {
                enabled: false,
                loopback_only: true,
                port: 0,
                credential_id: None,
                listener_id: None,
                running: false,
                url: None,
                error: None,
            },
        });
        ordered
    }

    /// Insert or update a custom domain record. Generates a `dom-*` ID when `domain.id` is blank.
    pub fn upsert_domain(
        &self,
        mut domain: DutDomain,
        base_revision: Option<u64>,
    ) -> Result<(ConfigRevisions, DutDomain), ConfigError> {
        if domain.id.trim().is_empty() {
            domain.id = generate_domain_id();
        }
        let target_id = domain.id.trim().to_owned();
        let fallback = domain.clone();
        let revisions = self
            .config()
            .update_duts_with_revision(base_revision, move |duts| {
                duts.upsert_domain(domain)
                    .map_err(|err| ConfigError::Invalid(err.to_string()))?;
                Ok(())
            })?;
        let saved = self.config().duts();
        let persisted = saved
            .domains
            .iter()
            .find(|d| d.id == target_id)
            .cloned()
            .unwrap_or(fallback);
        self.apply_duts_side_effects(&saved);
        self.ensure_domain_mcp_endpoints(&saved);
        self.refresh_mcp_snapshot();
        self.emit_config_changed(ConfigKind::Duts, revisions);
        Ok((revisions, persisted))
    }

    /// Reparent a custom domain under `new_parent_id` (`None` or `"root"` moves under root).
    pub fn move_domain(
        &self,
        domain_id: &str,
        new_parent_id: Option<&str>,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let dom_id = domain_id.to_owned();
        let parent = new_parent_id.map(str::to_owned);
        let revisions = self
            .config()
            .update_duts_with_revision(base_revision, move |duts| {
                duts.move_domain(&dom_id, parent.as_deref())
                    .map_err(|err| ConfigError::Invalid(err.to_string()))?;
                Ok(())
            })?;
        let saved = self.config().duts();
        self.apply_duts_side_effects(&saved);
        self.refresh_mcp_snapshot();
        self.emit_config_changed(ConfigKind::Duts, revisions);
        Ok(revisions)
    }

    /// Assign a DUT to `domain_id` (`None` or `"root"` assigns to built-in root).
    pub fn assign_dut_domain(
        &self,
        dut_id: &str,
        domain_id: Option<&str>,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        let dut = dut_id.to_owned();
        let dom = domain_id.map(str::to_owned);
        let revisions = self
            .config()
            .update_duts_with_revision(base_revision, move |duts| {
                duts.assign_dut_domain(&dut, dom.as_deref())
                    .map_err(|err| ConfigError::Invalid(err.to_string()))?;
                Ok(())
            })?;
        let saved = self.config().duts();
        self.apply_duts_side_effects(&saved);
        self.refresh_mcp_snapshot();
        self.emit_config_changed(ConfigKind::Duts, revisions);
        Ok(revisions)
    }

    /// Delete a custom domain and run ordered cleanup:
    /// strip domain MCP -> persist removal (reparenting children/DUTs) ->
    /// stop & join domain Agent -> delete domain Agent directory.
    pub fn delete_domain(
        &self,
        domain_id: &str,
        base_revision: Option<u64>,
    ) -> Result<(ConfigRevisions, DeletedDomainReport), ConfigError> {
        struct DaemonDomainCleanupOps<'a> {
            core: &'a DaemonCore,
            base_revision: Option<u64>,
            persist_result: Option<Result<(ConfigRevisions, DeletedDomainReport), ConfigError>>,
        }

        impl DomainCleanupOps for DaemonDomainCleanupOps<'_> {
            fn strip_mcp(&mut self, domain_id: &str) -> bool {
                let mut removed_creds = Vec::new();
                let mut mutated_settings = false;
                let listener_id = self
                    .core
                    .config()
                    .settings()
                    .agent_access
                    .listener_for_domain(domain_id)
                    .map(|l| l.id.clone());
                let updated = self.core.config().update_settings_internal(|settings| {
                    let before_l = settings.agent_access.listeners.len();
                    let before_c = settings.agent_access.agents.len();
                    settings.agent_access.agents.retain(|cred| {
                        let matches_scope = cred.scope.as_domain_id() == Some(domain_id);
                        let matches_listener = listener_id
                            .as_deref()
                            .is_some_and(|id| cred.listener_id.as_deref() == Some(id));
                        if matches_scope || matches_listener {
                            removed_creds.push(cred.id.clone());
                            false
                        } else {
                            true
                        }
                    });
                    settings
                        .agent_access
                        .listeners
                        .retain(|l| l.scope.as_domain_id() != Some(domain_id));
                    mutated_settings = settings.agent_access.listeners.len() != before_l
                        || settings.agent_access.agents.len() != before_c;
                    mutated_settings
                });
                let Ok(revisions) = updated else {
                    return false;
                };
                for cred_id in &removed_creds {
                    if let Err(err) = delete_mcp_token_with(self.core.secrets().as_ref(), cred_id) {
                        let _ = cleanup::append_pending_cleanup(
                            self.core.config().work_dir(),
                            cred_id,
                            CleanupStep::DeleteDomainMcpToken,
                            &err.to_string(),
                        );
                    }
                    self.core.leases().revoke_credential(cred_id);
                }
                if mutated_settings {
                    let saved = self.core.config().settings();
                    self.core.apply_settings_side_effects(&saved);
                    self.core
                        .emit_config_changed(ConfigKind::Settings, revisions);
                }
                true
            }

            fn persist_removal(&mut self, domain_id: &str) -> Result<(), String> {
                let id_owned = domain_id.to_owned();
                let mut report_out = None;
                let res = self
                    .core
                    .config()
                    .update_duts_with_revision(self.base_revision, |duts| {
                        let report = duts
                            .delete_domain(&id_owned, true)
                            .map_err(|err| ConfigError::Invalid(err.to_string()))?;
                        duts.disabled_mcp_domains.remove(&id_owned);
                        duts.mcp_loopback_only_domains.remove(&id_owned);
                        report_out = Some(report);
                        Ok(())
                    })
                    .map(|revs| {
                        (
                            revs,
                            report_out.unwrap_or_else(|| DeletedDomainReport {
                                domain_id: id_owned.clone(),
                                reparented_to: ROOT_DOMAIN_ID.to_owned(),
                                reparented_domains: Vec::new(),
                                reparented_duts: Vec::new(),
                            }),
                        )
                    });
                let ok = res.is_ok();
                let err_msg = res.as_ref().err().map(ToString::to_string);
                self.persist_result = Some(res);
                if ok {
                    let _ = self.core.config().remove_domain_binding(domain_id);
                    Ok(())
                } else {
                    // Roll back MCP provisioning if a concurrent revision conflict occurred.
                    let current_duts = self.core.config().duts();
                    self.core.ensure_domain_mcp_endpoints(&current_duts);
                    Err(err_msg.unwrap_or_else(|| "failed to persist domain deletion".to_owned()))
                }
            }

            fn stop_and_join(&mut self, domain_id: &str) -> bool {
                !matches!(
                    lock_unpoisoned(self.core.agents())
                        .stop_and_join(domain_id, Duration::from_secs(3)),
                    duthub_agent::host::StopJoin::TimedOut
                )
            }

            fn delete_agent_dir(&mut self, domain_id: &str) -> Result<(), String> {
                cleanup::delete_domain_agent_dir_idempotent(
                    self.core.config().work_dir(),
                    domain_id,
                )
            }

            fn record_pending_cleanup(&mut self, domain_id: &str, step: CleanupStep, reason: &str) {
                let _ = cleanup::append_pending_cleanup(
                    self.core.config().work_dir(),
                    domain_id,
                    step,
                    reason,
                );
            }
        }

        if is_builtin_domain_id(domain_id.trim()) {
            return Err(ConfigError::Invalid(format!(
                "cannot delete built-in domain '{domain_id}'"
            )));
        }
        let validated_id =
            validate_domain_id(domain_id).map_err(|err| ConfigError::Invalid(err.to_string()))?;
        if validated_id != domain_id {
            return Err(ConfigError::Invalid(
                "domain ID must not have leading or trailing whitespace".to_owned(),
            ));
        }
        // Pre-validate domain existence and optimistic concurrency BEFORE touching MCP or keyring.
        let current_revs = self.config().revisions();
        if let Some(expected) = base_revision
            && current_revs.duts != expected
        {
            return Err(ConfigError::Conflict {
                kind: ConfigKind::Duts,
                expected,
                actual: current_revs.duts,
            });
        }
        if !self
            .config()
            .duts()
            .domains
            .iter()
            .any(|d| d.id == domain_id)
        {
            return Err(ConfigError::NotFound(format!(
                "domain not found: {domain_id}"
            )));
        }
        let mut ops = DaemonDomainCleanupOps {
            core: self,
            base_revision,
            persist_result: None,
        };
        let cleanup_res = cleanup::run_remove_domain(&mut ops, domain_id);
        let (revisions, report) = match (cleanup_res, ops.persist_result) {
            (Ok(outcome), Some(Ok(pair))) => {
                if !outcome.warnings.is_empty() {
                    tracing::warn!(
                        domain_id = %domain_id,
                        warnings = ?outcome.warnings,
                        "domain deletion completed with pending cleanup warnings"
                    );
                }
                pair
            }
            (_, Some(Err(err))) => return Err(err),
            (Err(err), _) => return Err(ConfigError::Io(err)),
            (Ok(_), None) => return Err(ConfigError::Io("domain deletion did not persist".into())),
        };
        let saved = self.config().duts();
        self.apply_duts_side_effects(&saved);
        self.refresh_mcp_snapshot();
        self.emit_config_changed(ConfigKind::Duts, revisions);
        Ok((revisions, report))
    }

    /// Configure MCP endpoint switches (`enabled`, `loopback_only`, `port`) for a domain.
    pub fn set_domain_mcp(
        &self,
        domain_id: &str,
        enabled: Option<bool>,
        loopback_only: Option<bool>,
        port: Option<u16>,
        base_revision: Option<u64>,
    ) -> Result<ConfigRevisions, ConfigError> {
        if domain_id == ISOLATED_DOMAIN_ID {
            return Err(ConfigError::Invalid(
                "built-in isolated domain does not expose an MCP endpoint".to_owned(),
            ));
        }
        let is_root = domain_id == ROOT_DOMAIN_ID;
        if !is_root {
            validate_domain_id(domain_id).map_err(|err| ConfigError::Invalid(err.to_string()))?;
            let duts = self.config().duts();
            if !duts.domains.iter().any(|d| d.id == domain_id) {
                return Err(ConfigError::NotFound(format!(
                    "domain not found: {domain_id}"
                )));
            }
        }

        if is_root {
            let current_revs = self.config().revisions();
            if let Some(expected) = base_revision
                && current_revs.settings != expected
            {
                return Err(ConfigError::Conflict {
                    kind: ConfigKind::Settings,
                    expected,
                    actual: current_revs.settings,
                });
            }
            if let Some(p) = port
                && p != 0
            {
                let cur_settings = self.config().settings();
                let cur_duts = self.config().duts();
                if p != cur_settings.agent_access.http_port
                    && (cur_settings
                        .agent_access
                        .listeners
                        .iter()
                        .any(|l| l.port == p)
                        || cur_duts
                            .duts
                            .iter()
                            .any(|d| d.a2a.enabled && d.a2a.port == p))
                {
                    return Err(ConfigError::Invalid(format!(
                        "port {p} is already assigned to another endpoint"
                    )));
                }
            }
            let mut mutated_root = false;
            let revisions = self.config().update_settings_internal(|settings| {
                let mut mutated = false;
                if let Some(en) = enabled
                    && settings.agent_access.enabled != en
                {
                    settings.agent_access.enabled = en;
                    mutated = true;
                }
                if let Some(lo) = loopback_only {
                    let target_lan = !lo;
                    if settings.agent_access.lan_access != target_lan {
                        settings.agent_access.lan_access = target_lan;
                        mutated = true;
                    }
                }
                if let Some(p) = port
                    && p != 0
                    && settings.agent_access.http_port != p
                {
                    settings.agent_access.http_port = p;
                    mutated = true;
                }
                mutated_root = mutated;
                mutated
            })?;
            let saved_duts = self.config().duts();
            let saved_settings = self.config().settings();
            self.apply_settings_side_effects(&saved_settings);
            let provisioned = self.ensure_domain_mcp_endpoints(&saved_duts);
            if mutated_root && !provisioned {
                self.emit_config_changed(ConfigKind::Settings, revisions);
            }
            return Ok(self.config().revisions());
        }

        // Enforce `base_revision` on all custom-domain MCP mutations, including port-only updates.
        if let Some(expected) = base_revision {
            let current_revs = self.config().revisions();
            if current_revs.duts != expected {
                return Err(ConfigError::Conflict {
                    kind: ConfigKind::Duts,
                    expected,
                    actual: current_revs.duts,
                });
            }
        }
        let listener_id_for_dom = format!(
            "{}{}",
            duthub_core::agent_access::DutAction::DOMAIN_LISTENER_PREFIX,
            domain_id
        );
        if let Some(target_port) = port
            && target_port != 0
        {
            let cur_settings = self.config().settings();
            let cur_duts = self.config().duts();
            if crate::core::mcp_port_configured(
                &cur_settings,
                &cur_duts,
                target_port,
                Some(&listener_id_for_dom),
            ) {
                return Err(ConfigError::Invalid(format!(
                    "port {target_port} is already assigned to another endpoint"
                )));
            }
        }

        if enabled.is_some() || loopback_only.is_some() {
            let dom_id = domain_id.to_owned();
            let revisions =
                self.config()
                    .update_duts_with_revision(base_revision, move |duts| {
                        if let Some(en) = enabled {
                            if en {
                                duts.disabled_mcp_domains.remove(&dom_id);
                            } else {
                                duts.disabled_mcp_domains.insert(dom_id.clone());
                            }
                        }
                        if let Some(lo) = loopback_only {
                            if lo {
                                duts.mcp_loopback_only_domains.insert(dom_id.clone());
                            } else {
                                duts.mcp_loopback_only_domains.remove(&dom_id);
                            }
                        }
                        Ok(())
                    })?;
            self.emit_config_changed(ConfigKind::Duts, revisions);
        }

        let saved_duts = self.config().duts();
        let domain_enabled = !saved_duts.disabled_mcp_domains.contains(domain_id);
        let mut emitted_settings = false;
        if domain_enabled && let Some(target_port) = port {
            let dom_id = domain_id.to_owned();
            let mut mutated_port = false;
            let settings_rev = self.config().update_settings_internal(|settings| {
                if let Some(listener) = settings
                    .agent_access
                    .listeners
                    .iter_mut()
                    .find(|l| l.scope.as_domain_id() == Some(dom_id.as_str()))
                {
                    if listener.port == target_port {
                        return false;
                    }
                    listener.port = target_port;
                    mutated_port = true;
                    true
                } else {
                    settings.agent_access.listeners.push(AgentListener {
                        id: listener_id_for_dom.clone(),
                        port: target_port,
                        scope: EndpointScope::domain(&dom_id),
                    });
                    mutated_port = true;
                    true
                }
            })?;
            if mutated_port {
                self.emit_config_changed(ConfigKind::Settings, settings_rev);
                emitted_settings = true;
            }
        }

        let provisioned = self.ensure_domain_mcp_endpoints(&saved_duts);
        if !provisioned && emitted_settings {
            let saved_settings = self.config().settings();
            self.apply_settings_side_effects(&saved_settings);
        }
        self.apply_duts_side_effects(&saved_duts);
        self.refresh_mcp_snapshot();
        Ok(self.config().revisions())
    }

    /// List shared firmware images for `domain_id` (optionally including inherited ancestor images).
    pub fn list_domain_images(
        &self,
        domain_id: &str,
        include_inherited: bool,
    ) -> Result<Vec<DomainImageInfo>, String> {
        if domain_id == ISOLATED_DOMAIN_ID {
            return Ok(Vec::new());
        }
        let duts = self.config().duts();
        let topology = DomainTopology::from_duts(&duts);
        if !topology.domain_exists(domain_id) {
            return Err(format!("domain not found: {domain_id}"));
        }
        let mut results = Vec::new();
        let mut visit = vec![(domain_id.to_owned(), false)];
        if include_inherited {
            for ancestor in topology
                .ancestors_of_domain(domain_id)
                .iter()
                .filter(|id| id.as_str() != domain_id)
            {
                visit.push((ancestor.clone(), true));
            }
        }
        for (dom_id, inherited) in visit {
            let folder = topology
                .domain_folder_name(&dom_id)
                .ok_or_else(|| format!("domain has no folder mapping: {dom_id}"))?;
            let entries = list_domain_images(self.artifact_root(), &dom_id, folder)
                .map_err(|err| format!("failed to list images for domain '{dom_id}': {err}"))?;
            for entry in entries {
                results.push(DomainImageInfo::from_entry(entry, inherited));
            }
        }
        Ok(results)
    }

    /// Stream-copy a local firmware image file into a domain's shared `image/` folder and record its SHA-256.
    pub fn import_domain_image(
        &self,
        domain_id: &str,
        src_path: &Path,
        filename: Option<&str>,
    ) -> Result<DomainImageInfo, String> {
        if domain_id == ISOLATED_DOMAIN_ID {
            return Err("built-in isolated domain does not support shared images".to_owned());
        }
        let duts = self.config().duts();
        let topology = DomainTopology::from_duts(&duts);
        if !topology.domain_exists(domain_id) {
            return Err(format!("domain not found: {domain_id}"));
        }
        let folder = topology
            .domain_folder_name(domain_id)
            .ok_or_else(|| format!("domain has no folder mapping: {domain_id}"))?;
        let raw_name = match filename.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => name.to_owned(),
            None => src_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| "source path has no valid UTF-8 filename".to_owned())?
                .to_owned(),
        };
        let validated_name = validate_image_filename(&raw_name)
            .map_err(|err| format!("invalid image filename '{raw_name}': {err}"))?;

        ensure_domain_image_dir(self.artifact_root(), domain_id, folder)
            .map_err(|err| format!("failed to prepare domain image directory: {err}"))?;

        let temp_name = format!(".upload-{}.part", uuid::Uuid::new_v4().simple());
        let mut src = std::fs::File::open(src_path).map_err(|err| {
            format!(
                "failed to open source image '{}': {err}",
                src_path.display()
            )
        })?;
        let (mut dst, _staged_path) =
            create_domain_image_upload_temp(self.artifact_root(), domain_id, folder, &temp_name)
                .map_err(|err| format!("failed to create staging file: {err}"))?;

        let mut hasher = Sha256::new();
        let mut buf = [0_u8; 16 * 1024];
        let mut total_bytes = 0_u64;
        loop {
            match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(err) = dst.write_all(&buf[..n]) {
                        drop(dst);
                        remove_domain_image_upload_temp(
                            self.artifact_root(),
                            domain_id,
                            folder,
                            &temp_name,
                        );
                        return Err(format!("failed to write staged image: {err}"));
                    }
                    hasher.update(&buf[..n]);
                    total_bytes = total_bytes.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => {
                    drop(dst);
                    remove_domain_image_upload_temp(
                        self.artifact_root(),
                        domain_id,
                        folder,
                        &temp_name,
                    );
                    return Err(format!("failed to read source image: {err}"));
                }
            }
        }
        if let Err(err) = dst.flush().and_then(|()| dst.sync_all()) {
            drop(dst);
            remove_domain_image_upload_temp(self.artifact_root(), domain_id, folder, &temp_name);
            return Err(format!("failed to sync staged image: {err}"));
        }
        drop(dst);

        commit_domain_image_upload_temp(
            self.artifact_root(),
            domain_id,
            folder,
            &temp_name,
            validated_name,
            true,
        )
        .map_err(|err| {
            remove_domain_image_upload_temp(self.artifact_root(), domain_id, folder, &temp_name);
            format!("failed to commit imported image: {err}")
        })?;

        let sha256 = hasher
            .finalize()
            .iter()
            .fold(String::with_capacity(64), |mut acc, b| {
                use std::fmt::Write as _;
                let _ = write!(acc, "{b:02x}");
                acc
            });
        let resolved_path = domain_artifacts::resolve_domain_image(
            self.artifact_root(),
            domain_id,
            folder,
            validated_name,
        )
        .ok();
        let mtime_unix_ms = resolved_path
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_millis()).ok());
        if let Err(err) = record_domain_file_hash(
            self.artifact_root(),
            domain_id,
            folder,
            validated_name,
            &sha256,
            total_bytes,
            mtime_unix_ms,
        ) {
            tracing::warn!(
                domain_id = %domain_id,
                filename = %validated_name,
                %err,
                "failed to persist domain image hash manifest"
            );
        }

        Ok(DomainImageInfo {
            id: format!(
                "{}{domain_id}/image/{validated_name}",
                domain_artifacts::DOMAIN_IMAGE_ID_PREFIX
            ),
            filename: validated_name.to_owned(),
            domain_id: domain_id.to_owned(),
            domain_name: folder.to_owned(),
            bytes: total_bytes,
            mtime_unix_ms,
            sha256: Some(sha256),
            inherited: false,
        })
    }

    /// Delete a shared firmware image owned directly by `domain_id`.
    pub fn delete_domain_image(&self, domain_id: &str, filename: &str) -> Result<(), String> {
        let duts = self.config().duts();
        let topology = DomainTopology::from_duts(&duts);
        let folder = topology
            .domain_folder_name(domain_id)
            .ok_or_else(|| format!("domain not found: {domain_id}"))?;
        delete_domain_image(self.artifact_root(), domain_id, folder, filename).map_err(|err| {
            format!("failed to delete image '{filename}' in domain '{domain_id}': {err}")
        })
    }

    /// Take over an orphaned `<workDir>/domains/<folder>/` directory for `domain_id`.
    pub fn takeover_domain_dir(&self, domain_id: &str) -> Result<bool, String> {
        let duts = self.config().duts();
        let topology = DomainTopology::from_duts(&duts);
        let folder = topology
            .domain_folder_name(domain_id)
            .ok_or_else(|| format!("domain not found: {domain_id}"))?;
        let live_refs: Vec<&str> = topology
            .all_domain_ids()
            .iter()
            .map(String::as_str)
            .collect();
        let taken =
            take_over_orphaned_domain_dir(self.artifact_root(), domain_id, folder, &live_refs)
                .map_err(|err| format!("failed to take over domain directory '{folder}': {err}"))?;
        Ok(taken.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleanup::{CleanupStep, DomainCleanupOps, run_remove_domain};
    use crate::core::DaemonCore;

    fn test_core(tmp: &tempfile::TempDir) -> std::sync::Arc<DaemonCore> {
        let config_dir = tmp.path().join(".duthub");
        let work_dir = config_dir.join("data");
        std::fs::create_dir_all(&work_dir).unwrap();
        DaemonCore::start(crate::core::DaemonOptions {
            config_dir,
            work_dir,
            artifact_root: tmp.path().to_path_buf(),
            secrets: std::sync::Arc::new(duthub_core::keys::MemorySecretStore::new()),
            hid_backend: None,
            control_backend: None,
            network_provider: None,
            start_protocol_servers: false,
            start_device_watchers: false,
            demo_delay_ms: 1,
        })
        .expect("boot test DaemonCore")
    }

    #[test]
    fn list_domain_images_does_not_duplicate_own_images() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(&tmp);
        core.upsert_domain(
            DutDomain {
                id: "dom-lab".into(),
                name: "LabA".into(),
                parent_id: None,
                description: String::new(),
                allowed_actions: None,
            },
            None,
        )
        .unwrap();

        let src_root = tmp.path().join("src-root.img");
        let src_lab = tmp.path().join("src-lab.img");
        std::fs::write(&src_root, b"root-bytes").unwrap();
        std::fs::write(&src_lab, b"lab-bytes").unwrap();
        core.import_domain_image(ROOT_DOMAIN_ID, &src_root, Some("root.img"))
            .unwrap();
        core.import_domain_image("dom-lab", &src_lab, Some("lab.img"))
            .unwrap();

        let root_imgs = core.list_domain_images(ROOT_DOMAIN_ID, true).unwrap();
        assert_eq!(root_imgs.len(), 1);
        assert_eq!(root_imgs[0].filename, "root.img");
        assert!(!root_imgs[0].inherited);

        let lab_imgs = core.list_domain_images("dom-lab", true).unwrap();
        assert_eq!(lab_imgs.len(), 2);
        let lab_own: Vec<_> = lab_imgs.iter().filter(|i| !i.inherited).collect();
        let lab_inherited: Vec<_> = lab_imgs.iter().filter(|i| i.inherited).collect();
        assert_eq!(lab_own.len(), 1);
        assert_eq!(lab_own[0].filename, "lab.img");
        assert_eq!(lab_inherited.len(), 1);
        assert_eq!(lab_inherited[0].filename, "root.img");

        let own_only = core.list_domain_images("dom-lab", false).unwrap();
        assert_eq!(own_only.len(), 1);
        assert_eq!(own_only[0].filename, "lab.img");
    }

    #[test]
    fn delete_domain_rejects_stale_revision_and_missing_id_without_stripping_mcp() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(&tmp);
        core.upsert_domain(
            DutDomain {
                id: "dom-a".into(),
                name: "DomainA".into(),
                parent_id: None,
                description: String::new(),
                allowed_actions: None,
            },
            None,
        )
        .unwrap();
        assert!(
            core.config()
                .settings()
                .agent_access
                .listener_for_domain("dom-a")
                .is_some()
        );

        let stale = core.delete_domain("dom-a", Some(9999));
        assert!(matches!(stale, Err(ConfigError::Conflict { .. })));
        assert!(
            core.config()
                .settings()
                .agent_access
                .listener_for_domain("dom-a")
                .is_some(),
            "stale delete must leave MCP listener intact"
        );

        let missing = core.delete_domain("dom-missing", None);
        assert!(matches!(missing, Err(ConfigError::NotFound(_))));
    }

    #[test]
    fn run_remove_domain_defers_dir_delete_when_stop_times_out() {
        struct TimeoutOps {
            dir_deleted: bool,
            pending: Vec<CleanupStep>,
        }
        impl DomainCleanupOps for TimeoutOps {
            fn strip_mcp(&mut self, _domain_id: &str) -> bool {
                true
            }
            fn persist_removal(&mut self, _domain_id: &str) -> Result<(), String> {
                Ok(())
            }
            fn stop_and_join(&mut self, _domain_id: &str) -> bool {
                false
            }
            fn delete_agent_dir(&mut self, _domain_id: &str) -> Result<(), String> {
                self.dir_deleted = true;
                Ok(())
            }
            fn record_pending_cleanup(
                &mut self,
                _domain_id: &str,
                step: CleanupStep,
                _reason: &str,
            ) {
                self.pending.push(step);
            }
        }
        let mut ops = TimeoutOps {
            dir_deleted: false,
            pending: Vec::new(),
        };
        let outcome = run_remove_domain(&mut ops, "dom-slow").unwrap();
        assert!(!outcome.complete);
        assert!(!ops.dir_deleted, "must not delete dir on TimedOut");
        assert_eq!(ops.pending, vec![CleanupStep::DeleteDomainAgentDir]);
    }

    #[test]
    fn set_domain_mcp_checks_base_revision_port_conflicts_and_disabled_state() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(&tmp);
        core.upsert_domain(
            DutDomain {
                id: "dom-a".into(),
                name: "DomainA".into(),
                parent_id: None,
                description: String::new(),
                allowed_actions: None,
            },
            None,
        )
        .unwrap();
        let root_port = core.config().settings().agent_access.http_port;
        let conflict = core.set_domain_mcp("dom-a", None, None, Some(root_port), None);
        assert!(matches!(conflict, Err(ConfigError::Invalid(_))));

        let stale = core.set_domain_mcp("dom-a", None, None, Some(19123), Some(9999));
        assert!(matches!(stale, Err(ConfigError::Conflict { .. })));

        core.set_domain_mcp("dom-a", Some(false), None, Some(19124), None)
            .unwrap();
        assert!(
            core.config()
                .settings()
                .agent_access
                .listener_for_domain("dom-a")
                .is_none(),
            "disabled domain must not leave a listener in settings"
        );
    }

    #[test]
    fn list_domains_includes_root_and_isolated_and_blocks_isolated_ops() {
        let tmp = tempfile::tempdir().unwrap();
        let core = test_core(&tmp);
        let list = core.list_domains();
        assert!(list.iter().any(|d| d.id == ROOT_DOMAIN_ID && d.is_root));
        assert!(list.iter().any(|d| d.id == ISOLATED_DOMAIN_ID
            && d.is_isolated
            && d.effective_actions.is_empty()));
        assert!(matches!(
            core.set_domain_mcp(ISOLATED_DOMAIN_ID, Some(true), None, None, None),
            Err(ConfigError::Invalid(_))
        ));
        assert!(matches!(
            core.delete_domain(ISOLATED_DOMAIN_ID, None),
            Err(ConfigError::Invalid(_))
        ));
        assert!(core.start_agent_session(ISOLATED_DOMAIN_ID).is_err());
        assert_eq!(
            core.list_domain_images(ISOLATED_DOMAIN_ID, true).unwrap(),
            [] as [DomainImageInfo; 0]
        );
    }
}
