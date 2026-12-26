//! Cgroup-inspired hierarchical DUT domains (`Domain`).
//!
//! Every DUT belongs to exactly one domain (defaulting to the immutable built-in
//! [`ROOT_DOMAIN_ID`]). Each domain's control scope covers its direct DUTs plus
//! every descendant subdomain's DUTs, so `root` naturally encompasses all DUTs.
//! Privilege delegation is monotonic: a child domain's effective actions are
//! always intersected with its ancestors' `allowed_actions`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize};

use crate::agent_access::DutAction;
use crate::dut_artifacts::name_component;
use crate::model::DutsFile;

/// Immutable built-in root domain representing all managed (non-isolated) devices.
pub const ROOT_DOMAIN_ID: &str = "root";
/// Immutable built-in sibling domain for devices excluded from `root` and all
/// domain MCP/Agent scopes (single-DUT dedicated endpoints remain opt-in per DUT).
pub const ISOLATED_DOMAIN_ID: &str = "isolated";
/// Canonical prefix for generated custom domain identifiers.
pub const DOMAIN_ID_PREFIX: &str = "dom-";
/// Maximum allowed nesting depth beneath `root` (`root` itself is depth `0`).
pub const MAX_DOMAIN_DEPTH: usize = 16;

/// Whether `id` names one of the immutable built-in domains (`root` or `isolated`).
#[must_use]
pub fn is_builtin_domain_id(id: &str) -> bool {
    id == ROOT_DOMAIN_ID || id == ISOLATED_DOMAIN_ID
}

/// Errors raised while validating or mutating the domain hierarchy.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DomainError {
    #[error("invalid domain id '{0}'")]
    InvalidId(String),
    #[error("domain id '{0}' is reserved")]
    ReservedId(String),
    #[error("duplicate domain id '{0}'")]
    DuplicateId(String),
    #[error("invalid domain name '{0}': {1}")]
    InvalidName(String, String),
    #[error("duplicate domain name '{0}'")]
    DuplicateName(String),
    #[error("parent domain '{0}' does not exist")]
    MissingParent(String),
    #[error("domain hierarchy cycle detected involving '{0}'")]
    CycleDetected(String),
    #[error("domain '{0}' exceeds maximum nesting depth ({MAX_DOMAIN_DEPTH})")]
    MaxDepthExceeded(String),
    #[error("unknown domain '{0}'")]
    UnknownDomain(String),
    #[error("the built-in root domain cannot be modified or deleted")]
    CannotModifyRoot,
    #[error("the built-in isolated domain cannot be modified or deleted")]
    CannotModifyIsolated,
    #[error("custom domains cannot be created under the built-in isolated domain")]
    CannotParentUnderIsolated,
    #[error("domain '{0}' still contains child domains or member DUTs")]
    DomainNotEmpty(String),
    #[error("unknown DUT '{0}'")]
    UnknownDut(String),
}

fn deserialize_known_actions_opt<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<DutAction>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<Vec<DutAction>>::deserialize(deserializer)?;
    Ok(opt.map(|actions| {
        actions
            .into_iter()
            .filter(|action| *action != DutAction::Unknown)
            .collect()
    }))
}

/// Persisted custom domain record inside `duts.json`.
///
/// The built-in [`ROOT_DOMAIN_ID`] domain is implicit and never serialized in
/// `duts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DutDomain {
    /// Stable identifier (`dom-<slug/uuid>`).
    pub id: String,
    /// Unique case-insensitive display name, also used as the folder name under
    /// `<workDir>/domains/<name>/`.
    pub name: String,
    /// Parent domain ID (`None` or `Some("root")` means direct child of `root`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Optional operator description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Optional cap on MCP actions granted by this domain (and inherited as an
    /// upper bound by all descendant subdomains). `None` inherits the parent's
    /// full effective action set.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_known_actions_opt"
    )]
    pub allowed_actions: Option<Vec<DutAction>>,
}

