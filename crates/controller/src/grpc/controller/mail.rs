//! Handlers for the MailServer RPCs.
//!
//! A child of `controller.rs` so it can reach `ControllerService`'s private
//! state; the trait impl there only delegates here.

use tonic::{Request, Response, Status};
use tracing::warn;

use super::ControllerService;
use crate::auth::OperatorRole;
use crate::controller_proto as pb;
use crate::db::{MailServerRow, MailServerStatusRow};
use crate::grpc::helpers::parse_datetime_to_timestamp;
use crate::grpc::validation::validate_network_name;
use crate::mail_spec::{self, MailServerSpec};
use crate::nixgen::{self, MailNix};

fn internal<E: std::fmt::Display>(e: E) -> Status {
    Status::internal(e.to_string())
}

fn apply_action(existing: Option<&str>, new_json: &str) -> i32 {
    match existing {
        Some(old) if old == new_json => pb::ApplyAction::Unchanged as i32,
        Some(_) => pb::ApplyAction::Updated as i32,
        None => pb::ApplyAction::Created as i32,
    }
}

fn changed_fields(old: Option<&str>, new: &str) -> Vec<String> {
    let new: serde_json::Value = serde_json::from_str(new).unwrap_or_default();
    let Some(old) = old.and_then(|o| serde_json::from_str::<serde_json::Value>(o).ok()) else {
        return Vec::new();
    };
    let (Some(o), Some(n)) = (old.as_object(), new.as_object()) else {
        return Vec::new();
    };
    let mut keys: std::collections::BTreeSet<&String> = o.keys().collect();
    keys.extend(n.keys());
    keys.into_iter()
        .filter(|k| o.get(*k) != n.get(*k))
        .cloned()
        .collect()
}

pub(crate) fn mail_nix_from_spec(spec: &MailServerSpec) -> MailNix {
    MailNix {
        hostname: spec.hostname.clone(),
        extra_hostnames: spec.extra_hostnames.clone(),
        acme_email: spec.acme.email.clone(),
        acme_staging: spec.acme.staging,
        http_port: spec.http_port,
        manage_sieve: spec.manage_sieve,
    }
}

fn server_to_proto(row: &MailServerRow, status: Option<MailServerStatusRow>) -> pb::MailServer {
    let status = status.map(|s| pb::MailServerStatus {
        observed_generation: s.observed_generation,
        phase: s.phase,
        message: s.message,
        admin_secret_set: row.admin_secret_set,
        stalwart_active: s.stalwart_active,
        nginx_active: s.nginx_active,
        last_push_error: s.last_push_error,
    });
    pb::MailServer {
        name: row.name.clone(),
        generation: row.generation,
        spec_json: row.spec_json.clone(),
        status,
        created_at: parse_datetime_to_timestamp(&row.created_at),
        updated_at: parse_datetime_to_timestamp(&row.updated_at),
    }
}

fn canonical(spec: &MailServerSpec) -> Result<String, Status> {
    serde_json::to_string(spec).map_err(|e| Status::internal(format!("encode spec: {e}")))
}

fn required_name(name: &str) -> Result<String, Status> {
    validate_network_name(name)
}

impl ControllerService {
    /// Look up the MailServer for a node (by id or hostname), if any.
    pub(crate) fn mail_nix_for_node(&self, node_id: &str, hostname: &str) -> Option<MailNix> {
        let rows = self.db.list_mail_servers().ok()?;
        for row in rows {
            let Ok(spec) = mail_spec::parse_mail_server(&row.spec_json) else {
                continue;
            };
            if spec.node == node_id || spec.node == hostname {
                return Some(mail_nix_from_spec(&spec));
            }
        }
        None
    }

    async fn push_mail_node(&self, node_name: &str) -> Result<(), Status> {
        let nodes = self.db.list_nodes().map_err(internal)?;
        let node = nodes
            .iter()
            .find(|n| n.id == node_name || n.hostname == node_name)
            .ok_or_else(|| {
                Status::failed_precondition(format!("node {node_name} is not registered"))
            })?;
        self.push_config_to_node(node).await
    }

    async fn write_mail_secret_on_node(
        &self,
        node_name: &str,
        content: &[u8],
    ) -> Result<String, Status> {
        if content.is_empty() || content.len() > 16 * 1024 {
            return Err(Status::invalid_argument(
                "admin secret must be 1 byte to 16 KiB",
            ));
        }
        let nodes = self.db.list_nodes().map_err(internal)?;
        let node = nodes
            .iter()
            .find(|n| n.id == node_name || n.hostname == node_name)
            .ok_or_else(|| {
                Status::failed_precondition(format!("node {node_name} is not registered"))
            })?;
        let mut admin = self.ensure_admin_client_for_node(node).await?;
        let resp = admin
            .write_mail_admin_secret(crate::node_proto::WriteMailAdminSecretRequest {
                content: content.to_vec(),
            })
            .await
            .map_err(|e| {
                Status::unavailable(format!(
                    "writing the mail admin secret on {}: {}",
                    node.id,
                    e.message()
                ))
            })?
            .into_inner();
        Ok(if resp.path.is_empty() {
            node.id.clone()
        } else {
            node.id.clone()
        })
    }

