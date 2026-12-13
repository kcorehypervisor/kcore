//! A CephCluster with `spec.external` is somebody else's Ceph. kcore does not
//! bootstrap mons or OSDs for it. The reconciler writes the client config to
//! every approved, ready node that is not an internal Ceph member (or the
//! nodes listed in `spec.external.clients`), then reads health through one of
//! them — or through croit's REST API when `provider=croit`.

use tonic::Request;

use crate::ceph_cluster_spec;
use crate::controller_proto::{CephClusterSpec, CephExternalCroitSpec, CephExternalSpec};
use crate::db::{CephClusterRow, CephClusterStatusRow, Database, NodeRow};
use crate::node_client::NodeClients;
use crate::node_proto;

/// Default cephx entity when the operator leaves `clientName` empty.
pub(crate) const DEFAULT_CLIENT: &str = "client.kcore";

fn is_croit(ext: &CephExternalSpec) -> bool {
    ext.provider.trim() == "croit" || ext.croit.is_some()
}

/// Normalise `client.foo` / `foo` to `client.foo`.
pub(crate) fn client_entity(ext: &CephExternalSpec) -> String {
    let raw = ext.client_name.trim();
    if raw.is_empty() {
        return DEFAULT_CLIENT.to_string();
    }
    if raw.starts_with("client.") {
        raw.to_string()
    } else {
        format!("client.{raw}")
    }
}

pub(crate) fn check_supported(ext: &CephExternalSpec) -> Result<(), String> {
    if ext.pool.trim().is_empty() {
        return Err("external: spec.external.pool is required".into());
    }
    let provider = ext.provider.trim();
    if !provider.is_empty() && provider != "generic" && provider != "croit" {
        return Err("external: provider must be generic or croit".into());
    }
    let write_managed = ext
        .croit
        .as_ref()
        .is_some_and(|c| c.access.trim() == "write");
    if ext.client_keyring.trim().is_empty() && !(is_croit(ext) && write_managed) {
        return Err(format!(
            "external: spec.external.clientKeyring must hold the [{}] keyring unless croit access is write",
            client_entity(ext)
        ));
    }
    Ok(())
}

/// Nodes that need the external client config: approved, ready, and not a
/// member of a Ceph cluster kcore runs itself. When `clients` is non-empty,
/// only those ids are considered.
pub(crate) fn client_nodes(db: &Database, ext: &CephExternalSpec) -> Result<Vec<NodeRow>, String> {
    let mut members = std::collections::HashSet::new();
    for cluster in db.list_ceph_clusters().map_err(|e| e.to_string())? {
        if let Ok(spec) = ceph_cluster_spec::spec_from_json(&cluster.spec_json) {
            members.extend(spec.nodes.into_iter().map(|n| n.node_id));
        }
    }
    Ok(db
        .list_nodes()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|n| n.approval_status == "approved" && n.status == "ready")
        .filter(|n| !members.contains(&n.id))
        .filter(|n| ext.clients.is_empty() || ext.clients.iter().any(|id| id == &n.id))
        .collect())
}

/// Whether `node_id` is eligible as a client of this external cluster.
pub(crate) fn node_is_client(ext: &CephExternalSpec, node_id: &str) -> bool {
    ext.clients.is_empty() || ext.clients.iter().any(|id| id == node_id)
}

pub(crate) fn status_message(
    ext: &CephExternalSpec,
    health: &str,
    clients: usize,
    missing: &[String],
    license: Option<&str>,
    fence_note: Option<&str>,
) -> String {
    let mut msg = format!(
        "external: VMs map pool {} as {} via mons {}; {health}; client config on {clients} node(s)",
        ext.pool.trim(),
        client_entity(ext),
        ext.mon_hosts.trim()
    );
    if !missing.is_empty() {
        msg.push_str(&format!("; missing on {}", missing.join(", ")));
    }
    if let Some(license) = license {
        msg.push_str(&format!("; {license}"));
    }
    if let Some(fence_note) = fence_note {
        msg.push_str(&format!("; {fence_note}"));
    }
    msg
}

pub(crate) fn phase_for(health: &str, missing: &[String]) -> &'static str {
    match crate::ceph_cluster_reconciler::phase_from_health(health) {
        "healthy" if missing.is_empty() => "healthy",
        "failed" => "failed",
        _ => "degraded",
    }
}