impl DutDomain {
    /// Normalized parent domain ID (`"root"` when omitted or empty).
    #[must_use]
    pub fn normalized_parent_id(&self) -> &str {
        self.parent_id
            .as_deref()
            .map(str::trim)
            .filter(|parent| !parent.is_empty())
            .unwrap_or(ROOT_DOMAIN_ID)
    }
}

/// Outcome returned when deleting a custom domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedDomainReport {
    pub domain_id: String,
    pub reparented_to: String,
    pub reparented_domains: Vec<String>,
    pub reparented_duts: Vec<String>,
}

/// Immutable precomputed snapshot of the domain tree, membership, and effective
/// action caps derived from a [`DutsFile`].
#[derive(Debug, Clone)]
pub struct DomainTopology {
    domains_by_id: BTreeMap<String, DutDomain>,
    parents: HashMap<String, String>,
    children: HashMap<String, Vec<String>>,
    ancestors: HashMap<String, Vec<String>>,
    descendants: HashMap<String, BTreeSet<String>>,
    direct_duts: HashMap<String, BTreeSet<String>>,
    effective_duts: HashMap<String, BTreeSet<String>>,
    dut_to_domain: HashMap<String, String>,
    effective_actions: HashMap<String, Vec<DutAction>>,
    dfs_order: Vec<String>,
    empty_set: BTreeSet<String>,
    empty_actions: Vec<DutAction>,
}

impl Default for DomainTopology {
    fn default() -> Self {
        let mut descendants = HashMap::new();
        let mut root_desc = BTreeSet::new();
        root_desc.insert(ROOT_DOMAIN_ID.to_owned());
        descendants.insert(ROOT_DOMAIN_ID.to_owned(), root_desc);
        let mut iso_desc = BTreeSet::new();
        iso_desc.insert(ISOLATED_DOMAIN_ID.to_owned());
        descendants.insert(ISOLATED_DOMAIN_ID.to_owned(), iso_desc);

        let mut ancestors = HashMap::new();
        ancestors.insert(ROOT_DOMAIN_ID.to_owned(), vec![ROOT_DOMAIN_ID.to_owned()]);
        ancestors.insert(
            ISOLATED_DOMAIN_ID.to_owned(),
            vec![ISOLATED_DOMAIN_ID.to_owned()],
        );

        let mut effective_actions = HashMap::new();
        effective_actions.insert(
            ROOT_DOMAIN_ID.to_owned(),
            DutAction::ALL_DOMAIN_ACTIONS.to_vec(),
        );
        effective_actions.insert(ISOLATED_DOMAIN_ID.to_owned(), Vec::new());

        let mut effective_duts = HashMap::new();
        effective_duts.insert(ROOT_DOMAIN_ID.to_owned(), BTreeSet::new());
        effective_duts.insert(ISOLATED_DOMAIN_ID.to_owned(), BTreeSet::new());

        Self {
            domains_by_id: BTreeMap::new(),
            parents: HashMap::new(),
            children: HashMap::new(),
            ancestors,
            descendants,
            direct_duts: HashMap::new(),
            effective_duts,
            dut_to_domain: HashMap::new(),
            effective_actions,
            dfs_order: vec![ROOT_DOMAIN_ID.to_owned(), ISOLATED_DOMAIN_ID.to_owned()],
            empty_set: BTreeSet::new(),
            empty_actions: Vec::new(),
        }
    }
}

