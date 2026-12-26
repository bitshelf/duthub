//! Integration tests for cgroup-style DUT domains, shared images,
//! dynamic authorization, lease revocation, and workspace confinement.

use std::collections::{BTreeMap, BTreeSet};

use duthub_core::agent_access::{
    AgentAccessRuntime, AgentAccessSettings, AgentCredential, AgentListener, DutAction,
    EndpointScope, generate_token,
};
use duthub_core::domain::{
    DomainError, DomainTopology, DutDomain, MAX_DOMAIN_DEPTH, ROOT_DOMAIN_ID, validate_domains,
};
use duthub_core::domain_artifacts::{
    DOMAIN_OWNER_MARKER, ImageSourceScope, ResolveImageError, commit_domain_image_upload_temp,
    create_domain_image_upload_temp, delete_domain_image, list_domain_images, orphaned_domain_dir,
    resolve_dut_or_inherited_image, take_over_orphaned_domain_dir,
};
use duthub_core::dut_artifacts::{IMAGE_DIR, commit_image_upload_temp, create_image_upload_temp};
use duthub_core::lease::{ControlLeaseManager, LeaseHolder};
use duthub_core::model::{
    AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, DutsFile, FlashConfig, HidConfig,
    McpConfig, OpenOcdConfig, RelayConfig, SerialConfig,
};
use duthub_core::workspace_fs::{WorkspaceRootPolicy, list_dir, read_text_file};

fn dut(id: &str, name: &str, domain_id: Option<&str>) -> DutConfig {
    DutConfig {
        id: id.into(),
        name: name.into(),
        domain_id: domain_id.map(str::to_owned),
        serial: SerialConfig::default(),
        adb: AdbConfig::default(),
        relay: RelayConfig::Disabled,
        mcp: McpConfig::default_http(),
        a2a: DutA2aConfig::default(),
        flash: FlashConfig::default(),
        media: DutMediaConfig::default(),
        heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
        openocd: OpenOcdConfig::default(),
        hid: HidConfig::default(),
    }
}

fn empty_duts() -> DutsFile {
    DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: Vec::new(),
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: Vec::new(),
    }
}

#[test]
fn domain_tree_validation_and_mutations() {
    let mut file = empty_duts();
    file.duts.push(dut("dut-1", "Board1", None));

    // Reject reserved root ID and name.
    assert!(matches!(
        file.upsert_domain(DutDomain {
            id: ROOT_DOMAIN_ID.into(),
            name: "Global".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: None,
        }),
        Err(DomainError::CannotModifyRoot)
    ));
    assert!(matches!(
        file.upsert_domain(DutDomain {
            id: "dom-a".into(),
            name: "Root".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: None,
        }),
        Err(DomainError::ReservedId(_))
    ));

    // Build root -> LabA -> RK3576.
    file.upsert_domain(DutDomain {
        id: "dom-lab".into(),
        name: "LabA".into(),
        parent_id: None,
        description: "Lab A".into(),
        allowed_actions: Some(vec![
            DutAction::Read,
            DutAction::SerialWrite,
            DutAction::Flash,
        ]),
    })
    .unwrap();
    file.upsert_domain(DutDomain {
        id: "dom-rk".into(),
        name: "RK3576".into(),
        parent_id: Some("dom-lab".into()),
        description: String::new(),
        // Attempted escalation (Power) must be clamped by parent.
        allowed_actions: Some(vec![DutAction::Read, DutAction::Power, DutAction::Flash]),
    })
    .unwrap();
    file.assign_dut_domain("dut-1", Some("dom-rk")).unwrap();

    // Case-insensitive duplicate name rejected.
    assert!(matches!(
        file.upsert_domain(DutDomain {
            id: "dom-dup".into(),
            name: "laba".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: None,
        }),
        Err(DomainError::DuplicateName(_))
    ));

    // Cycle rejected on move.
    assert!(matches!(
        file.move_domain("dom-lab", Some("dom-rk")),
        Err(DomainError::CycleDetected(_))
    ));

    // Monotonic action clamping verified.
    let topo = DomainTopology::from_duts(&file);
    assert_eq!(topo.domain_path_display("dom-rk"), "/LabA/RK3576");
    assert_eq!(
        topo.effective_actions("dom-rk"),
        &[DutAction::Read, DutAction::Flash]
    );
    assert!(topo.domain_contains_dut(ROOT_DOMAIN_ID, "dut-1"));
    assert!(topo.domain_contains_dut("dom-lab", "dut-1"));
    assert!(topo.domain_contains_dut("dom-rk", "dut-1"));

    // Non-reparent delete fails while DUT is inside.
    assert!(matches!(
        file.delete_domain("dom-rk", false),
        Err(DomainError::DomainNotEmpty(_))
    ));

    // Reparent delete moves dut-1 up to dom-lab.
    let report = file.delete_domain("dom-rk", true).unwrap();
    assert_eq!(report.reparented_to, "dom-lab");
    assert_eq!(report.reparented_duts, vec!["dut-1"]);
    assert_eq!(file.duts[0].domain_id.as_deref(), Some("dom-lab"));
}