fn write_status(
    db: &Database,
    row: &CephClusterRow,
    phase: &str,
    message: String,
    raw: String,
) -> Result<(), String> {
    // Generation 0 keeps the cluster queued, so new nodes get the client
    // config and health keeps being read.
    db.upsert_ceph_cluster_status(&CephClusterStatusRow {
        name: row.name.clone(),
        observed_generation: 0,
        phase: phase.into(),
        health_message: message,
        ceph_status_json: raw,
        last_transition_at: String::new(),
    })
    .map_err(|e| e.to_string())
}

fn croit_spec(ext: &CephExternalSpec) -> Result<&CephExternalCroitSpec, String> {
    ext.croit
        .as_ref()
        .ok_or_else(|| "external: provider croit requires spec.external.croit".into())
}

async fn croit_client(ext: &CephExternalSpec) -> Result<kcore_croit::Client, String> {
    let config = croit_spec(ext)?;
    let token = tokio::fs::read_to_string(config.token_file.trim())
        .await
        .map_err(|e| {
            format!(
                "external: read croit token file {}: {e}",
                config.token_file.trim()
            )
        })?;
    let token = token.trim();
    if token.is_empty() {
        return Err("external: croit token file is empty".into());
    }
    kcore_croit::Client::new(config.api_url.trim(), token).map_err(|e| e.to_string())
}

fn persist_keyring(
    db: &Database,
    row: &CephClusterRow,
    spec: &CephClusterSpec,
    keyring: &str,
) -> Result<(), String> {
    let mut stored = spec.clone();
    let ext = stored
        .external
        .as_mut()
        .ok_or_else(|| "external: spec.external disappeared".to_string())?;
    ext.client_keyring = keyring.to_string();
    let mut updated = row.clone();
    updated.spec_json = ceph_cluster_spec::spec_to_json(&stored).map_err(|e| e.to_string())?;
    db.upsert_ceph_cluster(&updated).map_err(|e| e.to_string())
}

fn license_message(license: &kcore_croit::LicenseInfo) -> String {
    if license.active {
        format!("croit license active until {}", license.license.valid_until)
    } else if license.message.trim().is_empty() {
        "croit license inactive".into()
    } else {
        format!("croit license inactive ({})", license.message.trim())
    }
}

/// Probe whether the client key can list the OSD blocklist (needed for failover).
async fn probe_fence_caps(
    db: &Database,
    clients: &NodeClients,
    node_id: &str,
) -> Result<bool, String> {
    let mut admin = crate::ceph_cluster_reconciler::admin_for(db, clients, node_id).await?;
    match admin
        .probe_ceph_fence_caps(Request::new(node_proto::ProbeCephFenceCapsRequest {}))
        .await
    {
        Ok(resp) => Ok(resp.into_inner().blocklist_ok),
        Err(e) => Err(e.message().to_string()),
    }
}