impl DomainTopology {
    /// Build a consistent immutable topology snapshot from `duts`.
    ///
    /// Invalid parent references or dangling `dut.domain_id` entries degrade
    /// safely to [`ROOT_DOMAIN_ID`] so read-only runtime views never panic;
    /// config save paths must always enforce [`validate_domains`] first.
    #[must_use]
    pub fn from_duts(duts: &DutsFile) -> Self {
        let mut domains_by_id = BTreeMap::new();
        for dom in &duts.domains {
            let id = dom.id.trim();
            if id.is_empty() || is_builtin_domain_id(id) || domains_by_id.contains_key(id) {
                continue;
            }
            domains_by_id.insert(id.to_owned(), dom.clone());
        }

        let mut parents: HashMap<String, String> = HashMap::new();
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        children.insert(ROOT_DOMAIN_ID.to_owned(), Vec::new());

        for (id, dom) in &domains_by_id {
            let raw_parent = dom.normalized_parent_id();
            let parent = if raw_parent != id.as_str() && domains_by_id.contains_key(raw_parent) {
                raw_parent.to_owned()
            } else {
                ROOT_DOMAIN_ID.to_owned()
            };
            parents.insert(id.clone(), parent.clone());
            children.entry(parent).or_default().push(id.clone());
        }

        // Guard against any corrupted cycle by breaking edges back to root before traversal.
        let ids_snapshot: Vec<String> = domains_by_id.keys().cloned().collect();
        for id in &ids_snapshot {
            let mut visited = HashSet::new();
            visited.insert(id.as_str());
            let mut cur = parents.get(id).map(String::as_str);
            while let Some(parent) = cur {
                if parent == ROOT_DOMAIN_ID {
                    break;
                }
                if !visited.insert(parent) {
                    if let Some(old_parent) = parents.insert(id.clone(), ROOT_DOMAIN_ID.to_owned())
                        && let Some(list) = children.get_mut(&old_parent)
                    {
                        list.retain(|entry| entry != id);
                    }
                    children
                        .entry(ROOT_DOMAIN_ID.to_owned())
                        .or_default()
                        .push(id.clone());
                    break;
                }
                cur = parents.get(parent).map(String::as_str);
            }
        }

        for list in children.values_mut() {
            list.sort_unstable_by(|a, b| {
                let na = domains_by_id.get(a).map_or(a.as_str(), |d| d.name.as_str());
                let nb = domains_by_id.get(b).map_or(b.as_str(), |d| d.name.as_str());
                na.to_ascii_lowercase()
                    .cmp(&nb.to_ascii_lowercase())
                    .then_with(|| a.cmp(b))
            });
            list.dedup();
        }

        let mut ancestors: HashMap<String, Vec<String>> = HashMap::new();
        let mut effective_actions: HashMap<String, Vec<DutAction>> = HashMap::new();
        let mut dfs_order = Vec::with_capacity(domains_by_id.len() + 1);

        let mut stack: Vec<(String, Vec<String>, Vec<DutAction>)> = vec![(
            ROOT_DOMAIN_ID.to_owned(),
            vec![ROOT_DOMAIN_ID.to_owned()],
            DutAction::ALL_DOMAIN_ACTIONS.to_vec(),
        )];
        while let Some((node_id, chain, actions)) = stack.pop() {
            dfs_order.push(node_id.clone());
            ancestors.insert(node_id.clone(), chain.clone());
            effective_actions.insert(node_id.clone(), actions.clone());

            if let Some(kids) = children.get(&node_id) {
                for kid in kids.iter().rev() {
                    let mut kid_chain = Vec::with_capacity(chain.len() + 1);
                    kid_chain.push(kid.clone());
                    kid_chain.extend(chain.iter().cloned());

                    let kid_actions = match domains_by_id
                        .get(kid)
                        .and_then(|d| d.allowed_actions.as_deref())
                    {
                        Some(cap) => actions
                            .iter()
                            .copied()
                            .filter(|action| cap.contains(action))
                            .collect(),
                        None => actions.clone(),
                    };
                    stack.push((kid.clone(), kid_chain, kid_actions));
                }
            }
        }

        let mut direct_duts: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut dut_to_domain: HashMap<String, String> = HashMap::new();
        for dut in &duts.duts {
            let assigned = match dut.domain_id.as_deref().map(str::trim) {
                Some(ISOLATED_DOMAIN_ID) => ISOLATED_DOMAIN_ID,
                Some(did) if !did.is_empty() && domains_by_id.contains_key(did) => did,
                _ => ROOT_DOMAIN_ID,
            }
            .to_owned();
            dut_to_domain.insert(dut.id.clone(), assigned.clone());
            direct_duts
                .entry(assigned)
                .or_default()
                .insert(dut.id.clone());
        }

        // Compute descendant domain sets and effective DUT sets bottom-up.
        let mut descendants: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut effective_duts: HashMap<String, BTreeSet<String>> = HashMap::new();
        for node_id in dfs_order.iter().rev() {
            let mut desc = BTreeSet::new();
            desc.insert(node_id.clone());
            let mut eff = direct_duts.get(node_id).cloned().unwrap_or_default();
            if let Some(kids) = children.get(node_id) {
                for kid in kids {
                    if let Some(kid_desc) = descendants.get(kid) {
                        desc.extend(kid_desc.iter().cloned());
                    }
                    if let Some(kid_eff) = effective_duts.get(kid) {
                        eff.extend(kid_eff.iter().cloned());
                    }
                }
            }
            descendants.insert(node_id.clone(), desc);
            effective_duts.insert(node_id.clone(), eff);
        }

        // Register built-in `isolated` as a top-level sibling excluded from `root`.
        let iso_duts = direct_duts
            .get(ISOLATED_DOMAIN_ID)
            .cloned()
            .unwrap_or_default();
        let mut iso_desc = BTreeSet::new();
        iso_desc.insert(ISOLATED_DOMAIN_ID.to_owned());
        ancestors.insert(
            ISOLATED_DOMAIN_ID.to_owned(),
            vec![ISOLATED_DOMAIN_ID.to_owned()],
        );
        descendants.insert(ISOLATED_DOMAIN_ID.to_owned(), iso_desc);
        effective_duts.insert(ISOLATED_DOMAIN_ID.to_owned(), iso_duts);
        effective_actions.insert(ISOLATED_DOMAIN_ID.to_owned(), Vec::new());
        dfs_order.push(ISOLATED_DOMAIN_ID.to_owned());

        Self {
            domains_by_id,
            parents,
            children,
            ancestors,
            descendants,
            direct_duts,
            effective_duts,
            dut_to_domain,
            effective_actions,
            dfs_order,
            empty_set: BTreeSet::new(),
            empty_actions: Vec::new(),
        }
    }

