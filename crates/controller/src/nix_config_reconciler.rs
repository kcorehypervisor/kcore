//! Push NixConfig fragments to nodes and confirm them.
//!
//! Every tick, for each config whose nodes are behind generation, resolve
//! dependencies and parameters, then ApplyOperatorNix / ConfirmOperatorNix.
//! When the operator field starts with `delete:` and every node has applied,
//! the row is removed.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time;
use tonic::Request;
use tracing::{debug, info, warn};

use crate::container_reconciler::SecretsKeyStore;
use crate::db::{Database, NixConfigRow};
use crate::nix_config::{
    dependencies_ready, dependency_edges, parse_spec, resolve_params, rollout_batch, NodeFacts,
};
use crate::node_client::NodeClients;
use crate::node_proto;

const RECONCILE_TICK: Duration = Duration::from_secs(15);

pub fn spawn_nix_config_reconciler(db: Database, clients: NodeClients) {
    tokio::spawn(async move {
        let mut ticker = time::interval(RECONCILE_TICK);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if let Err(e) = reconcile_once(&db, &clients).await {
                warn!(error = %e, "nix config reconcile tick failed");
            }
        }
    });
}

async fn reconcile_once(db: &Database, clients: &NodeClients) -> Result<(), String> {
    // Drop finished deletions.
    for row in db.list_nix_configs().map_err(|e| e.to_string())? {
        if row.operator.starts_with("delete:") {
            let nodes = db
                .list_nix_config_nodes(&row.name)
                .map_err(|e| e.to_string())?;
            if !nodes.is_empty()
                && nodes
                    .iter()
                    .all(|n| n.phase == "applied" && n.observed_generation >= row.generation)
            {
                let _ = db.delete_nix_config(&row.name);
                info!(name = %row.name, "removed NixConfig after empty apply");
            }
        }
    }

    let pending = db
        .list_nix_configs_needing_reconcile()
        .map_err(|e| format!("list pending nix configs: {e}"))?;
    if pending.is_empty() {
        return Ok(());
    }
    debug!(count = pending.len(), "reconciling nix configs");
    for row in pending {
        if let Err(e) = reconcile_config(db, clients, &row).await {
            warn!(
                error = %e,
                name = %row.name,
                generation = row.generation,
                "nix config reconcile failed; will retry"
            );
        }
    }
    Ok(())
}

async fn reconcile_config(
    db: &Database,
    clients: &NodeClients,
    row: &NixConfigRow,
) -> Result<(), String> {
    let spec = parse_spec(&row.spec_json)?;
    let deps = dependency_edges(&row.name, &spec);
    let (ready, wait_msg) = dependencies_ready(&deps, db)?;
    let nodes = db
        .list_nix_config_nodes(&row.name)
        .map_err(|e| e.to_string())?;
    if !ready {
        for n in &nodes {
            if n.observed_generation < row.generation {
                let _ = db.set_nix_config_node_status(
                    &row.name,
                    &n.node_id,
                    n.observed_generation,
                    "waiting",
                    &wait_msg,
                    &n.sha256,
                    &n.toplevel,
                    &n.outputs_json,
                );
            }
        }
        return Ok(());
    }

    let status: Vec<(String, String)> = nodes
        .iter()
        .map(|n| (n.node_id.clone(), n.phase.clone()))
        .collect();
    let batch = match rollout_batch(&status, spec.rollout.max_parallel) {
        Ok(b) => b,
        Err(e) => {
            warn!(name = %row.name, error = %e, "nix config rollout stopped");
            return Ok(());
        }
    };
    if batch.is_empty() {
        return Ok(());
    }

    // Full desired set for a node: every NixConfig that selects it.
    // Per design the agent receives the full set in one ApplyOperatorNix.
    for node_id in batch {
        if let Err(e) = push_node(db, clients, &node_id).await {
            let _ =
                db.set_nix_config_node_status(&row.name, &node_id, 0, "failed", &e, "", "", "{}");
            return Err(e);
        }
    }
    Ok(())
}

