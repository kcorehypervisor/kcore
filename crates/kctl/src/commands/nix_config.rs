//! `kctl` commands for operator-owned NixOS fragments (`kind: NixConfig`).

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::apply_summary::render_apply_summary;
use crate::client::{self, controller_proto as pb};
use crate::config::ConnectionInfo;
use crate::features::require_features;

pub const KIND: &str = "NixConfig";

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub name: String,
    pub spec_json: String,
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    kind: String,
    metadata: RawMetadata,
    #[serde(default)]
    spec: serde_yaml::Value,
}

#[derive(Debug, Deserialize)]
struct RawMetadata {
    name: String,
}

pub fn canonical_kind(kind: &str) -> Option<&'static str> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "nixconfig" | "nix-config" | "nix_config" => Some(KIND),
        _ => None,
    }
}

pub fn parse_document(text: &str) -> Result<Document> {
    let raw: RawManifest = serde_yaml::from_str(text).context("parsing NixConfig manifest YAML")?;
    if canonical_kind(&raw.kind).is_none() {
        bail!("manifest kind must be NixConfig, got {}", raw.kind);
    }
    let name = raw.metadata.name.trim().to_string();
    if name.is_empty() {
        bail!("NixConfig metadata.name is required");
    }
    let spec = if raw.spec.is_null() {
        serde_json::json!({})
    } else {
        serde_json::to_value(raw.spec).context("converting NixConfig spec to JSON")?
    };
    Ok(Document {
        name,
        spec_json: spec.to_string(),
    })
}

pub fn read_document(file: &str) -> Result<Document> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    parse_document(&text).with_context(|| format!("in {file}"))
}

pub async fn apply_from_file(info: &ConnectionInfo, file: &str) -> Result<()> {
    require_features(info, &[kcore_api::FEATURE_NIX_CONFIG]).await?;
    let doc = read_document(file)?;
    apply_document(info, doc).await
}

async fn apply_document(info: &ConnectionInfo, doc: Document) -> Result<()> {
    let label = format!("{} '{}'", KIND, doc.name);
    let mut client = client::controller_client(info).await?;
    let resp = client
        .apply_nix_config_spec(pb::ApplyNixConfigSpecRequest {
            name: doc.name,
            spec_json: doc.spec_json,
            secrets: vec![],
        })
        .await
        .context("apply_nix_config_spec rpc")?
        .into_inner();
    println!(
        "{}",
        render_apply_summary(resp.action, &resp.changed_fields, &label)
    );
    if !resp.message.is_empty() {
        println!("{}", resp.message);
    }
    Ok(())
}

pub async fn create(
    info: &ConnectionInfo,
    name: &str,
    file: &str,
    node_ids: &[String],
) -> Result<()> {
    let nix = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    require_features(info, &[kcore_api::FEATURE_NIX_CONFIG]).await?;
    apply_document(info, document_from_nix(name, nix, node_ids)?).await
}

fn document_from_nix(name: &str, nix: String, node_ids: &[String]) -> Result<Document> {
    let name = name.trim();
    if name.is_empty() {
        bail!("NixConfig name is required");
    }
    if node_ids.is_empty() {
        bail!("at least one --node NODE is required");
    }
    let spec_json = serde_json::json!({
        "selector": {
            "nodeIds": node_ids,
        },
        "nix": nix,
    })
    .to_string();
    Ok(Document {
        name: name.to_string(),
        spec_json,
    })
}

pub async fn plan_from_file(info: &ConnectionInfo, file: &str) -> Result<()> {
    require_features(info, &[kcore_api::FEATURE_NIX_CONFIG]).await?;
    let doc = read_document(file)?;
    let mut client = client::controller_client(info).await?;
    let resp = client
        .plan_nix_config_spec(pb::PlanNixConfigSpecRequest {
            name: doc.name.clone(),
            spec_json: doc.spec_json,
        })
        .await
        .context("plan_nix_config_spec rpc")?
        .into_inner();

    println!("Plan for NixConfig '{}'", doc.name);
    println!("  action:     {}", action_name(resp.action));
    println!("  generation: {}", resp.generation);
    if !resp.changed_fields.is_empty() {
        println!("  changed:    {}", resp.changed_fields.join(", "));
    }
    if !resp.refused_fields.is_empty() {
        println!("  refused:    {}", resp.refused_fields.join(", "));
    }
    if !resp.node_ids.is_empty() {
        println!("  nodes:      {}", resp.node_ids.join(", "));
    }
    if !resp.message.is_empty() {
        println!("  message:    {}", resp.message);
    }
    if !resp.ok {
        bail!("NixConfig plan was refused");
    }
    Ok(())
}

