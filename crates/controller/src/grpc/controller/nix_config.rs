//! Handlers for kind: NixConfig RPCs.
//!
//! A child of `controller.rs` so it can reach `ControllerService`'s private
//! state; the trait impl there only delegates here.

use tonic::{Request, Response, Status};

use super::ControllerService;
use crate::auth::OperatorRole;
use crate::container_reconciler::SecretsKeyStore;
use crate::controller_proto as pb;
use crate::db::NixConfigRow;
use crate::nix_config::{
    self, canonicalize_spec_json, dependency_edges, find_dependency_cycle, nix_sha256, parse_spec,
    plan_against_stored, resolve_selector, PlanAction,
};

fn internal<E: std::fmt::Display>(e: E) -> Status {
    Status::internal(e.to_string())
}

fn validate_name(name: &str) -> Result<String, Status> {
    let name = name.trim();
    kcore_sanitize::validate_safe_segment(name)
        .map(|s| s.to_string())
        .map_err(|e| Status::invalid_argument(format!("invalid NixConfig name: {e:?}")))
}

fn record_to_proto(
    row: &NixConfigRow,
    nodes: Vec<pb::NixConfigNodeStatus>,
    secret_names: Vec<String>,
) -> pb::NixConfigSpecRecord {
    pb::NixConfigSpecRecord {
        name: row.name.clone(),
        generation: row.generation.max(0) as u64,
        spec_json: row.spec_json.clone(),
        operator: row.operator.clone(),
        nix_sha256: row.nix_sha256.clone(),
        nodes,
        secret_names,
    }
}

fn load_record(
    svc: &ControllerService,
    name: &str,
) -> Result<Option<pb::NixConfigSpecRecord>, Status> {
    let Some(row) = svc.db.get_nix_config(name).map_err(internal)? else {
        return Ok(None);
    };
    let nodes = svc
        .db
        .list_nix_config_nodes(name)
        .map_err(internal)?
        .into_iter()
        .map(|n| pb::NixConfigNodeStatus {
            node_id: n.node_id,
            observed_generation: n.observed_generation.max(0) as u64,
            phase: n.phase,
            message: n.message,
            sha256: n.sha256,
            toplevel: n.toplevel,
            outputs_json: n.outputs_json,
        })
        .collect();
    let secret_names = svc
        .db
        .list_nix_config_secrets(name)
        .map_err(internal)?
        .into_iter()
        .map(|s| s.file_name)
        .collect();
    Ok(Some(record_to_proto(&row, nodes, secret_names)))
}

fn check_dependency_cycle(
    svc: &ControllerService,
    name: &str,
    spec: &nix_config::NixConfigSpec,
) -> Result<(), Status> {
    let mut edges: Vec<(String, Vec<String>)> = svc
        .db
        .list_nix_configs()
        .map_err(internal)?
        .into_iter()
        .filter_map(|row| {
            if row.name == name {
                return None;
            }
            let Ok(s) = parse_spec(&row.spec_json) else {
                return None;
            };
            Some((row.name.clone(), dependency_edges(&row.name, &s)))
        })
        .collect();
    edges.push((name.to_string(), dependency_edges(name, spec)));
    if let Some(cycle) = find_dependency_cycle(&edges) {
        return Err(Status::invalid_argument(format!(
            "dependency cycle: {}",
            cycle.join(" -> ")
        )));
    }
    Ok(())
}

impl ControllerService {
    pub(crate) async fn nix_config_plan(
        &self,
        request: Request<pb::PlanNixConfigSpecRequest>,
    ) -> Result<Response<pb::PlanNixConfigSpecResponse>, Status> {
        self.require_operator(&request, OperatorRole::ReadOnly)?;
        let req = request.into_inner();
        let name = validate_name(&req.name)?;
        let spec = parse_spec(&req.spec_json).map_err(Status::invalid_argument)?;
        check_dependency_cycle(self, &name, &spec)?;
        let node_ids = resolve_selector(&self.db, &spec.selector).map_err(internal)?;
        let existing = self.db.get_nix_config(&name).map_err(internal)?;
        let plan = plan_against_stored(
            &name,
            &spec,
            existing.as_ref().map(|r| r.spec_json.as_str()),
            existing
                .as_ref()
                .map(|r| r.generation.max(0) as u64)
                .unwrap_or(0),
            node_ids,
        );
        Ok(Response::new(pb::PlanNixConfigSpecResponse {
            action: plan.action.as_proto(),
            generation: plan.generation,
            changed_fields: plan.changed_fields,
            refused_fields: plan.refused_fields,
            ok: plan.ok,
            message: plan.message,
            node_ids: plan.node_ids,
        }))
    }

