//! `kctl` commands for the MailServer resource.

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::apply_summary::render_apply_summary;
use crate::client::{self, controller_proto as pb};
use crate::config::ConnectionInfo;

pub const KIND: &str = "MailServer";

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub name: String,
    pub spec_json: String,
    /// Bytes read from `adminSecret` / `adminSecretFile` on the manifest.
    pub admin_secret: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct RawManifest {
    kind: String,
    metadata: RawMetadata,
    #[serde(default)]
    spec: serde_yaml::Value,
    #[serde(default, rename = "adminSecret")]
    admin_secret: Option<String>,
    #[serde(default, rename = "adminSecretFile")]
    admin_secret_file: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawMetadata {
    name: String,
}

pub fn canonical_kind(kind: &str) -> Option<&'static str> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "mailserver" | "mail-server" | "mail_server" => Some(KIND),
        _ => None,
    }
}

pub fn parse_document(text: &str) -> Result<Document> {
    let raw: RawManifest = serde_yaml::from_str(text).context("parsing manifest YAML")?;
    if canonical_kind(&raw.kind).is_none() {
        bail!("not a MailServer kind: {}", raw.kind);
    }
    let name = raw.metadata.name.trim().to_string();
    if name.is_empty() {
        bail!("metadata.name is required");
    }
    let mut spec = if raw.spec.is_null() {
        serde_json::json!({})
    } else {
        serde_json::to_value(&raw.spec).context("converting spec to JSON")?
    };
    // Never store secret material in spec_json.
    if let Some(obj) = spec.as_object_mut() {
        obj.remove("adminSecret");
        obj.remove("adminSecretFile");
        obj.remove("admin_secret");
        obj.remove("admin_secret_file");
    }
    let mut admin_secret = Vec::new();
    if let Some(path) = raw
        .admin_secret_file
        .as_ref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        admin_secret =
            std::fs::read(path).with_context(|| format!("reading adminSecretFile {path}"))?;
    } else if let Some(inline) = raw.admin_secret {
        admin_secret = inline.into_bytes();
    }
    Ok(Document {
        name,
        spec_json: spec.to_string(),
        admin_secret,
    })
}

pub fn read_document(file: &str) -> Result<Document> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    parse_document(&text).with_context(|| format!("in {file}"))
}

pub async fn apply_from_file(info: &ConnectionInfo, file: &str) -> Result<()> {
    let doc = read_document(file)?;
    let mut client = client::controller_client(info).await?;
    let label = format!("{} '{}'", KIND, doc.name);
    let r = client
        .create_mail_server(pb::CreateMailServerRequest {
            name: doc.name.clone(),
            spec_json: doc.spec_json,
            admin_secret: doc.admin_secret,
        })
        .await
        .context("create_mail_server rpc")?
        .into_inner();
    println!(
        "{}",
        render_apply_summary(r.action, &r.changed_fields, &label)
    );
    Ok(())
}

pub async fn plan(info: &ConnectionInfo, file: &str) -> Result<()> {
    let doc = read_document(file)?;
    let mut client = client::controller_client(info).await?;
    let resp = client
        .plan_mail(pb::PlanMailRequest {
            name: doc.name.clone(),
            spec_json: doc.spec_json,
        })
        .await
        .context("plan_mail rpc")?
        .into_inner();
    print!("{}", render_plan(&doc.name, &resp));
    if !resp.errors.is_empty() {
        bail!("plan has {} error(s)", resp.errors.len());
    }
    Ok(())
}