/// Build and push the full fragment set for one node.
async fn push_node(db: &Database, clients: &NodeClients, node_id: &str) -> Result<(), String> {
    let node = db
        .get_node(node_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("node {node_id} not registered"))?;
    if node.address.trim().is_empty() {
        return Err(format!("node {node_id} has no address"));
    }

    let labels = db
        .get_node_labels(node_id)
        .map_err(|e| e.to_string())
        .unwrap_or_default();
    let self_facts = NodeFacts::from_node_row(&node, labels);

    // Collect every config that includes this node.
    let mut fragments = Vec::new();
    let mut generations: HashMap<String, i64> = HashMap::new();
    let mut max_generation: u64 = 0;
    for cfg in db.list_nix_configs().map_err(|e| e.to_string())? {
        let nodes = db
            .list_nix_config_nodes(&cfg.name)
            .map_err(|e| e.to_string())?;
        if !nodes.iter().any(|n| n.node_id == node_id) {
            continue;
        }
        // Skip delete empties until dependencies of others are done — include them.
        let spec = parse_spec(&cfg.spec_json)?;
        let deps = dependency_edges(&cfg.name, &spec);
        let (ready, _) = dependencies_ready(&deps, db)?;
        if !ready && !cfg.operator.starts_with("delete:") {
            continue;
        }
        // For delete markers with empty module, still include so the file goes away.
        let include_empty = cfg.operator.starts_with("delete:");
        if include_empty {
            // Empty fragment means omit the file from the set.
            generations.insert(cfg.name.clone(), cfg.generation);
            max_generation = max_generation.max(cfg.generation.max(0) as u64);
            let _ = db.set_nix_config_node_status(
                &cfg.name, node_id, 0, "building", "applying", "", "", "{}",
            );
            continue;
        }

        let lookup_node = |id: &str| -> Option<NodeFacts> {
            let n = db.get_node(id).ok().flatten()?;
            let labs = db.get_node_labels(id).ok().unwrap_or_default();
            let mut facts = NodeFacts::from_node_row(&n, labs);
            if let Ok(Some(spec_row)) = db.get_node_spec(id) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&spec_row.spec_json) {
                    if let Some(arr) = v.pointer("/network/interfaces").and_then(|x| x.as_array()) {
                        for iface in arr {
                            let name = iface.get("name").and_then(|x| x.as_str()).unwrap_or("");
                            let addrs = iface
                                .get("addresses")
                                .or_else(|| iface.get("cidrs"))
                                .and_then(|x| x.as_array())
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|c| c.as_str().map(str::to_string))
                                        .collect()
                                })
                                .unwrap_or_default();
                            if !name.is_empty() {
                                facts.interfaces.insert(name.to_string(), addrs);
                            }
                        }
                    }
                }
            }
            Some(facts)
        };
        let lookup_output = |name: &str, n: &str, output: &str| -> Option<String> {
            let row = db
                .list_nix_config_nodes(name)
                .ok()?
                .into_iter()
                .find(|r| r.node_id == n)?;
            let v: serde_json::Value = serde_json::from_str(&row.outputs_json).ok()?;
            v.get(output)?.as_str().map(str::to_string)
        };

        let params = resolve_params(&spec, &self_facts, &lookup_node, &lookup_output)?;
        let params_json = serde_json::to_string(&params).map_err(|e| e.to_string())?;

        let key = SecretsKeyStore::default();
        let mut secrets = Vec::new();
        for secret in db
            .list_nix_config_secrets(&cfg.name)
            .map_err(|e| e.to_string())?
        {
            let bytes = key
                .decrypt_nix_config_secret(&cfg.name, &secret.file_name, &secret.secret_ct)
                .map_err(|e| e.to_string())?;
            secrets.push(node_proto::OperatorNixSecretFile {
                path: format!("/etc/kcore/secrets/{}/{}", cfg.name, secret.file_name),
                mode: 0o400,
                content: bytes,
            });
        }

        fragments.push(node_proto::OperatorNixFragment {
            name: cfg.name.clone(),
            nix: spec.nix.clone(),
            params_json,
            secrets,
            ready_units: spec.ready.units.clone(),
            ready_tcp_ports: spec.ready.tcp.clone(),
            ready_timeout_seconds: if spec.ready.timeout_seconds > 0 {
                spec.ready.timeout_seconds
            } else {
                300
            },
        });
        generations.insert(cfg.name.clone(), cfg.generation);
        max_generation = max_generation.max(cfg.generation.max(0) as u64);
        let _ = db.set_nix_config_node_status(
            &cfg.name, node_id, 0, "building", "applying", "", "", "{}",
        );
    }

    clients
        .connect(&node.address)
        .await
        .map_err(|e| format!("connect {}: {e}", node.address))?;
    let mut admin = clients
        .get_admin(&node.address)
        .ok_or_else(|| format!("no admin client for {}", node.address))?;

    let apply = admin
        .apply_operator_nix(Request::new(node_proto::ApplyOperatorNixRequest {
            generation: max_generation,
            fragments,
        }))
        .await
        .map_err(|e| format!("ApplyOperatorNix: {e}"))?
        .into_inner();
    if !apply.accepted {
        return Err(format!("ApplyOperatorNix refused: {}", apply.message));
    }

    let confirm = admin
        .confirm_operator_nix(Request::new(node_proto::ConfirmOperatorNixRequest {
            generation: max_generation,
        }))
        .await
        .map_err(|e| format!("ConfirmOperatorNix: {e}"))?
        .into_inner();
    if !confirm.confirmed {
        return Err(format!("ConfirmOperatorNix refused: {}", confirm.message));
    }

    let status = admin
        .get_operator_nix_status(Request::new(node_proto::GetOperatorNixStatusRequest {}))
        .await
        .map_err(|e| format!("GetOperatorNixStatus: {e}"))?
        .into_inner();

    let by_name: HashMap<_, _> = status
        .fragments
        .into_iter()
        .map(|f| (f.name.clone(), f))
        .collect();

    for (name, generation) in generations {
        let frag = by_name.get(&name);
        let phase = if status.phase == "conflict" {
            "conflict"
        } else if status.ready || status.phase == "applied" {
            "applied"
        } else if status.phase == "failed" || status.phase == "reverted" {
            status.phase.as_str()
        } else {
            "building"
        };
        let _ = db.set_nix_config_node_status(
            &name,
            node_id,
            if phase == "applied" { generation } else { 0 },
            phase,
            &status.message,
            frag.map(|f| f.sha256.as_str()).unwrap_or(""),
            &status.toplevel,
            frag.map(|f| f.outputs_json.as_str()).unwrap_or("{}"),
        );
    }
    Ok(())
}