    pub(crate) async fn nix_config_apply(
        &self,
        request: Request<pb::ApplyNixConfigSpecRequest>,
    ) -> Result<Response<pb::ApplyNixConfigSpecResponse>, Status> {
        self.require_operator(&request, OperatorRole::ClusterAdmin)?;
        let actor = Self::audit_actor(&request);
        let req = request.into_inner();
        let name = validate_name(&req.name)?;
        let mut spec = parse_spec(&req.spec_json).map_err(Status::invalid_argument)?;
        // Secret basenames from the request bodies win when present.
        if !req.secrets.is_empty() {
            spec.secret_files = req
                .secrets
                .iter()
                .map(|s| s.name.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            for file_name in &spec.secret_files {
                kcore_sanitize::validate_safe_segment(file_name).map_err(|e| {
                    Status::invalid_argument(format!("invalid secret file name {file_name}: {e:?}"))
                })?;
            }
        }
        check_dependency_cycle(self, &name, &spec)?;
        let node_ids = resolve_selector(&self.db, &spec.selector).map_err(internal)?;
        let existing = self.db.get_nix_config(&name).map_err(internal)?;
        let plan = plan_against_stored(
            &name,
            &spec,
            existing.as_ref().map(|r| r.spec_json.as_str()),
            existing
                .as_ref()
                .map(|r| r.generation.max(0) as u64)
                .unwrap_or(0),
            node_ids.clone(),
        );
        if !plan.ok {
            return Err(Status::invalid_argument(plan.message));
        }
        if plan.action == PlanAction::Unchanged && req.secrets.is_empty() {
            return Ok(Response::new(pb::ApplyNixConfigSpecResponse {
                action: plan.action.as_proto(),
                generation: plan.generation,
                changed_fields: vec![],
                message: plan.message,
            }));
        }

        let spec_json = canonicalize_spec_json(&spec).map_err(internal)?;
        let hash = nix_sha256(&spec.nix);
        let stored = self
            .db
            .upsert_nix_config(&name, &spec_json, &actor, &hash)
            .map_err(internal)?;
        self.db
            .replace_nix_config_nodes(&name, &node_ids)
            .map_err(internal)?;

        if !req.secrets.is_empty() {
            let key = SecretsKeyStore::default();
            let mut sealed = Vec::new();
            for secret in &req.secrets {
                let file_name = secret.name.trim();
                if file_name.is_empty() {
                    continue;
                }
                let ct = key
                    .encrypt_nix_config_secret(&name, file_name, &secret.content)
                    .map_err(Status::failed_precondition)?;
                sealed.push((file_name.to_string(), ct));
            }
            self.db
                .replace_nix_config_secrets(&name, &sealed)
                .map_err(internal)?;
        }

        Ok(Response::new(pb::ApplyNixConfigSpecResponse {
            action: if existing.is_some() {
                pb::ApplyAction::Updated as i32
            } else {
                pb::ApplyAction::Created as i32
            },
            generation: stored.generation.max(0) as u64,
            changed_fields: plan.changed_fields,
            message: format!(
                "NixConfig {name} generation {} stored for {} node(s)",
                stored.generation,
                node_ids.len()
            ),
        }))
    }

    pub(crate) async fn nix_config_get(
        &self,
        request: Request<pb::GetNixConfigSpecRequest>,
    ) -> Result<Response<pb::NixConfigSpecRecord>, Status> {
        self.require_operator(&request, OperatorRole::ReadOnly)?;
        let name = validate_name(&request.into_inner().name)?;
        let Some(record) = load_record(self, &name)? else {
            return Err(Status::not_found(format!("NixConfig '{name}' not found")));
        };
        Ok(Response::new(record))
    }

    pub(crate) async fn nix_config_list(
        &self,
        request: Request<pb::ListNixConfigSpecsRequest>,
    ) -> Result<Response<pb::ListNixConfigSpecsResponse>, Status> {
        self.require_operator(&request, OperatorRole::ReadOnly)?;
        let _ = request.into_inner();
        let mut configs = Vec::new();
        for row in self.db.list_nix_configs().map_err(internal)? {
            if let Some(record) = load_record(self, &row.name)? {
                configs.push(record);
            }
        }
        Ok(Response::new(pb::ListNixConfigSpecsResponse { configs }))
    }

    pub(crate) async fn nix_config_delete(
        &self,
        request: Request<pb::DeleteNixConfigSpecRequest>,
    ) -> Result<Response<pb::DeleteNixConfigSpecResponse>, Status> {
        self.require_operator(&request, OperatorRole::ClusterAdmin)?;
        let actor = Self::audit_actor(&request);
        let name = validate_name(&request.into_inner().name)?;
        if self.db.get_nix_config(&name).map_err(internal)?.is_none() {
            return Ok(Response::new(pb::DeleteNixConfigSpecResponse {
                success: false,
                message: format!("NixConfig '{name}' not found"),
            }));
        }
        let prev_nodes: Vec<String> = self
            .db
            .list_nix_config_nodes(&name)
            .map_err(internal)?
            .into_iter()
            .map(|n| n.node_id)
            .collect();
        if prev_nodes.is_empty() {
            let deleted = self.db.delete_nix_config(&name).map_err(internal)?;
            return Ok(Response::new(pb::DeleteNixConfigSpecResponse {
                success: deleted,
                message: format!("NixConfig '{name}' deleted"),
            }));
        }
        // Push an empty module to every previous node, then the reconciler
        // drops the row once every node has applied (operator starts with
        // "delete:").
        let empty = nix_config::NixConfigSpec {
            selector: nix_config::NixConfigSelector {
                node_ids: prev_nodes.clone(),
                ..Default::default()
            },
            nix: "{ ... }: { }".into(),
            ..Default::default()
        };
        let json = canonicalize_spec_json(&empty).map_err(internal)?;
        self.db
            .upsert_nix_config(
                &name,
                &json,
                &format!("delete:{actor}"),
                &nix_sha256(&empty.nix),
            )
            .map_err(internal)?;
        self.db
            .replace_nix_config_nodes(&name, &prev_nodes)
            .map_err(internal)?;
        self.db
            .replace_nix_config_secrets(&name, &[])
            .map_err(internal)?;
        Ok(Response::new(pb::DeleteNixConfigSpecResponse {
            success: true,
            message: format!(
                "NixConfig '{name}' scheduled for removal on {} node(s)",
                prev_nodes.len()
            ),
        }))
    }
}