pub(crate) async fn reconcile(
    db: &Database,
    clients: &NodeClients,
    row: &CephClusterRow,
    spec: &CephClusterSpec,
) -> Result<(), String> {
    let ext = ceph_cluster_spec::active_external(spec)
        .ok_or_else(|| "spec.external is not set".to_string())?;
    check_supported(ext)?;

    let entity = client_entity(ext);
    let pool = ext.pool.trim().to_string();
    let mut effective_ext = ext.clone();
    let mut croit_health = None;
    let mut croit_raw = None;
    let mut license = None;
    if is_croit(ext) {
        let client = croit_client(ext).await?;
        let status = client
            .cluster_status()
            .await
            .map_err(|e| format!("external: croit cluster status: {e}"))?;
        croit_health = Some(status.health().as_str().to_string());
        croit_raw = serde_json::to_string(&status).ok();
        license = Some(match client.license().await {
            Ok(info) => license_message(&info),
            Err(e) => format!("croit license unavailable ({e})"),
        });

        if effective_ext.client_keyring.trim().is_empty() {
            let config = croit_spec(ext)?;
            if config.access.trim() != "write" {
                return Err("external: croit read access requires clientKeyring".into());
            }
            let pools = client
                .list_pools()
                .await
                .map_err(|e| format!("external: list croit pools: {e}"))?;
            if !pools.iter().any(|p| p.name == pool) {
                let options = kcore_croit::CreatePoolOptions {
                    size: (spec.size > 0).then_some(spec.size),
                    min_size: (spec.min_size > 0).then_some(spec.min_size),
                    ..Default::default()
                };
                client
                    .create_pool(&pool, options)
                    .await
                    .map_err(|e| format!("external: create croit pool {pool}: {e}"))?;
                return write_status(
                    db,
                    row,
                    "pending",
                    format!(
                        "external: croit is creating pool {pool}; {}",
                        license.as_deref().unwrap_or("croit license unavailable")
                    ),
                    croit_raw.unwrap_or_default(),
                );
            }
            client
                .create_key(&entity, format!("kcore cluster {}", row.name), &pool, true)
                .await
                .map_err(|e| format!("external: create croit key {entity}: {e}"))?;
            let keyring = client
                .download_keyring(&entity)
                .await
                .map_err(|e| format!("external: download croit key {entity}: {e}"))?;
            persist_keyring(db, row, spec, &keyring)?;
            effective_ext.client_keyring = keyring;
            if effective_ext.client_name.trim().is_empty() {
                effective_ext.client_name = entity.clone();
            }
        }
    }

    let targets = client_nodes(db, &effective_ext)?;
    if targets.is_empty() {
        let mut message =
            "external: no approved ready node to carry the client config yet".to_string();
        if let Some(license) = license.as_deref() {
            message.push_str(&format!("; {license}"));
        }
        return write_status(db, row, "pending", message, croit_raw.unwrap_or_default());
    }

    let mut applied: Vec<String> = Vec::new();
    let mut missing: Vec<String> = effective_ext
        .clients
        .iter()
        .filter(|id| !targets.iter().any(|node| &node.id == *id))
        .map(|id| format!("{id} (not approved and ready)"))
        .collect();
    for node in &targets {
        if let Err(e) = ensure_client_tools(db, clients, spec, &node.id).await {
            missing.push(format!("{} (client tools: {e})", node.id));
            continue;
        }
        let result = match crate::ceph_cluster_reconciler::admin_for(db, clients, &node.id).await {
            Ok(mut admin) => admin
                .apply_ceph_client_config(Request::new(node_proto::ApplyCephClientConfigRequest {
                    mon_hosts: ext.mon_hosts.trim().to_string(),
                    client_name: entity.clone(),
                    keyring: effective_ext.client_keyring.clone(),
                    fsid: spec.fsid.trim().to_string(),
                    pool: pool.clone(),
                }))
                .await
                .map(|r| r.into_inner())
                .map_err(|e| e.message().to_string()),
            Err(e) => Err(e),
        };
        match result {
            Ok(resp) if resp.success => applied.push(node.id.clone()),
            Ok(resp) => missing.push(format!("{} ({})", node.id, resp.message)),
            Err(e) => missing.push(format!("{} ({e})", node.id)),
        }
    }
    let Some(probe) = applied.first() else {
        return Err(format!("external: {}", missing.join("; ")));
    };

    let fence_ok = probe_fence_caps(db, clients, probe).await.unwrap_or(false);
    let fence_note = if fence_ok {
        None
    } else {
        Some("failover fencing unproven with this key (automatic failover held off)")
    };

    if let Some(health) = croit_health {
        let phase = phase_for(&health, &missing);
        return write_status(
            db,
            row,
            phase,
            status_message(
                &effective_ext,
                &health,
                applied.len(),
                &missing,
                license.as_deref(),
                fence_note,
            ),
            croit_raw.unwrap_or_default(),
        );
    }

    let health = match crate::ceph_cluster_reconciler::admin_for(db, clients, probe).await {
        Ok(mut admin) => admin
            .get_ceph_health(Request::new(node_proto::GetCephHealthRequest {
                cluster_name: "ceph".into(),
            }))
            .await
            .map(|r| r.into_inner())
            .map_err(|e| e.message().to_string()),
        Err(e) => Err(e),
    };
    match health {
        Ok(h) => {
            let phase = phase_for(&h.health_status, &missing);
            write_status(
                db,
                row,
                phase,
                status_message(
                    &effective_ext,
                    &h.health_status,
                    applied.len(),
                    &missing,
                    None,
                    fence_note,
                ),
                h.raw_status,
            )
        }
        Err(e) => write_status(
            db,
            row,
            "failed",
            format!("external: health from {probe}: {e}"),
            String::new(),
        ),
    }
}

