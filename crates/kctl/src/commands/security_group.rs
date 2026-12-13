use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::client::{self, controller_proto};
use crate::config::ConnectionInfo;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityGroupManifest {
    kind: String,
    metadata: ManifestMetadata,
    #[serde(default)]
    spec: SecurityGroupSpec,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestMetadata {
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityGroupSpec {
    #[serde(default)]
    description: String,
    #[serde(default)]
    rules: Vec<SecurityGroupRuleManifest>,
    #[serde(default)]
    chains: Vec<SecurityGroupChainManifest>,
    #[serde(default)]
    attachments: Vec<SecurityGroupAttachmentManifest>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityGroupRuleManifest {
    #[serde(default)]
    id: String,
    #[serde(default = "default_protocol")]
    protocol: String,
    #[serde(default)]
    host_port: i32,
    #[serde(default)]
    target_port: i32,
    #[serde(default)]
    source_cidr: String,
    #[serde(default)]
    target_vm: String,
    #[serde(default)]
    enable_dnat: bool,
    #[serde(default)]
    chain: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    jump: String,
    #[serde(default)]
    iif: String,
    #[serde(default)]
    host_port_end: i32,
}

fn default_protocol() -> String {
    "tcp".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityGroupChainManifest {
    name: String,
    #[serde(default)]
    hook: String,
    #[serde(default)]
    policy: String,
    #[serde(default)]
    priority: i32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityGroupAttachmentManifest {
    kind: String,
    target: String,
    #[serde(default)]
    node: String,
    #[serde(default)]
    interface: String,
    #[serde(default)]
    allow_lockout: bool,
}

pub async fn create_from_file(info: &ConnectionInfo, file: &str) -> Result<()> {
    let manifest = parse_manifest(file)?;
    // `create -f` is declarative: reconcile the security group AND its
    // attachments. Use `replace = true` so attachments removed from the
    // manifest are detached on re-apply (matches the docs' idempotency
    // claims and `kubectl apply` semantics).
    apply_manifest(info, &manifest, true).await
}

pub async fn apply_from_file(info: &ConnectionInfo, file: &str) -> Result<()> {
    let manifest = parse_manifest(file)?;
    apply_manifest(info, &manifest, true).await
}

async fn apply_manifest(
    info: &ConnectionInfo,
    manifest: &SecurityGroupManifest,
    replace_attachments: bool,
) -> Result<()> {
    let resp = create_from_manifest(info, manifest).await?;
    let attachment_changes =
        apply_manifest_attachments(info, manifest, replace_attachments).await?;

    // Merge the SG-level apply action with attachment reconcile results so
    // the rendered summary tells the truth even when attachments were the
    // only thing that changed.
    let sg_action = controller_proto::ApplyAction::try_from(resp.action).unwrap_or_default();
    let mut changed_fields = resp.changed_fields.clone();
    if attachment_changes.attached > 0 || attachment_changes.detached > 0 {
        changed_fields.push(format!(
            "attachments(+{},-{})",
            attachment_changes.attached, attachment_changes.detached
        ));
    }
    let combined_action = if matches!(sg_action, controller_proto::ApplyAction::Unchanged)
        && (attachment_changes.attached > 0 || attachment_changes.detached > 0)
    {
        controller_proto::ApplyAction::Updated as i32
    } else if matches!(sg_action, controller_proto::ApplyAction::Created) {
        controller_proto::ApplyAction::Created as i32
    } else if !changed_fields.is_empty() {
        controller_proto::ApplyAction::Updated as i32
    } else {
        resp.action
    };

    let label = format!("security group '{}'", manifest.metadata.name);
    println!(
        "{}",
        crate::apply_summary::render_apply_summary(combined_action, &changed_fields, &label)
    );
    Ok(())
}

/// Counts of attachment changes performed during reconcile.
#[derive(Debug, Default, Clone, Copy)]
struct AttachmentChanges {
    attached: usize,
    detached: usize,
}

pub async fn list(info: &ConnectionInfo) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .list_security_groups(controller_proto::ListSecurityGroupsRequest {})
        .await?
        .into_inner();
    if resp.security_groups.is_empty() {
        println!("No security groups found");
        return Ok(());
    }
    println!("{:<24}  {:>5}  {:<40}", "NAME", "RULES", "DESCRIPTION");
    for sg in resp.security_groups {
        println!(
            "{:<24}  {:>5}  {:<40}",
            sg.name,
            sg.rules.len(),
            sg.description
        );
    }
    Ok(())
}

pub async fn get(info: &ConnectionInfo, name: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .get_security_group(controller_proto::GetSecurityGroupRequest {
            name: name.to_string(),
        })
        .await?
        .into_inner();
    let sg = resp.security_group.context("security group not found")?;
    println!("Name:        {}", sg.name);
    println!("Description: {}", sg.description);
    println!("Chains:");
    if sg.chains.is_empty() {
        println!("  (none)");
    } else {
        for c in &sg.chains {
            println!(
                "  - {} hook={} policy={} priority={}",
                c.name, c.hook, c.policy, c.priority
            );
        }
    }
    println!("Rules:");
    if sg.rules.is_empty() {
        println!("  (none)");
    } else {
        for r in sg.rules {
            let ports = if r.host_port_end > 0 && r.host_port_end != r.host_port {
                format!("{}-{}", r.host_port, r.host_port_end)
            } else {
                r.host_port.to_string()
            };
            println!(
                "  - {} {}:{} action={}{}{}{}{}",
                r.protocol,
                if r.source_cidr.is_empty() {
                    "0.0.0.0/0"
                } else {
                    &r.source_cidr
                },
                ports,
                if r.action.is_empty() {
                    "accept"
                } else {
                    &r.action
                },
                if r.chain.is_empty() {
                    String::new()
                } else {
                    format!(" chain={}", r.chain)
                },
                if r.jump.is_empty() {
                    String::new()
                } else {
                    format!(" jump={}", r.jump)
                },
                if r.enable_dnat { " dnat" } else { "" },
                if r.target_vm.is_empty() {
                    String::new()
                } else {
                    format!(" target_vm={}", r.target_vm)
                }
            );
        }
    }
    println!("Attachments:");
    if resp.attachments.is_empty() {
        println!("  (none)");
    } else {
        for a in resp.attachments {
            let kind = controller_proto::SecurityGroupTargetKind::try_from(a.target_kind)
                .unwrap_or(controller_proto::SecurityGroupTargetKind::Unspecified);
            match kind {
                controller_proto::SecurityGroupTargetKind::Vm => {
                    println!("  - vm: {}", a.target_id);
                }
                controller_proto::SecurityGroupTargetKind::Network => {
                    println!("  - network: {} (node: {})", a.target_id, a.target_node);
                }
                controller_proto::SecurityGroupTargetKind::Node => {
                    println!(
                        "  - node: {} (interface: {}, allow_lockout: {})",
                        a.target_id,
                        if a.interface.is_empty() {
                            "br0"
                        } else {
                            &a.interface
                        },
                        a.allow_lockout
                    );
                }
                controller_proto::SecurityGroupTargetKind::Unspecified => {
                    println!("  - unknown: {}", a.target_id);
                }
            }
        }
    }
    Ok(())
}

pub async fn delete(info: &ConnectionInfo, name: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    client
        .delete_security_group(controller_proto::DeleteSecurityGroupRequest {
            name: name.to_string(),
        })
        .await?;
    println!("Deleted security group '{name}'");
    Ok(())
}

pub async fn attach(
    info: &ConnectionInfo,
    name: &str,
    kind: &str,
    target: &str,
    target_node: Option<&str>,
    interface: Option<&str>,
    allow_lockout: bool,
) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    client
        .attach_security_group(controller_proto::AttachSecurityGroupRequest {
            security_group: name.to_string(),
            target_kind: target_kind(kind)? as i32,
            target_id: target.to_string(),
            target_node: target_node.unwrap_or_default().to_string(),
            interface: interface.unwrap_or_default().to_string(),
            allow_lockout,
        })
        .await?;
    println!("Attached security group '{name}' to {kind} '{target}'");
    Ok(())
}

pub async fn detach(
    info: &ConnectionInfo,
    name: &str,
    kind: &str,
    target: &str,
    target_node: Option<&str>,
) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    client
        .detach_security_group(controller_proto::DetachSecurityGroupRequest {
            security_group: name.to_string(),
            target_kind: target_kind(kind)? as i32,
            target_id: target.to_string(),
            target_node: target_node.unwrap_or_default().to_string(),
        })
        .await?;
    println!("Detached security group '{name}' from {kind} '{target}'");
    Ok(())
}

fn parse_manifest(path: &str) -> Result<SecurityGroupManifest> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("reading security group manifest: {path}"))?;
    let manifest: SecurityGroupManifest = serde_yaml::from_str(&content)
        .with_context(|| format!("parsing security group manifest YAML: {path}"))?;
    if manifest.kind != "SecurityGroup" {
        bail!(
            "manifest kind must be SecurityGroup, found '{}'",
            manifest.kind
        );
    }
    if manifest.metadata.name.trim().is_empty() {
        bail!("metadata.name is required");
    }
    Ok(manifest)
}