#[test]
fn domain_depth_limit_enforced() {
    let mut file = empty_duts();
    let mut parent: Option<String> = None;
    for i in 0..=MAX_DOMAIN_DEPTH {
        let id = format!("dom-d{i}");
        file.domains.push(DutDomain {
            id: id.clone(),
            name: format!("D{i}"),
            parent_id: parent,
            description: String::new(),
            allowed_actions: None,
        });
        parent = Some(id);
    }
    assert!(matches!(
        validate_domains(&file),
        Err(DomainError::MaxDepthExceeded(_))
    ));
}

#[test]
fn shared_domain_images_inherit_nearest_first_and_block_cross_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let mut file = empty_duts();
    file.upsert_domain(DutDomain {
        id: "dom-a".into(),
        name: "LabA".into(),
        parent_id: None,
        description: String::new(),
        allowed_actions: None,
    })
    .unwrap();
    file.upsert_domain(DutDomain {
        id: "dom-a1".into(),
        name: "RK3576".into(),
        parent_id: Some("dom-a".into()),
        description: String::new(),
        allowed_actions: None,
    })
    .unwrap();
    file.upsert_domain(DutDomain {
        id: "dom-b".into(),
        name: "LabB".into(),
        parent_id: None,
        description: String::new(),
        allowed_actions: None,
    })
    .unwrap();
    file.duts.push(dut("dut-1", "Board1", Some("dom-a1")));
    file.duts.push(dut("dut-2", "Board2", Some("dom-a1")));
    let topo = DomainTopology::from_duts(&file);

    // Stage root/shared.img, LabA/shared.img, LabB/secret.img.
    for (dom_id, folder, filename, payload) in [
        (
            ROOT_DOMAIN_ID,
            "root",
            "shared.img",
            b"root-data".as_slice(),
        ),
        ("dom-a", "LabA", "shared.img", b"lab-a-data".as_slice()),
        ("dom-a", "LabA", "common.img", b"common-data".as_slice()),
        ("dom-b", "LabB", "secret.img", b"lab-b-data".as_slice()),
    ] {
        let tmp_name = ".upload-test.part";
        let (mut f, _) = create_domain_image_upload_temp(root, dom_id, folder, tmp_name).unwrap();
        std::io::Write::write_all(&mut f, payload).unwrap();
        drop(f);
        commit_domain_image_upload_temp(root, dom_id, folder, tmp_name, filename, false).unwrap();
    }

    // Stage private image on dut-1 only.
    let (mut f, _) = create_image_upload_temp(root, "dut-1", "Board1", ".upload-d1.part").unwrap();
    std::io::Write::write_all(&mut f, b"dut1-private").unwrap();
    drop(f);
    commit_image_upload_temp(
        root,
        "dut-1",
        "Board1",
        ".upload-d1.part",
        "shared.img",
        false,
    )
    .unwrap();

    // Bare lookup: dut-1 gets private, dut-2 gets nearest ancestor (LabA).
    let r1 = resolve_dut_or_inherited_image(root, "dut-1", "Board1", &topo, "shared.img").unwrap();
    assert_eq!(r1.scope, ImageSourceScope::Dut("dut-1".into()));
    assert_eq!(r1.canonical_file_id, format!("{IMAGE_DIR}/shared.img"));

    let r2 = resolve_dut_or_inherited_image(root, "dut-2", "Board2", &topo, "shared.img").unwrap();
    assert_eq!(
        r2.scope,
        ImageSourceScope::Domain {
            domain_id: "dom-a".into(),
            domain_name: "LabA".into(),
        }
    );
    assert_eq!(r2.canonical_file_id, "domain:dom-a/image/shared.img");

    // Explicit root lookup bypasses nearer LabA image.
    let r_root = resolve_dut_or_inherited_image(
        root,
        "dut-2",
        "Board2",
        &topo,
        "domain:root/image/shared.img",
    )
    .unwrap();
    assert_eq!(std::fs::read(&r_root.path).unwrap(), b"root-data");

    // Cross-branch explicit lookup is rejected.
    let err = resolve_dut_or_inherited_image(
        root,
        "dut-1",
        "Board1",
        &topo,
        "domain:dom-b/image/secret.img",
    )
    .unwrap_err();
    assert!(matches!(err, ResolveImageError::DomainUnauthorized { .. }));

    // Orphan detection & takeover.
    let orphan = orphaned_domain_dir(root, "dom-new", "LabB", &["dom-a", "dom-a1"])
        .unwrap()
        .expect("LabB marker is orphaned");
    assert_eq!(orphan.owner, "dom-b");
    take_over_orphaned_domain_dir(root, "dom-new", "LabB", &["dom-a", "dom-a1"]).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("domains/LabB").join(DOMAIN_OWNER_MARKER)).unwrap(),
        "dom-new"
    );

    // Listing & delete.
    let imgs = list_domain_images(root, "dom-a", "LabA").unwrap();
    assert_eq!(imgs.len(), 2);
    delete_domain_image(root, "dom-a", "LabA", "common.img").unwrap();
    assert_eq!(list_domain_images(root, "dom-a", "LabA").unwrap().len(), 1);
}