    /// Whether `domain_id` is a built-in domain (`root` / `isolated`) or a known custom domain.
    #[must_use]
    pub fn domain_exists(&self, domain_id: &str) -> bool {
        is_builtin_domain_id(domain_id) || self.domains_by_id.contains_key(domain_id)
    }

    /// Whether `dut_id` is assigned to the built-in `isolated` domain.
    #[must_use]
    pub fn is_dut_isolated(&self, dut_id: &str) -> bool {
        self.known_dut_domain(dut_id) == Some(ISOLATED_DOMAIN_ID)
    }

    /// Look up a custom domain definition by ID (`None` for `root`).
    #[must_use]
    pub fn domain(&self, domain_id: &str) -> Option<&DutDomain> {
        self.domains_by_id.get(domain_id)
    }

    /// Return all domain IDs in deterministic DFS tree order starting with `root`.
    #[must_use]
    pub fn all_domain_ids(&self) -> &[String] {
        &self.dfs_order
    }

    /// Parent domain ID (`None` for `root` and `isolated`, `Some("root")` for top-level custom domains).
    #[must_use]
    pub fn parent_of(&self, domain_id: &str) -> Option<&str> {
        if is_builtin_domain_id(domain_id) {
            None
        } else {
            self.parents.get(domain_id).map(String::as_str)
        }
    }

    /// Direct child domain IDs of `domain_id`.
    #[must_use]
    pub fn child_domain_ids(&self, domain_id: &str) -> &[String] {
        self.children.get(domain_id).map_or(&[], Vec::as_slice)
    }

    /// Ordered ancestor chain `[domain_id, parent, ..., "root"]`.
    #[must_use]
    pub fn ancestors_of_domain(&self, domain_id: &str) -> &[String] {
        self.ancestors.get(domain_id).map_or(&[], Vec::as_slice)
    }

    /// Direct domain assigned to `dut_id`, returning `None` when `dut_id` is unknown.
    #[must_use]
    pub fn known_dut_domain(&self, dut_id: &str) -> Option<&str> {
        self.dut_to_domain.get(dut_id).map(String::as_str)
    }