async fn create_from_manifest(
    info: &ConnectionInfo,
    manifest: &SecurityGroupManifest,
) -> Result<controller_proto::CreateSecurityGroupResponse> {
    let mut client = client::controller_client(info).await?;
    let rules = manifest
        .spec
        .rules
        .iter()
        .map(|r| controller_proto::SecurityGroupRule {
            id: r.id.clone(),
            protocol: r.protocol.clone(),
            host_port: r.host_port,
            target_port: r.target_port,
            source_cidr: r.source_cidr.clone(),
            target_vm: r.target_vm.clone(),
            enable_dnat: r.enable_dnat,
            chain: r.chain.clone(),
            action: r.action.clone(),
            jump: r.jump.clone(),
            iif: r.iif.clone(),
            host_port_end: r.host_port_end,
        })
        .collect();
    let chains = manifest
        .spec
        .chains
        .iter()
        .map(|c| controller_proto::SecurityGroupChain {
            name: c.name.clone(),
            hook: c.hook.clone(),
            policy: c.policy.clone(),
            priority: c.priority,
        })
        .collect();
    let resp = client
        .create_security_group(controller_proto::CreateSecurityGroupRequest {
            security_group: Some(controller_proto::SecurityGroup {
                name: manifest.metadata.name.clone(),
                description: manifest.spec.description.clone(),
                rules,
                created_at: None,
                chains,
            }),
        })
        .await?
        .into_inner();
    Ok(resp)
}