    async fn refresh_mail_status_from_node(
        &self,
        name: &str,
        row: &MailServerRow,
    ) -> Option<MailServerStatusRow> {
        let Ok(spec) = mail_spec::parse_mail_server(&row.spec_json) else {
            return self.db.get_mail_server_status(name).ok().flatten();
        };
        let Ok(nodes) = self.db.list_nodes() else {
            return self.db.get_mail_server_status(name).ok().flatten();
        };
        let Some(node) = nodes
            .iter()
            .find(|n| n.id == spec.node || n.hostname == spec.node)
        else {
            return self.db.get_mail_server_status(name).ok().flatten();
        };
        let mut status = self
            .db
            .get_mail_server_status(name)
            .ok()
            .flatten()
            .unwrap_or_else(|| MailServerStatusRow {
                name: name.to_string(),
                ..Default::default()
            });
        match self.ensure_admin_client_for_node(node).await {
            Ok(mut admin) => match admin
                .get_mail_status(crate::node_proto::GetMailStatusRequest {})
                .await
            {
                Ok(resp) => {
                    let r = resp.into_inner();
                    status.stalwart_active = r.stalwart_active;
                    status.nginx_active = r.nginx_active;
                    if !row.admin_secret_set && r.admin_secret_present {
                        let _ = self.db.mark_mail_admin_secret_set(name);
                    }
                    if r.stalwart_active && r.nginx_active && row.admin_secret_set {
                        status.phase = "ready".into();
                        status.message = String::new();
                    } else if !row.admin_secret_set {
                        status.phase = "pending".into();
                        status.message = "admin secret not set".into();
                    } else {
                        status.phase = "degraded".into();
                        status.message = r.message;
                    }
                    status.observed_generation = row.generation;
                    let _ = self.db.upsert_mail_server_status(&status);
                }
                Err(e) => {
                    status.phase = "degraded".into();
                    status.message = format!("node unreachable: {}", e.message());
                    let _ = self.db.upsert_mail_server_status(&status);
                }
            },
            Err(e) => {
                status.phase = "degraded".into();
                status.message = format!("node unreachable: {e}");
                let _ = self.db.upsert_mail_server_status(&status);
            }
        }
        Some(status)
    }

    pub(super) async fn mail_plan(
        &self,
        request: Request<pb::PlanMailRequest>,
    ) -> Result<Response<pb::PlanMailResponse>, Status> {
        self.require_operator(&request, OperatorRole::ReadOnly)?;
        let req = request.into_inner();
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        let name = match required_name(&req.name) {
            Ok(n) => n,
            Err(e) => {
                return Ok(Response::new(pb::PlanMailResponse {
                    errors: vec![e.message().to_string()],
                    ..Default::default()
                }));
            }
        };
        let spec = match mail_spec::parse_mail_server(&req.spec_json)
            .and_then(|s| mail_spec::validate_mail_server(&s).map(|_| s))
        {
            Ok(s) => s,
            Err(e) => {
                return Ok(Response::new(pb::PlanMailResponse {
                    errors: vec![e],
                    ..Default::default()
                }));
            }
        };
        let nodes = self.db.list_nodes().map_err(internal)?;
        if !nodes
            .iter()
            .any(|n| n.id == spec.node || n.hostname == spec.node)
        {
            errors.push(format!("node {} is not registered", spec.node));
        }
        if let Some(other) = self
            .db
            .get_mail_server_by_node(&spec.node)
            .map_err(internal)?
        {
            if other.name != name {
                errors.push(format!(
                    "node {} already hosts MailServer '{}'",
                    spec.node, other.name
                ));
            }
        }
        let existing = self.db.get_mail_server(&name).map_err(internal)?;
        if let Some(row) = existing.as_ref() {
            if let Ok(old) = mail_spec::parse_mail_server(&row.spec_json) {
                if old.node != spec.node {
                    errors.push(
                        "node is immutable; delete the MailServer and create it again".into(),
                    );
                }
            }
        }
        let spec_json = canonical(&spec)?;
        let action = apply_action(existing.as_ref().map(|e| e.spec_json.as_str()), &spec_json);
        let changed = changed_fields(existing.as_ref().map(|e| e.spec_json.as_str()), &spec_json);
        let admin_secret_set = existing
            .as_ref()
            .map(|e| e.admin_secret_set)
            .unwrap_or(false);
        if !admin_secret_set {
            warnings.push(
                "admin secret is not set; create or kctl mail secret set before apply succeeds"
                    .into(),
            );
        }
        let nix_fragment =
            nixgen::render_mail_fragment(&mail_nix_from_spec(&spec)).unwrap_or_default();
        Ok(Response::new(pb::PlanMailResponse {
            action,
            changed_fields: changed,
            errors,
            warnings,
            nix_fragment,
            admin_secret_set,
        }))
    }