/// Install the Ceph client package and nbd module, the same tools a kcore
/// Ceph member gets, without starting a mon, mgr, or OSD.
async fn ensure_client_tools(
    db: &Database,
    clients: &NodeClients,
    spec: &CephClusterSpec,
    node_id: &str,
) -> Result<(), String> {
    let mut admin = crate::ceph_cluster_reconciler::admin_for(db, clients, node_id).await?;
    let applied = admin
        .apply_ceph_config(Request::new(node_proto::ApplyCephConfigRequest {
            ceph_nix: crate::ceph_cluster_reconciler::generate_external_client_nix(spec),
            rebuild: true,
            fsid: spec.fsid.clone(),
            mon: false,
            mgr: false,
            osd: false,
            daemon_id: String::new(),
            keyring: Vec::new(),
            mon_map: String::new(),
            public_addr: String::new(),
            cluster_addr: String::new(),
            allow_found: false,
        }))
        .await
        .map_err(|e| e.to_string())?
        .into_inner();
    if !applied.success {
        return Err(applied.message);
    }
    if !applied.apply_id.is_empty() {
        crate::ceph_cluster_reconciler::wait_for_nix_apply(&mut admin, &applied.apply_id).await?;
    }
    Ok(())
}

/// Remove client config from every node that carried it. Never touches the
/// remote Ceph cluster.
pub(crate) async fn clear_client_configs(
    db: &Database,
    clients: &NodeClients,
    spec: &CephClusterSpec,
) -> Vec<String> {
    let Some(ext) = ceph_cluster_spec::active_external(spec) else {
        return Vec::new();
    };
    let Ok(targets) = client_nodes(db, ext) else {
        return Vec::new();
    };
    let mut errors = Vec::new();
    for node in targets {
        let result = match crate::ceph_cluster_reconciler::admin_for(db, clients, &node.id).await {
            Ok(mut admin) => admin
                .clear_ceph_client_config(Request::new(node_proto::ClearCephClientConfigRequest {}))
                .await
                .map(|r| r.into_inner())
                .map_err(|e| e.message().to_string()),
            Err(e) => Err(e),
        };
        match result {
            Ok(resp) if resp.success => {}
            Ok(resp) => errors.push(format!("{}: {}", node.id, resp.message)),
            Err(e) => errors.push(format!("{}: {e}", node.id)),
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext(pool: &str, name: &str, keyring: &str) -> CephExternalSpec {
        CephExternalSpec {
            mon_hosts: "10.0.0.1:6789".into(),
            pool: pool.into(),
            client_keyring: keyring.into(),
            client_name: name.into(),
            mode: String::new(),
            provider: String::new(),
            ui_url: String::new(),
            clients: Vec::new(),
            croit: None,
        }
    }

    #[test]
    fn any_pool_and_client_entity_are_accepted() {
        let keyring = "[client.kcore]\nkey = AQB==\n";
        assert!(check_supported(&ext("kcore-vms", "", keyring)).is_ok());
        assert!(check_supported(&ext("rbd", "client.kcore", keyring)).is_ok());
        assert!(check_supported(&ext("vms", "kcore", keyring)).is_ok());
        assert!(check_supported(&ext("kcore-vms", "", " ")).is_err());
        assert_eq!(client_entity(&ext("p", "", "k")), "client.kcore");
        assert_eq!(client_entity(&ext("p", "admin", "k")), "client.admin");
        assert_eq!(client_entity(&ext("p", "client.foo", "k")), "client.foo");
    }

    #[test]
    fn healthy_needs_ok_health_and_every_node_configured() {
        assert_eq!(phase_for("HEALTH_OK", &[]), "healthy");
        assert_eq!(phase_for("HEALTH_OK", &["n2 (x)".into()]), "degraded");
        assert_eq!(phase_for("HEALTH_WARN", &[]), "degraded");
        assert_eq!(phase_for("HEALTH_ERR", &[]), "failed");
    }

    #[test]
    fn the_message_names_the_pool_entity_and_missing_nodes() {
        let e = ext("rbd", "client.kcore", "k");
        let msg = status_message(
            &e,
            "HEALTH_OK",
            2,
            &["n3 (down)".into()],
            Some("croit license active until tomorrow"),
            Some("failover fencing unproven"),
        );
        assert!(msg.contains("pool rbd"), "{msg}");
        assert!(msg.contains("client.kcore"), "{msg}");
        assert!(msg.contains("2 node(s)") && msg.contains("missing on n3 (down)"));
        assert!(msg.contains("license active"), "{msg}");
        assert!(msg.contains("failover fencing unproven"), "{msg}");
    }

    #[test]
    fn nodes_in_an_internal_cluster_get_no_client_config() {
        let db = Database::open(":memory:").unwrap();
        assert!(client_nodes(&db, &ext("kcore-vms", "", "k"))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn clients_list_filters_eligibility() {
        let mut e = ext("p", "", "k");
        e.clients = vec!["n1".into()];
        assert!(node_is_client(&e, "n1"));
        assert!(!node_is_client(&e, "n2"));
        e.clients.clear();
        assert!(node_is_client(&e, "n2"));
    }
}