#[test]
fn moving_dut_out_of_domain_revokes_active_lease_immediately() {
    let mut file = empty_duts();
    file.upsert_domain(DutDomain {
        id: "dom-a".into(),
        name: "LabA".into(),
        parent_id: None,
        description: String::new(),
        allowed_actions: None,
    })
    .unwrap();
    file.duts.push(dut("dut-1", "Board1", Some("dom-a")));

    let token = generate_token();
    let settings = AgentAccessSettings {
        enabled: true,
        listeners: vec![AgentListener {
            id: "listener-domain-dom-a".into(),
            port: 8801,
            scope: EndpointScope::domain("dom-a"),
        }],
        agents: vec![AgentCredential {
            id: "cred-domain-dom-a".into(),
            listener_id: Some("listener-domain-dom-a".into()),
            scope: EndpointScope::domain("dom-a"),
            agent_name: "LabA".into(),
            token: token.clone(),
            enabled: true,
            action_filter: None,
        }],
        ..Default::default()
    };

    let rt =
        AgentAccessRuntime::from_settings_and_topology(settings, DomainTopology::from_duts(&file));
    let leases = ControlLeaseManager::new(Some(duthub_core::audit::AuditSink::memory()));
    leases.set_agent_access(rt.clone());
    leases.set_auth_enabled(true);

    let principal = rt
        .authenticate_http(Some("listener-domain-dom-a"), Some(&token))
        .unwrap();
    rt.authorize(&principal, "dut-1", DutAction::SerialWrite)
        .unwrap();
    let holder = LeaseHolder::Agent {
        agent_name: "LabA".into(),
        credential_id: "cred-domain-dom-a".into(),
    };
    let grant = leases.acquire("dut-1", &holder, None).unwrap();
    assert_eq!(leases.status("dut-1").phase, duthub_core::LeasePhase::Held);

    // Move dut-1 back to root, update topology, and revoke unauthorized leases.
    file.assign_dut_domain("dut-1", None).unwrap();
    rt.update_topology(DomainTopology::from_duts(&file));
    leases.revoke_unauthorized_leases(|cred_id, dut_id| {
        rt.credential_can_access_dut(cred_id, dut_id)
    });

    assert!(rt.authorize(&principal, "dut-1", DutAction::Read).is_err());
    assert_eq!(leases.status("dut-1").phase, duthub_core::LeasePhase::Free);
    assert!(leases.renew("dut-1", &grant.lease_id).is_err());
}