pub fn render_plan(name: &str, resp: &pb::PlanMailResponse) -> String {
    let mut out = format!("Plan for MailServer '{name}'\n");
    for e in &resp.errors {
        out.push_str(&format!("  error:   {e}\n"));
    }
    for w in &resp.warnings {
        out.push_str(&format!("  warning: {w}\n"));
    }
    let action = match pb::ApplyAction::try_from(resp.action) {
        Ok(pb::ApplyAction::Created) => "create",
        Ok(pb::ApplyAction::Updated) => "update",
        Ok(pb::ApplyAction::Unchanged) => "unchanged",
        _ => "unknown",
    };
    out.push_str(&format!("  action:  {action}\n"));
    if !resp.changed_fields.is_empty() {
        out.push_str(&format!("  changed: {}\n", resp.changed_fields.join(", ")));
    }
    out.push_str(&format!(
        "  admin secret set: {}\n",
        if resp.admin_secret_set { "yes" } else { "no" }
    ));
    if !resp.nix_fragment.is_empty() {
        out.push_str("\nNix fragment:\n");
        out.push_str(&resp.nix_fragment);
        if !resp.nix_fragment.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

pub async fn secret_set(info: &ConnectionInfo, name: &str, file: &str) -> Result<()> {
    let content = if file == "-" {
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("reading admin secret from stdin")?;
        buf
    } else {
        std::fs::read(file).with_context(|| format!("reading {file}"))?
    };
    if content.is_empty() {
        bail!("admin secret is empty");
    }
    let mut client = client::controller_client(info).await?;
    let resp = client
        .set_mail_admin_secret(pb::SetMailAdminSecretRequest {
            name: name.into(),
            content,
        })
        .await
        .context("set_mail_admin_secret rpc")?
        .into_inner();
    println!(
        "Wrote admin secret for MailServer '{}' on node {}",
        name, resp.node
    );
    Ok(())
}

pub async fn list(info: &ConnectionInfo) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .list_mail_servers(pb::ListMailServersRequest {})
        .await
        .context("list_mail_servers rpc")?
        .into_inner();
    if resp.servers.is_empty() {
        println!("No MailServer resources.");
        return Ok(());
    }
    for s in resp.servers {
        let status = s.status.unwrap_or_default();
        println!(
            "{}  gen={}  phase={}  secret={}  {}",
            s.name,
            s.generation,
            if status.phase.is_empty() {
                "unknown"
            } else {
                &status.phase
            },
            if status.admin_secret_set {
                "set"
            } else {
                "missing"
            },
            status.message
        );
    }
    Ok(())
}

pub async fn describe(info: &ConnectionInfo, name: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let s = client
        .get_mail_server(pb::GetMailServerRequest { name: name.into() })
        .await
        .context("get_mail_server rpc")?
        .into_inner()
        .server
        .context("empty response")?;
    let status = s.status.clone().unwrap_or_default();
    println!("Name:        {}", s.name);
    println!("Generation:  {}", s.generation);
    println!(
        "Phase:       {}",
        if status.phase.is_empty() {
            "unknown"
        } else {
            &status.phase
        }
    );
    if !status.message.is_empty() {
        println!("Message:     {}", status.message);
    }
    println!(
        "Admin secret: {}",
        if status.admin_secret_set {
            "set"
        } else {
            "missing"
        }
    );
    println!(
        "Stalwart:    {}",
        if status.stalwart_active {
            "active"
        } else {
            "inactive"
        }
    );
    println!(
        "nginx:       {}",
        if status.nginx_active {
            "active"
        } else {
            "inactive"
        }
    );
    if !status.last_push_error.is_empty() {
        println!("Last push:   {}", status.last_push_error);
    }
    println!("Spec:\n{}", pretty_json(&s.spec_json));
    Ok(())
}

pub async fn delete(info: &ConnectionInfo, name: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    client
        .delete_mail_server(pb::DeleteMailServerRequest { name: name.into() })
        .await
        .context("delete_mail_server rpc")?;
    println!("Deleted MailServer '{name}'");
    Ok(())
}

fn pretty_json(raw: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_kind_aliases() {
        assert_eq!(canonical_kind("MailServer"), Some(KIND));
        assert_eq!(canonical_kind("mail-server"), Some(KIND));
        assert_eq!(canonical_kind("mail_server"), Some(KIND));
        assert!(canonical_kind("IngressGateway").is_none());
    }

    #[test]
    fn parse_strips_secret_from_spec() {
        let doc = parse_document(
            r#"
kind: MailServer
metadata:
  name: mx
adminSecret: hunter2
spec:
  node: node-a
  hostname: mail.example.com
  acme:
    email: postmaster@example.com
"#,
        )
        .unwrap();
        assert_eq!(doc.name, "mx");
        assert_eq!(doc.admin_secret, b"hunter2");
        assert!(!doc.spec_json.contains("hunter2"));
        assert!(!doc.spec_json.contains("adminSecret"));
    }

    #[test]
    fn example_manifest_parses() {
        let text = include_str!("../../../../examples/mail/server.yaml");
        let doc = parse_document(text).unwrap();
        assert_eq!(doc.name, "mx");
        assert!(doc.admin_secret.is_empty());
        let v: serde_json::Value = serde_json::from_str(&doc.spec_json).unwrap();
        assert_eq!(v["node"], "node-a");
        assert_eq!(v["hostname"], "mail.example.com");
    }
}