    /// Direct domain assigned to `dut_id` (defaults to [`ROOT_DOMAIN_ID`] for UI/display).
    #[must_use]
    pub fn dut_domain(&self, dut_id: &str) -> &str {
        self.known_dut_domain(dut_id).unwrap_or(ROOT_DOMAIN_ID)
    }

    /// Ordered ancestor chain `[direct_domain, parent, ..., "root"]` for a known managed `dut_id`.
    /// Returns an empty vector for unknown/deleted or `isolated` DUT IDs so callers fail closed.
    #[must_use]
    pub fn ancestors_of_dut(&self, dut_id: &str) -> Vec<String> {
        match self.known_dut_domain(dut_id) {
            Some(ISOLATED_DOMAIN_ID) | None => Vec::new(),
            Some(dom) => self.ancestors_of_domain(dom).to_vec(),
        }
    }

    /// Domain IDs covered by `domain_id`, including `domain_id` itself.
    #[must_use]
    pub fn descendant_domains(&self, domain_id: &str) -> &BTreeSet<String> {
        self.descendants.get(domain_id).unwrap_or(&self.empty_set)
    }

    /// DUT IDs directly assigned to `domain_id` (excluding child subdomains).
    #[must_use]
    pub fn direct_dut_ids(&self, domain_id: &str) -> &BTreeSet<String> {
        self.direct_duts.get(domain_id).unwrap_or(&self.empty_set)
    }

    /// All DUT IDs controlled by `domain_id` (direct plus all descendant subdomains).
    #[must_use]
    pub fn effective_dut_ids(&self, domain_id: &str) -> &BTreeSet<String> {
        self.effective_duts
            .get(domain_id)
            .unwrap_or(&self.empty_set)
    }

    /// Effective MCP actions permitted for `domain_id` after monotonic ancestor intersection.
    #[must_use]
    pub fn effective_actions(&self, domain_id: &str) -> &[DutAction] {
        self.effective_actions
            .get(domain_id)
            .map_or(self.empty_actions.as_slice(), Vec::as_slice)
    }

    /// Whether `dut_id` is in `domain_id`'s direct membership or any descendant subdomain.
    #[must_use]
    pub fn domain_contains_dut(&self, domain_id: &str, dut_id: &str) -> bool {
        self.effective_duts
            .get(domain_id)
            .is_some_and(|set| set.contains(dut_id))
    }

    /// Whether `ancestor` is equal to `descendant` or strictly above it in the tree.
    #[must_use]
    pub fn is_ancestor_or_self(&self, ancestor: &str, descendant: &str) -> bool {
        self.ancestors
            .get(descendant)
            .is_some_and(|chain| chain.iter().any(|entry| entry == ancestor))
    }

    /// Folder name under `<workDir>/domains/` (`"root"` for `root`, `None` for `isolated`, `domain.name` for custom domains).
    #[must_use]
    pub fn domain_folder_name(&self, domain_id: &str) -> Option<&str> {
        if domain_id == ROOT_DOMAIN_ID {
            Some(ROOT_DOMAIN_ID)
        } else if domain_id == ISOLATED_DOMAIN_ID {
            None
        } else {
            self.domains_by_id
                .get(domain_id)
                .map(|dom| dom.name.as_str())
        }
    }

    /// Display name for a domain (`"root"` / `"isolated"` for built-in domains).
    #[must_use]
    pub fn domain_display_name<'a>(&'a self, domain_id: &'a str) -> &'a str {
        if domain_id == ISOLATED_DOMAIN_ID {
            ISOLATED_DOMAIN_ID
        } else {
            self.domain_folder_name(domain_id).unwrap_or(domain_id)
        }
    }

