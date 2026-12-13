//! Node spec reconciler.
//!
//! Every tick, list every `node_specs` row whose `observed_generation` is
//! behind `generation` and whose `phase` is neither `refused` nor `reverted`.
//! For each row, push `NodeAdmin.ApplyNodeConfig` to the node's current
//! address, optionally wait for the node to re-register on a new management
//! address (up to 10 minutes), and then send `NodeAdmin.ConfirmNodeConfig`.

use std::time::{Duration, Instant};

use tokio::time;
use tonic::Request;
use tracing::{debug, info, warn};

use crate::db::{Database, NodeSpecRow};
use crate::node_client::NodeClients;
use crate::node_proto;

const RECONCILE_TICK: Duration = Duration::from_secs(15);
const ADDRESS_POLL_INTERVAL: Duration = Duration::from_secs(5);
const ADDRESS_SWITCH_TIMEOUT: Duration = Duration::from_secs(600);

/// Pure decision returned by [`next_action`] for a single `node_specs` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Nothing to do on this tick (already applied, refused, reverted, or node
    /// has no address).
    Skip,
    /// Apply config on the current node address and confirm immediately on the
    /// same address.
    ApplyAndConfirmOnCurrent,
    /// Apply config on the current node address, wait for the node to
    /// re-register with `new_host`, then confirm on the new address.
    ApplyAndWaitForNewAddress { new_host: String },
}

/// Extract the host/IP portion from a `host:port`, `[ipv6]:port`, or bare `host`
/// address string.
pub fn extract_host(addr: &str) -> &str {
    let trimmed = addr.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host;
        }
    }
    if let Some((host, port)) = trimmed.rsplit_once(':') {
        if !host.contains(':') && port.chars().all(|c| c.is_ascii_digit()) {
            return host;
        }
    }
    trimmed
}

/// Decide what the reconciler should do for a `node_specs` row given the node's
/// current registered address and the desired `management.address` from the spec.
pub fn next_action(
    spec_generation: i64,
    observed: i64,
    phase: &str,
    node_address: &str,
    spec_address: &str,
) -> Action {
    if observed >= spec_generation {
        return Action::Skip;
    }
    if phase == "refused" || phase == "reverted" {
        return Action::Skip;
    }
    let current_host = extract_host(node_address);
    if current_host.is_empty() {
        return Action::Skip;
    }
    let desired_host = extract_host(spec_address);
    if !desired_host.is_empty() && desired_host != current_host {
        Action::ApplyAndWaitForNewAddress {
            new_host: desired_host.to_string(),
        }
    } else {
        Action::ApplyAndConfirmOnCurrent
    }
}