#[test]
fn workspace_fs_exposes_ancestor_and_descendant_domains_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("Board1")).unwrap();
    std::fs::write(root.join("Board1/.duthub-dut-id"), "dut-1").unwrap();
    std::fs::write(root.join("Board1/log.txt"), "b1").unwrap();
    std::fs::create_dir_all(root.join("domains/root/image")).unwrap();
    std::fs::write(root.join("domains/root/.duthub-domain-id"), "root").unwrap();
    std::fs::write(root.join("domains/root/image/note.txt"), "root-note").unwrap();
    std::fs::create_dir_all(root.join("domains/LabB/image")).unwrap();
    std::fs::write(root.join("domains/LabB/.duthub-domain-id"), "dom-b").unwrap();
    std::fs::write(root.join("domains/LabB/image/secret.txt"), "b-note").unwrap();

    let (_, entries, _) = list_dir(
        root,
        "/",
        true,
        4,
        WorkspaceRootPolicy::DomainScoped,
        |d| d == "dut-1",
        |dom| dom == "root",
    )
    .unwrap();
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"/domains/root/image/note.txt"));
    assert!(paths.contains(&"/Board1/log.txt"));
    assert!(!paths.iter().any(|p| p.contains("LabB")));

    assert!(
        read_text_file(
            root,
            "/domains/LabB/image/secret.txt",
            0,
            512,
            WorkspaceRootPolicy::DomainScoped,
            |d| d == "dut-1",
            |dom| dom == "root",
        )
        .is_err()
    );
}

#[test]
fn unknown_dut_fails_closed_for_domain_inheritance_and_auth() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut file = empty_duts();
    file.duts.push(dut("dut-real", "Real", None));
    let topo = DomainTopology::from_duts(&file);

    assert_eq!(topo.known_dut_domain("dut-ghost"), None);
    assert_eq!(topo.ancestors_of_dut("dut-ghost"), [] as [String; 0]);
    assert!(topo.visible_domain_ids_for_dut("dut-ghost").is_empty());

    let (mut f, _) =
        create_domain_image_upload_temp(root, ROOT_DOMAIN_ID, "root", ".upload-r.part").unwrap();
    std::io::Write::write_all(&mut f, b"root-img").unwrap();
    drop(f);
    commit_domain_image_upload_temp(
        root,
        ROOT_DOMAIN_ID,
        "root",
        ".upload-r.part",
        "fw.img",
        false,
    )
    .unwrap();

    let err = resolve_dut_or_inherited_image(
        root,
        "dut-ghost",
        "Ghost",
        &topo,
        "domain:root/image/fw.img",
    )
    .unwrap_err();
    assert!(matches!(err, ResolveImageError::DomainUnauthorized { .. }));

    let token = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings {
            enabled: true,
            listeners: vec![AgentListener {
                id: "listener-dut-ghost".into(),
                port: 8899,
                scope: EndpointScope::dut("dut-ghost"),
            }],
            agents: vec![AgentCredential {
                id: "cred-dut-ghost".into(),
                listener_id: Some("listener-dut-ghost".into()),
                scope: EndpointScope::dut("dut-ghost"),
                agent_name: "Ghost".into(),
                token: token.clone(),
                enabled: true,
                action_filter: None,
            }],
            ..Default::default()
        },
        topo,
    );
    let p = rt
        .authenticate_http(Some("listener-dut-ghost"), Some(&token))
        .unwrap();
    assert!(
        rt.authorize_domain(&p, ROOT_DOMAIN_ID, DutAction::Read)
            .is_err()
    );
}