    /// Human-readable hierarchical path (`"/"` for `root`, `"/isolated"` for `isolated`, `"/Lab A/RK3576"` for nested domains).
    #[must_use]
    pub fn domain_path_display(&self, domain_id: &str) -> String {
        if domain_id == ROOT_DOMAIN_ID {
            return "/".to_owned();
        }
        if domain_id == ISOLATED_DOMAIN_ID {
            return "/isolated".to_owned();
        }
        let chain = self.ancestors_of_domain(domain_id);
        let segments: Vec<&str> = chain
            .iter()
            .rev()
            .filter(|id| id.as_str() != ROOT_DOMAIN_ID)
            .filter_map(|id| self.domain_folder_name(id))
            .collect();
        if segments.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}", segments.join("/"))
        }
    }

    /// Nesting depth beneath `root` (`0` for `root`).
    #[must_use]
    pub fn depth(&self, domain_id: &str) -> usize {
        self.ancestors_of_domain(domain_id).len().saturating_sub(1)
    }

    /// Domain IDs whose shared image directory is visible (read-only or read-write)
    /// to a credential bound to `domain_id`: its ancestors (inherited images) plus
    /// itself and its descendants.
    #[must_use]
    pub fn visible_domain_ids_for_domain(&self, domain_id: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for ancestor in self.ancestors_of_domain(domain_id) {
            out.insert(ancestor.clone());
        }
        for desc in self.descendant_domains(domain_id) {
            out.insert(desc.clone());
        }
        out
    }

    /// Domain IDs whose shared image directory is readable by a single-DUT credential.
    #[must_use]
    pub fn visible_domain_ids_for_dut(&self, dut_id: &str) -> BTreeSet<String> {
        self.ancestors_of_dut(dut_id).into_iter().collect()
    }
}

/// Validate a custom domain ID (non-empty ASCII `[A-Za-z0-9_.-]`, not reserved `"root"`).
pub fn validate_domain_id(id: &str) -> Result<&str, DomainError> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(DomainError::InvalidId(id.to_owned()));
    }
    if trimmed.eq_ignore_ascii_case(ROOT_DOMAIN_ID)
        || trimmed.eq_ignore_ascii_case(ISOLATED_DOMAIN_ID)
    {
        return Err(DomainError::ReservedId(trimmed.to_owned()));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(DomainError::InvalidId(id.to_owned()));
    }
    Ok(trimmed)
}

/// Validate a custom domain name (safe single folder name, not reserved `"root"`).
pub fn validate_domain_name(name: &str) -> Result<&str, DomainError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(DomainError::InvalidName(
            name.to_owned(),
            "name must not be empty".to_owned(),
        ));
    }
    if trimmed.eq_ignore_ascii_case(ROOT_DOMAIN_ID)
        || trimmed.eq_ignore_ascii_case(ISOLATED_DOMAIN_ID)
    {
        return Err(DomainError::ReservedId(trimmed.to_owned()));
    }
    if trimmed.starts_with('.') {
        return Err(DomainError::InvalidName(
            name.to_owned(),
            "name must not start with '.'".to_owned(),
        ));
    }
    name_component(trimmed)
        .map_err(|err| DomainError::InvalidName(name.to_owned(), err.to_string()))?;
    Ok(trimmed)
}