    pub(super) async fn mail_create(
        &self,
        request: Request<pb::CreateMailServerRequest>,
    ) -> Result<Response<pb::CreateMailServerResponse>, Status> {
        self.require_operator(&request, OperatorRole::ClusterAdmin)?;
        let actor = Self::audit_actor(&request);
        let req = request.into_inner();
        let name = required_name(&req.name)?;
        let spec =
            mail_spec::parse_mail_server(&req.spec_json).map_err(Status::invalid_argument)?;
        mail_spec::validate_mail_server(&spec).map_err(Status::invalid_argument)?;
        let spec_json = canonical(&spec)?;

        let nodes = self.db.list_nodes().map_err(internal)?;
        if !nodes
            .iter()
            .any(|n| n.id == spec.node || n.hostname == spec.node)
        {
            return Err(Status::failed_precondition(format!(
                "node {} is not registered",
                spec.node
            )));
        }
        if let Some(other) = self
            .db
            .get_mail_server_by_node(&spec.node)
            .map_err(internal)?
        {
            if other.name != name {
                return Err(Status::failed_precondition(format!(
                    "node {} already hosts MailServer '{}'",
                    spec.node, other.name
                )));
            }
        }

        let existing = self.db.get_mail_server(&name).map_err(internal)?;
        if let Some(row) = existing.as_ref() {
            let old = mail_spec::parse_mail_server(&row.spec_json).map_err(Status::internal)?;
            if old.node != spec.node {
                return Err(Status::failed_precondition(
                    "node is immutable; delete the MailServer and create it again",
                ));
            }
        }

        let mut admin_secret_set = existing
            .as_ref()
            .map(|e| e.admin_secret_set)
            .unwrap_or(false);
        if !req.admin_secret.is_empty() {
            self.write_mail_secret_on_node(&spec.node, &req.admin_secret)
                .await?;
            admin_secret_set = true;
        }

        let action = apply_action(existing.as_ref().map(|e| e.spec_json.as_str()), &spec_json);
        let changed = changed_fields(existing.as_ref().map(|e| e.spec_json.as_str()), &spec_json);
        let previous_node = existing
            .as_ref()
            .and_then(|e| mail_spec::parse_mail_server(&e.spec_json).ok())
            .map(|s| s.node);

        let generation =
            if action == pb::ApplyAction::Unchanged as i32 && req.admin_secret.is_empty() {
                existing.as_ref().map(|e| e.generation).unwrap_or(1)
            } else {
                existing.as_ref().map(|e| e.generation + 1).unwrap_or(1)
            };
        let row = MailServerRow {
            name: name.clone(),
            generation,
            spec_json,
            admin_secret_set,
            created_at: existing.map(|e| e.created_at).unwrap_or_default(),
            updated_at: String::new(),
        };
        self.db.upsert_mail_server(&row).map_err(internal)?;

        if !admin_secret_set {
            self.db
                .upsert_mail_server_status(&MailServerStatusRow {
                    name: name.clone(),
                    observed_generation: 0,
                    phase: "pending".into(),
                    message: "admin secret required".into(),
                    stalwart_active: false,
                    nginx_active: false,
                    last_push_error: String::new(),
                })
                .map_err(internal)?;
            self.record_audit(
                &actor,
                "CreateMailServer",
                &name,
                String::from("action=pending_secret"),
            );
            return Err(Status::failed_precondition(
                "MailServer was stored, but the admin secret is required before the node is rebuilt; pass admin_secret or run kctl mail secret set",
            ));
        }

        self.db
            .upsert_mail_server_status(&MailServerStatusRow {
                name: name.clone(),
                observed_generation: 0,
                phase: "applying".into(),
                message: String::new(),
                stalwart_active: false,
                nginx_active: false,
                last_push_error: String::new(),
            })
            .map_err(internal)?;

        match self.push_mail_node(&spec.node).await {
            Ok(()) => {
                let _ = self.db.upsert_mail_server_status(&MailServerStatusRow {
                    name: name.clone(),
                    observed_generation: generation,
                    phase: "pending".into(),
                    message: "Nix config pushed; waiting for units".into(),
                    stalwart_active: false,
                    nginx_active: false,
                    last_push_error: String::new(),
                });
            }
            Err(e) => {
                warn!(mail = %name, error = %e, "mail: pushing node configuration failed");
                let _ = self.db.upsert_mail_server_status(&MailServerStatusRow {
                    name: name.clone(),
                    observed_generation: 0,
                    phase: "failed".into(),
                    message: e.message().to_string(),
                    stalwart_active: false,
                    nginx_active: false,
                    last_push_error: e.message().to_string(),
                });
                return Err(e);
            }
        }
        if let Some(prev) = previous_node {
            if prev != spec.node {
                if let Err(e) = self.push_mail_node(&prev).await {
                    warn!(node = %prev, error = %e, "mail: clearing previous node failed");
                }
            }
        }
        let row = self
            .db
            .get_mail_server(&name)
            .map_err(internal)?
            .unwrap_or(row);

        self.record_audit(
            &actor,
            "CreateMailServer",
            &name,
            format!("action={action}"),
        );
        let status = self.refresh_mail_status_from_node(&name, &row).await;
        Ok(Response::new(pb::CreateMailServerResponse {
            success: true,
            server: Some(server_to_proto(&row, status)),
            action,
            changed_fields: changed,
        }))
    }