#[test]
fn delete_domain_is_atomic_and_rejects_unicode_case_collisions() {
    let mut file = empty_duts();
    file.upsert_domain(DutDomain {
        id: "dom-cafe".into(),
        name: "Café".into(),
        parent_id: None,
        description: String::new(),
        allowed_actions: None,
    })
    .unwrap();
    assert!(matches!(
        file.upsert_domain(DutDomain {
            id: "dom-cafe-2".into(),
            name: "café".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: None,
        }),
        Err(DomainError::DuplicateName(_))
    ));

    // Whitespace-padded dut.domain_id must still block non-reparent delete without mutating `file`.
    file.duts.push(dut("dut-1", "Board1", Some(" dom-cafe ")));
    assert!(matches!(
        file.delete_domain("dom-cafe", false),
        Err(DomainError::DomainNotEmpty(_))
    ));
    assert_eq!(file.domains.len(), 1);
    assert_eq!(file.domains[0].id, "dom-cafe");
}

#[test]
fn domain_marker_rejects_oversized_and_root_takeover_and_prunes_hash_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Oversized marker must be rejected.
    let bad_dir = root.join("domains/Bad");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(bad_dir.join(DOMAIN_OWNER_MARKER), "x".repeat(300)).unwrap();
    let err = list_domain_images(root, "dom-bad", "Bad").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    // Root folder cannot be taken over by a custom domain.
    let root_dir = root.join("domains/root");
    std::fs::create_dir_all(&root_dir).unwrap();
    std::fs::write(root_dir.join(DOMAIN_OWNER_MARKER), ROOT_DOMAIN_ID).unwrap();
    let err = take_over_orphaned_domain_dir(root, "dom-hijack", "root", &[]).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

    // Deleting a domain image prunes its hash manifest entry.
    let (mut f, _) =
        create_domain_image_upload_temp(root, ROOT_DOMAIN_ID, "root", ".upload-h.part").unwrap();
    std::io::Write::write_all(&mut f, b"hash-me").unwrap();
    drop(f);
    commit_domain_image_upload_temp(
        root,
        ROOT_DOMAIN_ID,
        "root",
        ".upload-h.part",
        "hash.img",
        false,
    )
    .unwrap();
    duthub_core::domain_artifacts::record_domain_file_hash(
        root,
        ROOT_DOMAIN_ID,
        "root",
        "hash.img",
        "abc123",
        7,
        None,
    )
    .unwrap();
    delete_domain_image(root, ROOT_DOMAIN_ID, "root", "hash.img").unwrap();
    assert!(
        duthub_core::domain_artifacts::lookup_domain_file_hash(
            root,
            ROOT_DOMAIN_ID,
            "root",
            "hash.img",
            7,
            None
        )
        .is_none()
    );
}

#[test]
fn bare_image_resolution_propagates_permission_denied_instead_of_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let mut file = empty_duts();
    file.upsert_domain(DutDomain {
        id: "dom-a".into(),
        name: "LabA".into(),
        parent_id: None,
        description: String::new(),
        allowed_actions: None,
    })
    .unwrap();
    file.duts.push(dut("dut-1", "Board1", Some("dom-a")));
    let topo = DomainTopology::from_duts(&file);

    // Stage legitimate root image.
    let (mut f, _) =
        create_domain_image_upload_temp(root, ROOT_DOMAIN_ID, "root", ".upload-r.part").unwrap();
    std::io::Write::write_all(&mut f, b"root-ok").unwrap();
    drop(f);
    commit_domain_image_upload_temp(
        root,
        ROOT_DOMAIN_ID,
        "root",
        ".upload-r.part",
        "fw.img",
        false,
    )
    .unwrap();

    // Tamper intermediate domain ownership marker so opening LabA returns PermissionDenied.
    std::fs::create_dir_all(root.join("domains/LabA/image")).unwrap();
    std::fs::write(
        root.join("domains/LabA").join(DOMAIN_OWNER_MARKER),
        "dom-wrong",
    )
    .unwrap();
    std::fs::write(root.join("domains/LabA/image/fw.img"), b"tampered").unwrap();

    let err = resolve_dut_or_inherited_image(root, "dut-1", "Board1", &topo, "fw.img").unwrap_err();
    assert!(
        matches!(err, ResolveImageError::Io(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied),
        "must fail closed instead of falling back to root"
    );
}