/// Validate the entire domain tree and all DUT domain assignments inside `duts`.
pub fn validate_domains(duts: &DutsFile) -> Result<(), DomainError> {
    let mut ids: HashSet<&str> = HashSet::new();
    let mut names_lower: HashSet<String> = HashSet::new();
    let mut parents: HashMap<&str, &str> = HashMap::new();

    for dom in &duts.domains {
        let id = validate_domain_id(&dom.id)?;
        if dom.id != id {
            return Err(DomainError::InvalidId(dom.id.clone()));
        }
        if !ids.insert(id) {
            return Err(DomainError::DuplicateId(id.to_owned()));
        }
        let name = validate_domain_name(&dom.name)?;
        if dom.name != name {
            return Err(DomainError::InvalidName(
                dom.name.clone(),
                "name must not have leading or trailing whitespace".to_owned(),
            ));
        }
        let lower = name.to_lowercase();
        if !names_lower.insert(lower) {
            return Err(DomainError::DuplicateName(name.to_owned()));
        }
        if let Some(raw_parent) = dom.parent_id.as_deref()
            && raw_parent != raw_parent.trim()
        {
            return Err(DomainError::InvalidId(raw_parent.to_owned()));
        }
        parents.insert(id, dom.normalized_parent_id());
    }

    for (&id, &parent) in &parents {
        if parent == ISOLATED_DOMAIN_ID {
            return Err(DomainError::CannotParentUnderIsolated);
        }
        if parent != ROOT_DOMAIN_ID && !ids.contains(parent) {
            return Err(DomainError::MissingParent(parent.to_owned()));
        }
        if parent == id {
            return Err(DomainError::CycleDetected(id.to_owned()));
        }
    }

    for &id in &ids {
        let mut seen = HashSet::new();
        seen.insert(id);
        let mut depth = 1usize;
        let mut cur = parents.get(id).copied().unwrap_or(ROOT_DOMAIN_ID);
        while cur != ROOT_DOMAIN_ID {
            if !seen.insert(cur) {
                return Err(DomainError::CycleDetected(id.to_owned()));
            }
            depth += 1;
            if depth > MAX_DOMAIN_DEPTH {
                return Err(DomainError::MaxDepthExceeded(id.to_owned()));
            }
            cur = parents.get(cur).copied().unwrap_or(ROOT_DOMAIN_ID);
        }
    }

    for dut in &duts.duts {
        if let Some(domain_id) = dut.domain_id.as_deref() {
            let trimmed = domain_id.trim();
            if !trimmed.is_empty() && !is_builtin_domain_id(trimmed) && !ids.contains(trimmed) {
                return Err(DomainError::UnknownDomain(trimmed.to_owned()));
            }
        }
    }

    Ok(())
}

/// Generate a fresh unique custom domain identifier (`dom-<8 hex>`).
#[must_use]
pub fn generate_domain_id() -> String {
    let raw = uuid::Uuid::new_v4().simple().to_string();
    format!("{DOMAIN_ID_PREFIX}{}", &raw[..8])
}

impl DutsFile {
    /// Insert or update a custom domain while validating the full tree atomically.
    pub fn upsert_domain(&mut self, mut domain: DutDomain) -> Result<(), DomainError> {
        fn trim_in_place(s: &mut String) {
            let trimmed_end = s.trim_end().len();
            s.truncate(trimmed_end);
            let leading = s.len() - s.trim_start().len();
            if leading > 0 {
                s.drain(..leading);
            }
        }
        trim_in_place(&mut domain.id);
        trim_in_place(&mut domain.name);
        if domain.id == ROOT_DOMAIN_ID {
            return Err(DomainError::CannotModifyRoot);
        }
        if domain.id == ISOLATED_DOMAIN_ID {
            return Err(DomainError::CannotModifyIsolated);
        }
        if let Some(parent) = domain.parent_id.as_deref() {
            let trimmed = parent.trim();
            if trimmed == ISOLATED_DOMAIN_ID {
                return Err(DomainError::CannotParentUnderIsolated);
            }
            domain.parent_id =
                (!trimmed.is_empty() && trimmed != ROOT_DOMAIN_ID).then(|| trimmed.to_owned());
        }
        let mut next = self.clone();
        if let Some(existing) = next.domains.iter_mut().find(|d| d.id == domain.id) {
            *existing = domain;
        } else {
            next.domains.push(domain);
        }
        validate_domains(&next)?;
        *self = next;
        Ok(())
    }

    /// Reparent a custom domain beneath `new_parent_id` (`None` or `Some("root")` = under `root`).
    pub fn move_domain(
        &mut self,
        domain_id: &str,
        new_parent_id: Option<&str>,
    ) -> Result<(), DomainError> {
        let domain_id = domain_id.trim();
        if domain_id == ROOT_DOMAIN_ID {
            return Err(DomainError::CannotModifyRoot);
        }
        if domain_id == ISOLATED_DOMAIN_ID {
            return Err(DomainError::CannotModifyIsolated);
        }
        if new_parent_id.map(str::trim) == Some(ISOLATED_DOMAIN_ID) {
            return Err(DomainError::CannotParentUnderIsolated);
        }
        let normalized_parent = new_parent_id
            .map(str::trim)
            .filter(|parent| !parent.is_empty() && *parent != ROOT_DOMAIN_ID)
            .map(str::to_owned);
        let mut next = self.clone();
        let Some(target) = next.domains.iter_mut().find(|d| d.id == domain_id) else {
            return Err(DomainError::UnknownDomain(domain_id.to_owned()));
        };
        target.parent_id = normalized_parent;
        validate_domains(&next)?;
        *self = next;
        Ok(())
    }