    pub(super) async fn mail_get(
        &self,
        request: Request<pb::GetMailServerRequest>,
    ) -> Result<Response<pb::GetMailServerResponse>, Status> {
        self.require_operator(&request, OperatorRole::ReadOnly)?;
        let name = request.into_inner().name.trim().to_string();
        let row = self
            .db
            .get_mail_server(&name)
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("MailServer '{name}' not found")))?;
        let status = self.refresh_mail_status_from_node(&name, &row).await;
        let row = self
            .db
            .get_mail_server(&name)
            .map_err(internal)?
            .unwrap_or(row);
        Ok(Response::new(pb::GetMailServerResponse {
            server: Some(server_to_proto(&row, status)),
        }))
    }

    pub(super) async fn mail_list(
        &self,
        request: Request<pb::ListMailServersRequest>,
    ) -> Result<Response<pb::ListMailServersResponse>, Status> {
        self.require_operator(&request, OperatorRole::ReadOnly)?;
        let mut out = Vec::new();
        for row in self.db.list_mail_servers().map_err(internal)? {
            let status = self
                .db
                .get_mail_server_status(&row.name)
                .map_err(internal)?;
            out.push(server_to_proto(&row, status));
        }
        Ok(Response::new(pb::ListMailServersResponse { servers: out }))
    }

    pub(super) async fn mail_delete(
        &self,
        request: Request<pb::DeleteMailServerRequest>,
    ) -> Result<Response<pb::DeleteMailServerResponse>, Status> {
        self.require_operator(&request, OperatorRole::ClusterAdmin)?;
        let actor = Self::audit_actor(&request);
        let name = request.into_inner().name.trim().to_string();
        let row = self
            .db
            .get_mail_server(&name)
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("MailServer '{name}' not found")))?;
        let node = mail_spec::parse_mail_server(&row.spec_json)
            .map(|s| s.node)
            .unwrap_or_default();
        self.db.delete_mail_server(&name).map_err(internal)?;
        if !node.is_empty() {
            if let Err(e) = self.push_mail_node(&node).await {
                warn!(node = %node, error = %e, "mail: pushing node after delete failed");
                return Err(Status::unavailable(format!(
                    "MailServer '{name}' was deleted from the database, but pushing the node failed: {e}"
                )));
            }
        }
        self.record_audit(&actor, "DeleteMailServer", &name, String::new());
        Ok(Response::new(pb::DeleteMailServerResponse {
            success: true,
        }))
    }

    pub(super) async fn mail_set_admin_secret(
        &self,
        request: Request<pb::SetMailAdminSecretRequest>,
    ) -> Result<Response<pb::SetMailAdminSecretResponse>, Status> {
        self.require_operator(&request, OperatorRole::ClusterAdmin)?;
        let actor = Self::audit_actor(&request);
        let req = request.into_inner();
        let name = req.name.trim().to_string();
        let row = self
            .db
            .get_mail_server(&name)
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("MailServer '{name}' not found")))?;
        let spec = mail_spec::parse_mail_server(&row.spec_json).map_err(Status::internal)?;
        let node = self
            .write_mail_secret_on_node(&spec.node, &req.content)
            .await?;
        self.db
            .mark_mail_admin_secret_set(&name)
            .map_err(internal)?;
        // Re-push so a first create that stored the row without rebuild (or a
        // secret rotation) still has the credential path and units up to date.
        if let Err(e) = self.push_mail_node(&spec.node).await {
            warn!(mail = %name, error = %e, "mail: push after secret set failed");
        }
        self.record_audit(&actor, "SetMailAdminSecret", &name, format!("node={node}"));
        Ok(Response::new(pb::SetMailAdminSecretResponse {
            success: true,
            node,
        }))
    }
}