/// Extract [`node_proto::NodeManagementConfig`] from canonical `spec_json`.
pub fn parse_management_config(
    spec_json: &str,
) -> Result<node_proto::NodeManagementConfig, String> {
    let root: serde_json::Value =
        serde_json::from_str(spec_json).map_err(|e| format!("parse spec_json: {e}"))?;

    let management_address = root
        .get("management")
        .and_then(|m| m.get("address"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let ssh = root.get("ssh");
    let ssh_listen_addresses = ssh
        .and_then(|s| s.get("listenAddresses"))
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let ssh_authorized_keys = ssh
        .and_then(|s| s.get("authorizedKeys"))
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let ssh_password_authentication = ssh
        .and_then(|s| s.get("passwordAuthentication"))
        .and_then(serde_json::Value::as_bool);

    let interfaces = root
        .get("network")
        .and_then(|n| n.get("interfaces"))
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|iface| {
                    let name = iface.get("name")?.as_str()?.to_string();
                    let cidrs = iface
                        .get("addresses")
                        .or_else(|| iface.get("cidrs"))
                        .and_then(serde_json::Value::as_array)
                        .map(|c| {
                            c.iter()
                                .filter_map(serde_json::Value::as_str)
                                .map(ToString::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(node_proto::InterfaceAddress { name, cidrs })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(node_proto::NodeManagementConfig {
        management_address,
        ssh_listen_addresses,
        ssh_authorized_keys,
        ssh_password_authentication,
        interfaces,
    })
}

/// Spawn the Node spec reconciler loop in the background.
pub fn spawn_node_spec_reconciler(db: Database, clients: NodeClients) {
    tokio::spawn(async move {
        let mut ticker = time::interval(RECONCILE_TICK);
        // Skip immediate first tick to avoid a thundering herd on startup.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            if let Err(e) = reconcile_once(&db, &clients).await {
                warn!(error = %e, "node spec reconcile tick failed");
            }
        }
    });
}

async fn reconcile_once(db: &Database, clients: &NodeClients) -> Result<(), String> {
    let pending: Vec<NodeSpecRow> = db
        .list_node_specs_needing_reconcile()
        .map_err(|e| format!("list pending node specs: {e}"))?;
    if pending.is_empty() {
        return Ok(());
    }
    debug!(count = pending.len(), "reconciling node specs");
    for row in pending {
        if let Err(e) = reconcile_row(db, clients, &row).await {
            warn!(
                error = %e,
                node_id = %row.node_id,
                generation = row.generation,
                "node spec reconcile row failed; will retry on next tick"
            );
        }
    }
    Ok(())
}

async fn reconcile_row(
    db: &Database,
    clients: &NodeClients,
    row: &NodeSpecRow,
) -> Result<(), String> {
    let Some(node) = db
        .get_node(&row.node_id)
        .map_err(|e| format!("lookup node {}: {e}", row.node_id))?
    else {
        debug!(node_id = %row.node_id, "node not registered yet; skipping");
        return Ok(());
    };

    let mgmt = parse_management_config(&row.spec_json)?;
    let action = next_action(
        row.generation,
        row.observed_generation,
        &row.phase,
        &node.address,
        &mgmt.management_address,
    );

    match action {
        Action::Skip => return Ok(()),
        Action::ApplyAndConfirmOnCurrent | Action::ApplyAndWaitForNewAddress { .. } => {}
    }

    let current_addr = node.address.clone();
    if clients.get_admin(&current_addr).is_none() {
        if let Err(e) = clients.connect(&current_addr).await {
            debug!(
                node_id = %row.node_id,
                address = %current_addr,
                error = %e,
                "node unreachable; will retry later"
            );
            return Ok(());
        }
    }
    let mut admin = match clients.get_admin(&current_addr) {
        Some(c) => c,
        None => return Ok(()),
    };

    let apply_req = node_proto::ApplyNodeConfigRequest {
        generation: row.generation.max(0) as u64,
        node_id: row.node_id.clone(),
        management: Some(mgmt),
    };
    let apply_resp = admin
        .apply_node_config(Request::new(apply_req))
        .await
        .map_err(|e| format!("apply_node_config on {current_addr}: {e}"))?
        .into_inner();

    if !apply_resp.accepted {
        let _ = db.set_node_spec_status(
            &row.node_id,
            row.observed_generation,
            "refused",
            &apply_resp.message,
        );
        return Ok(());
    }

    match action {
        Action::ApplyAndConfirmOnCurrent => {
            let confirm_resp = admin
                .confirm_node_config(Request::new(node_proto::ConfirmNodeConfigRequest {
                    generation: row.generation.max(0) as u64,
                }))
                .await
                .map_err(|e| format!("confirm_node_config on {current_addr}: {e}"))?
                .into_inner();

            if confirm_resp.confirmed {
                let _ = db.set_node_spec_status(
                    &row.node_id,
                    row.generation,
                    "applied",
                    &confirm_resp.message,
                );
                info!(
                    node_id = %row.node_id,
                    generation = row.generation,
                    "node spec applied and confirmed"
                );
            } else {
                let _ = db.set_node_spec_status(
                    &row.node_id,
                    row.observed_generation,
                    "reverted",
                    &confirm_resp.message,
                );
            }
        }
        Action::ApplyAndWaitForNewAddress { new_host } => {
            let deadline = Instant::now() + ADDRESS_SWITCH_TIMEOUT;
            let new_addr = loop {
                if Instant::now() >= deadline {
                    let msg = format!(
                        "timed out after {}s waiting for node {} to re-register on {new_host}",
                        ADDRESS_SWITCH_TIMEOUT.as_secs(),
                        row.node_id
                    );
                    warn!(node_id = %row.node_id, generation = row.generation, "{msg}");
                    let _ = db.set_node_spec_status(
                        &row.node_id,
                        row.observed_generation,
                        "reverted",
                        &msg,
                    );
                    return Ok(());
                }
                time::sleep(ADDRESS_POLL_INTERVAL).await;
                if let Ok(Some(updated_node)) = db.get_node(&row.node_id) {
                    if extract_host(&updated_node.address) == new_host {
                        break updated_node.address;
                    }
                }
            };

            if let Err(e) = clients.connect(&new_addr).await {
                let msg = format!("failed to connect to new address {new_addr}: {e}");
                warn!(node_id = %row.node_id, generation = row.generation, "{msg}");
                let _ = db.set_node_spec_status(
                    &row.node_id,
                    row.observed_generation,
                    "reverted",
                    &msg,
                );
                return Ok(());
            }
            let Some(mut new_admin) = clients.get_admin(&new_addr) else {
                let msg = format!("no admin client for new address {new_addr}");
                let _ = db.set_node_spec_status(
                    &row.node_id,
                    row.observed_generation,
                    "reverted",
                    &msg,
                );
                return Ok(());
            };

            match new_admin
                .confirm_node_config(Request::new(node_proto::ConfirmNodeConfigRequest {
                    generation: row.generation.max(0) as u64,
                }))
                .await
            {
                Ok(resp) if resp.get_ref().confirmed => {
                    let _ = db.set_node_spec_status(
                        &row.node_id,
                        row.generation,
                        "applied",
                        &resp.into_inner().message,
                    );
                    info!(
                        node_id = %row.node_id,
                        generation = row.generation,
                        new_address = %new_addr,
                        "node spec applied and confirmed on new address"
                    );
                }
                Ok(resp) => {
                    let _ = db.set_node_spec_status(
                        &row.node_id,
                        row.observed_generation,
                        "reverted",
                        &resp.into_inner().message,
                    );
                }
                Err(e) => {
                    let msg = format!("confirm_node_config on {new_addr} failed: {e}");
                    let _ = db.set_node_spec_status(
                        &row.node_id,
                        row.observed_generation,
                        "reverted",
                        &msg,
                    );
                }
            }
        }
        Action::Skip => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_action_skips_when_up_to_date_or_terminal() {
        assert_eq!(
            next_action(2, 2, "applied", "10.0.0.1:9091", "10.0.0.1"),
            Action::Skip
        );
        assert_eq!(
            next_action(2, 1, "refused", "10.0.0.1:9091", "10.0.0.2"),
            Action::Skip
        );
        assert_eq!(
            next_action(2, 1, "reverted", "10.0.0.1:9091", "10.0.0.2"),
            Action::Skip
        );
        assert_eq!(next_action(2, 1, "pending", "", "10.0.0.2"), Action::Skip);
    }

    #[test]
    fn next_action_confirms_on_current_when_address_unchanged_or_empty() {
        assert_eq!(
            next_action(2, 1, "pending", "203.0.113.10:9091", "203.0.113.10"),
            Action::ApplyAndConfirmOnCurrent
        );
        assert_eq!(
            next_action(2, 1, "pending", "203.0.113.10:9091", ""),
            Action::ApplyAndConfirmOnCurrent
        );
    }

    #[test]
    fn next_action_waits_for_new_address_when_management_address_differs() {
        assert_eq!(
            next_action(2, 1, "pending", "203.0.113.10:9091", "198.51.100.2"),
            Action::ApplyAndWaitForNewAddress {
                new_host: "198.51.100.2".to_string()
            }
        );
    }

    #[test]
    fn parse_management_config_maps_spec_fields() {
        let json = serde_json::json!({
            "management": { "address": "198.51.100.2" },
            "ssh": {
                "listenAddresses": ["203.0.113.10", "198.51.100.2"],
                "authorizedKeys": ["ssh-ed25519 AAAA admin@laptop"],
                "passwordAuthentication": false
            },
            "network": {
                "interfaces": [
                    { "name": "enp2s0f1np1", "addresses": ["198.51.100.2/24"] }
                ]
            }
        })
        .to_string();
        let cfg = parse_management_config(&json).unwrap();
        assert_eq!(cfg.management_address, "198.51.100.2");
        assert_eq!(
            cfg.ssh_listen_addresses,
            vec!["203.0.113.10", "198.51.100.2"]
        );
        assert_eq!(
            cfg.ssh_authorized_keys,
            vec!["ssh-ed25519 AAAA admin@laptop"]
        );
        assert_eq!(cfg.ssh_password_authentication, Some(false));
        assert_eq!(cfg.interfaces.len(), 1);
        assert_eq!(cfg.interfaces[0].name, "enp2s0f1np1");
        assert_eq!(cfg.interfaces[0].cidrs, vec!["198.51.100.2/24"]);
    }
}