    /// Delete a custom domain.
    ///
    /// When `reparent_children` is `true`, child subdomains and direct member DUTs
    /// move up to the deleted domain's parent (defaulting to `root`). When `false`,
    /// deletion fails with [`DomainError::DomainNotEmpty`] if any child or member exists.
    pub fn delete_domain(
        &mut self,
        domain_id: &str,
        reparent_children: bool,
    ) -> Result<DeletedDomainReport, DomainError> {
        let domain_id = domain_id.trim();
        if domain_id == ROOT_DOMAIN_ID {
            return Err(DomainError::CannotModifyRoot);
        }
        if domain_id == ISOLATED_DOMAIN_ID {
            return Err(DomainError::CannotModifyIsolated);
        }
        let mut next = self.clone();
        let Some(idx) = next.domains.iter().position(|d| d.id == domain_id) else {
            return Err(DomainError::UnknownDomain(domain_id.to_owned()));
        };
        let target_parent = next.domains[idx].normalized_parent_id().to_owned();
        let new_parent_opt = (target_parent != ROOT_DOMAIN_ID).then(|| target_parent.clone());

        let has_children = next
            .domains
            .iter()
            .any(|d| d.id != domain_id && d.normalized_parent_id() == domain_id);
        let has_duts = next
            .duts
            .iter()
            .any(|dut| dut.domain_id.as_deref().map(str::trim) == Some(domain_id));
        if !reparent_children && (has_children || has_duts) {
            return Err(DomainError::DomainNotEmpty(domain_id.to_owned()));
        }

        let mut reparented_domains = Vec::new();
        for dom in &mut next.domains {
            if dom.id != domain_id && dom.normalized_parent_id() == domain_id {
                dom.parent_id.clone_from(&new_parent_opt);
                reparented_domains.push(dom.id.clone());
            }
        }
        let mut reparented_duts = Vec::new();
        for dut in &mut next.duts {
            if dut.domain_id.as_deref().map(str::trim) == Some(domain_id) {
                dut.domain_id.clone_from(&new_parent_opt);
                reparented_duts.push(dut.id.clone());
            }
        }
        next.domains.remove(idx);
        next.disabled_mcp_domains.remove(domain_id);
        next.mcp_loopback_only_domains.remove(domain_id);
        validate_domains(&next)?;
        *self = next;

        Ok(DeletedDomainReport {
            domain_id: domain_id.to_owned(),
            reparented_to: target_parent,
            reparented_domains,
            reparented_duts,
        })
    }

    /// Assign `dut_id` to `domain_id` (`None` or `Some("root")` assigns it to built-in root;
    /// `Some("isolated")` isolates it from `root` and all domain MCP scopes).
    pub fn assign_dut_domain(
        &mut self,
        dut_id: &str,
        domain_id: Option<&str>,
    ) -> Result<(), DomainError> {
        let dut_id = dut_id.trim();
        let normalized = domain_id
            .map(str::trim)
            .filter(|id| !id.is_empty() && *id != ROOT_DOMAIN_ID)
            .map(str::to_owned);
        if let Some(ref did) = normalized
            && did != ISOLATED_DOMAIN_ID
            && !self.domains.iter().any(|d| d.id == *did)
        {
            return Err(DomainError::UnknownDomain(did.clone()));
        }
        let Some(dut) = self.duts.iter_mut().find(|d| d.id == dut_id) else {
            return Err(DomainError::UnknownDut(dut_id.to_owned()));
        };
        dut.domain_id = normalized;
        Ok(())
    }
}