#[test]
fn isolated_domain_is_sibling_excluded_from_root_and_revokes_leases() {
    use duthub_core::domain::ISOLATED_DOMAIN_ID;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let mut file = empty_duts();
    file.duts.push(dut("dut-managed", "Managed", None));
    file.duts
        .push(dut("dut-iso", "Iso", Some(ISOLATED_DOMAIN_ID)));

    // Built-in isolated domain cannot be modified, deleted, or used as a parent.
    assert!(matches!(
        file.upsert_domain(DutDomain {
            id: ISOLATED_DOMAIN_ID.into(),
            name: "Iso".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: None,
        }),
        Err(DomainError::CannotModifyIsolated)
    ));
    assert!(matches!(
        file.delete_domain(ISOLATED_DOMAIN_ID, true),
        Err(DomainError::CannotModifyIsolated)
    ));
    assert!(matches!(
        file.upsert_domain(DutDomain {
            id: "dom-child".into(),
            name: "Child".into(),
            parent_id: Some(ISOLATED_DOMAIN_ID.into()),
            description: String::new(),
            allowed_actions: None,
        }),
        Err(DomainError::CannotParentUnderIsolated)
    ));
    assert!(matches!(
        file.upsert_domain(DutDomain {
            id: "dom-res".into(),
            name: "Isolated".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: None,
        }),
        Err(DomainError::ReservedId(_))
    ));

    let topo = DomainTopology::from_duts(&file);
    assert!(topo.domain_contains_dut(ROOT_DOMAIN_ID, "dut-managed"));
    assert!(!topo.domain_contains_dut(ROOT_DOMAIN_ID, "dut-iso"));
    assert!(topo.domain_contains_dut(ISOLATED_DOMAIN_ID, "dut-iso"));
    assert!(topo.is_dut_isolated("dut-iso"));
    assert_eq!(topo.ancestors_of_dut("dut-iso"), [] as [String; 0]);
    assert_eq!(topo.effective_actions(ISOLATED_DOMAIN_ID), []);
    assert_eq!(topo.domain_folder_name(ISOLATED_DOMAIN_ID), None);

    // Stage a root shared image; isolated DUT must NOT inherit it.
    let (mut f, _) =
        create_domain_image_upload_temp(root, ROOT_DOMAIN_ID, "root", ".upload-r.part").unwrap();
    std::io::Write::write_all(&mut f, b"root-fw").unwrap();
    drop(f);
    commit_domain_image_upload_temp(
        root,
        ROOT_DOMAIN_ID,
        "root",
        ".upload-r.part",
        "fw.img",
        false,
    )
    .unwrap();
    assert!(matches!(
        resolve_dut_or_inherited_image(root, "dut-iso", "Iso", &topo, "domain:root/image/fw.img"),
        Err(ResolveImageError::DomainUnauthorized { .. })
    ));

    // Moving a DUT from root into isolated immediately revokes root's active lease.
    let root_tok = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings {
            enabled: true,
            agents: vec![AgentCredential {
                id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
                listener_id: None,
                scope: EndpointScope::root_domain(),
                agent_name: "Root".into(),
                token: root_tok.clone(),
                enabled: true,
                action_filter: None,
            }],
            ..Default::default()
        },
        topo,
    );
    let leases = ControlLeaseManager::new(Some(duthub_core::audit::AuditSink::memory()));
    leases.set_agent_access(rt.clone());
    leases.set_auth_enabled(true);
    let root_p = rt.authenticate_http(None, Some(&root_tok)).unwrap();
    rt.authorize(&root_p, "dut-managed", DutAction::Read)
        .unwrap();
    assert!(rt.authorize(&root_p, "dut-iso", DutAction::Read).is_err());

    let holder = LeaseHolder::Agent {
        agent_name: "Root".into(),
        credential_id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
    };
    let grant = leases.acquire("dut-managed", &holder, None).unwrap();

    file.assign_dut_domain("dut-managed", Some(ISOLATED_DOMAIN_ID))
        .unwrap();
    rt.update_topology(DomainTopology::from_duts(&file));
    leases.revoke_unauthorized_leases(|cred_id, dut_id| {
        rt.credential_can_access_dut(cred_id, dut_id)
    });
    assert!(
        rt.authorize(&root_p, "dut-managed", DutAction::Read)
            .is_err()
    );
    assert!(leases.renew("dut-managed", &grant.lease_id).is_err());
}