pub async fn get(info: &ConnectionInfo, name: &str) -> Result<()> {
    require_features(info, &[kcore_api::FEATURE_NIX_CONFIG]).await?;
    let mut client = client::controller_client(info).await?;
    let record = client
        .get_nix_config_spec(pb::GetNixConfigSpecRequest { name: name.into() })
        .await
        .context("get_nix_config_spec rpc")?
        .into_inner();
    print_record(&record, true);
    Ok(())
}

pub async fn list(info: &ConnectionInfo) -> Result<()> {
    require_features(info, &[kcore_api::FEATURE_NIX_CONFIG]).await?;
    let mut client = client::controller_client(info).await?;
    let resp = client
        .list_nix_config_specs(pb::ListNixConfigSpecsRequest {})
        .await
        .context("list_nix_config_specs rpc")?
        .into_inner();
    if resp.configs.is_empty() {
        println!("No NixConfig resources.");
        return Ok(());
    }
    for record in &resp.configs {
        print_record(record, false);
    }
    Ok(())
}

pub async fn delete(info: &ConnectionInfo, name: &str) -> Result<()> {
    require_features(info, &[kcore_api::FEATURE_NIX_CONFIG]).await?;
    let mut client = client::controller_client(info).await?;
    let resp = client
        .delete_nix_config_spec(pb::DeleteNixConfigSpecRequest { name: name.into() })
        .await
        .context("delete_nix_config_spec rpc")?
        .into_inner();
    if !resp.success {
        bail!("{}", resp.message);
    }
    println!("{}", resp.message);
    Ok(())
}

fn action_name(action: i32) -> &'static str {
    match pb::ApplyAction::try_from(action) {
        Ok(pb::ApplyAction::Created) => "create",
        Ok(pb::ApplyAction::Updated) => "update",
        Ok(pb::ApplyAction::Unchanged) => "unchanged",
        _ => "unknown",
    }
}

fn print_record(record: &pb::NixConfigSpecRecord, details: bool) {
    if !details {
        let phases = if record.nodes.is_empty() {
            "-".to_string()
        } else {
            record
                .nodes
                .iter()
                .map(|node| format!("{}={}", node.node_id, node.phase))
                .collect::<Vec<_>>()
                .join(",")
        };
        println!("{}\tgen={}\t{}", record.name, record.generation, phases);
        return;
    }

    println!("Name:       {}", record.name);
    println!("Generation: {}", record.generation);
    println!("SHA256:     {}", record.nix_sha256);
    if !record.operator.is_empty() {
        println!("Operator:   {}", record.operator);
    }
    if !record.secret_names.is_empty() {
        println!("Secrets:    {}", record.secret_names.join(", "));
    }
    println!("Spec:\n{}", pretty_json(&record.spec_json));
    if !record.nodes.is_empty() {
        println!("Nodes:");
        for node in &record.nodes {
            println!(
                "  {}  phase={}  observedGeneration={}{}",
                node.node_id,
                node.phase,
                node.observed_generation,
                if node.message.is_empty() {
                    String::new()
                } else {
                    format!("  {}", node.message)
                }
            );
        }
    }
}

fn pretty_json(raw: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix_config_manifest_builds_camel_case_spec_json() {
        let doc = parse_document(
            r#"
kind: NixConfig
metadata:
  name: chrony
spec:
  selector:
    nodeIds: [node-103]
  nix: |
    { ... }: { services.chrony.enable = true; }
"#,
        )
        .unwrap();
        let spec: serde_json::Value = serde_json::from_str(&doc.spec_json).unwrap();
        assert_eq!(doc.name, "chrony");
        assert_eq!(spec["selector"]["nodeIds"][0], "node-103");
        assert!(spec["nix"].as_str().unwrap().contains("services.chrony"));
    }

    #[test]
    fn create_builds_selector_node_ids() {
        let nodes = vec!["node-103".to_string(), "node-113".to_string()];
        let doc = document_from_nix(
            "chrony",
            "{ ... }: { services.chrony.enable = true; }".to_string(),
            &nodes,
        )
        .unwrap();
        let spec: serde_json::Value = serde_json::from_str(&doc.spec_json).unwrap();
        assert_eq!(spec["selector"]["nodeIds"][0], "node-103");
        assert_eq!(spec["selector"]["nodeIds"][1], "node-113");
    }

    #[test]
    fn shipped_nix_config_examples_parse() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/nix-config");
        let chrony = std::fs::read_to_string(format!("{dir}/chrony.yaml")).unwrap();
        assert_eq!(parse_document(&chrony).unwrap().name, "chrony");

        let consul = std::fs::read_to_string(format!("{dir}/consul.yaml")).unwrap();
        let docs = crate::commands::apply::split_documents(&consul).unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(parse_document(&docs[0]).unwrap().name, "consul-seed");
        assert_eq!(parse_document(&docs[1]).unwrap().name, "consul-join");
    }
}