async fn apply_manifest_attachments(
    info: &ConnectionInfo,
    manifest: &SecurityGroupManifest,
    replace: bool,
) -> Result<AttachmentChanges> {
    let mut client = client::controller_client(info).await?;
    let current = client
        .get_security_group(controller_proto::GetSecurityGroupRequest {
            name: manifest.metadata.name.clone(),
        })
        .await?
        .into_inner()
        .attachments;

    let desired: Vec<(
        controller_proto::SecurityGroupTargetKind,
        String,
        String,
        String,
        bool,
    )> = manifest
        .spec
        .attachments
        .iter()
        .map(|a| {
            Ok((
                target_kind(&a.kind)?,
                a.target.trim().to_string(),
                a.node.trim().to_string(),
                a.interface.trim().to_string(),
                a.allow_lockout,
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut changes = AttachmentChanges::default();

    for (kind, target, node, interface, allow_lockout) in &desired {
        let already_attached = current.iter().any(|att| {
            controller_proto::SecurityGroupTargetKind::try_from(att.target_kind)
                .map(|k| k == *kind)
                .unwrap_or(false)
                && att.target_id == *target
                && att.target_node == *node
                && att.interface == *interface
                && att.allow_lockout == *allow_lockout
        });
        client
            .attach_security_group(controller_proto::AttachSecurityGroupRequest {
                security_group: manifest.metadata.name.clone(),
                target_kind: *kind as i32,
                target_id: target.clone(),
                target_node: node.clone(),
                interface: interface.clone(),
                allow_lockout: *allow_lockout,
            })
            .await?;
        if !already_attached {
            changes.attached += 1;
        }
    }

    if replace {
        for att in current {
            let kind = controller_proto::SecurityGroupTargetKind::try_from(att.target_kind)
                .unwrap_or(controller_proto::SecurityGroupTargetKind::Unspecified);
            let exists = desired.iter().any(|(k, t, n, iface, lock)| {
                *k == kind
                    && *t == att.target_id
                    && *n == att.target_node
                    && *iface == att.interface
                    && *lock == att.allow_lockout
            });
            if !exists {
                client
                    .detach_security_group(controller_proto::DetachSecurityGroupRequest {
                        security_group: manifest.metadata.name.clone(),
                        target_kind: kind as i32,
                        target_id: att.target_id,
                        target_node: att.target_node,
                    })
                    .await?;
                changes.detached += 1;
            }
        }
    }

    Ok(changes)
}

fn target_kind(kind: &str) -> Result<controller_proto::SecurityGroupTargetKind> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "vm" => Ok(controller_proto::SecurityGroupTargetKind::Vm),
        "network" => Ok(controller_proto::SecurityGroupTargetKind::Network),
        "node" => Ok(controller_proto::SecurityGroupTargetKind::Node),
        _ => bail!("attachment kind must be vm, network, or node"),
    }
}
