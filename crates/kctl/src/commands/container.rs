use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::client::{self, controller_proto};
use crate::config::ConnectionInfo;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestMetadata {
    name: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RestartPolicySpec {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    max_retries: u32,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResourcesSpec {
    #[serde(default)]
    cpus: f64,
    #[serde(default)]
    memory: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VolumeMountSpec {
    name: String,
    mount_path: String,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    backend: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContainerManifestSpec {
    image: String,
    #[serde(default)]
    registry_credential: String,
    #[serde(default)]
    restart_policy: Option<RestartPolicySpec>,
    #[serde(default)]
    target_node: String,
    #[serde(default)]
    target_dc: String,
    #[serde(default)]
    node_labels: BTreeMap<String, String>,
    #[serde(default)]
    anti_affinity: String,
    #[serde(default)]
    network: String,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    resources: Option<ResourcesSpec>,
    #[serde(default)]
    volumes: Vec<VolumeMountSpec>,
    #[serde(default)]
    desired_state: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContainerManifest {
    #[allow(dead_code)]
    api_version: Option<String>,
    kind: String,
    metadata: ManifestMetadata,
    spec: ContainerManifestSpec,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegistryCredentialManifestSpec {
    server: String,
    username: String,
    #[serde(default)]
    password_file: Option<String>,
    #[serde(default)]
    password_env: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryCredentialManifest {
    #[allow(dead_code)]
    api_version: Option<String>,
    kind: String,
    metadata: ManifestMetadata,
    spec: RegistryCredentialManifestSpec,
}

fn parse_size_bytes(raw: &str) -> Result<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(0);
    }
    let upper = s.to_ascii_uppercase();
    let (num_part, mult): (&str, i64) = if let Some(n) = upper.strip_suffix("GI") {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = upper.strip_suffix('G') {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = upper.strip_suffix("MI") {
        (n, 1024 * 1024)
    } else if let Some(n) = upper.strip_suffix('M') {
        (n, 1024 * 1024)
    } else if let Some(n) = upper.strip_suffix("KI") {
        (n, 1024)
    } else if let Some(n) = upper.strip_suffix('K') {
        (n, 1024)
    } else {
        (upper.as_str(), 1)
    };
    let val: i64 = num_part
        .trim()
        .parse()
        .with_context(|| format!("invalid size {raw:?}"))?;
    Ok(val.saturating_mul(mult))
}

fn parse_desired_state(s: &str) -> Result<i32> {
    match s.trim().to_ascii_lowercase().as_str() {
        "" => Ok(controller_proto::WorkloadDesiredState::Unspecified as i32),
        "running" => Ok(controller_proto::WorkloadDesiredState::Running as i32),
        "stopped" => Ok(controller_proto::WorkloadDesiredState::Stopped as i32),
        other => bail!("invalid desiredState {other:?}; expected 'running' or 'stopped'"),
    }
}

pub async fn create(
    info: &ConnectionInfo,
    name: &str,
    image: &str,
    network: Option<&str>,
    ports: Vec<String>,
    env: Vec<String>,
    command: Vec<String>,
) -> Result<()> {
    let mut env_map = HashMap::new();
    for pair in env {
        let trimmed = pair.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (k, v) = trimmed
            .split_once('=')
            .with_context(|| format!("invalid --env value {trimmed:?}; expected KEY=VALUE"))?;
        env_map.insert(k.trim().to_string(), v.to_string());
    }

    let mut client = client::controller_client(info).await?;
    let resp = client
        .create_workload(controller_proto::CreateWorkloadRequest {
            kind: controller_proto::WorkloadKind::Container as i32,
            container_spec: Some(controller_proto::ContainerSpec {
                name: name.to_string(),
                image: image.to_string(),
                network: network.unwrap_or_default().to_string(),
                command,
                env: env_map,
                ports,
                restart_policy: "always".to_string(),
                desired_state: controller_proto::WorkloadDesiredState::Running as i32,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?
        .into_inner();

    let action = controller_proto::ApplyAction::try_from(resp.action)
        .map(|a| format!("{a:?}").to_ascii_lowercase())
        .unwrap_or_else(|_| "applied".to_string());
    println!("container/{name} {action} (node: {})", resp.node_id);
    if !resp.changed_fields.is_empty() {
        println!("  changed: {}", resp.changed_fields.join(", "));
    }
    Ok(())
}

pub async fn create_from_manifest(info: &ConnectionInfo, path: &str) -> Result<()> {
    let data = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let manifest: ContainerManifest = serde_yaml::from_str(&data)
        .with_context(|| format!("parsing Container manifest {path}"))?;
    if !manifest.kind.eq_ignore_ascii_case("Container") {
        bail!("expected kind=Container, got {}", manifest.kind);
    }

    let spec = manifest.spec;
    let (restart_policy, max_retries) = match spec.restart_policy {
        Some(rp) => (
            if rp.mode.trim().is_empty() {
                "always".to_string()
            } else {
                rp.mode
            },
            rp.max_retries,
        ),
        None => ("always".to_string(), 0),
    };
    let (cpus, memory_bytes) = match spec.resources {
        Some(r) => (
            r.cpus,
            match r.memory {
                Some(m) => parse_size_bytes(&m)?,
                None => 0,
            },
        ),
        None => (0.0, 0),
    };
    let mut volumes = Vec::with_capacity(spec.volumes.len());
    for v in spec.volumes {
        volumes.push(controller_proto::ContainerVolumeMount {
            name: v.name,
            mount_path: v.mount_path,
            size_bytes: match v.size {
                Some(s) => parse_size_bytes(&s)?,
                None => 0,
            },
            backend: v.backend,
        });
    }

    let mut client = client::controller_client(info).await?;
    let resp = client
        .create_workload(controller_proto::CreateWorkloadRequest {
            kind: controller_proto::WorkloadKind::Container as i32,
            target_node: spec.target_node,
            target_dc: spec.target_dc,
            node_labels: spec.node_labels.into_iter().collect(),
            anti_affinity: spec.anti_affinity,
            container_spec: Some(controller_proto::ContainerSpec {
                name: manifest.metadata.name.clone(),
                image: spec.image,
                network: spec.network,
                command: spec.command,
                env: spec.env.into_iter().collect(),
                ports: spec.ports,
                desired_state: parse_desired_state(&spec.desired_state)?,
                restart_policy,
                max_retries,
                volumes,
                cpus,
                memory_bytes,
                labels: spec.labels.into_iter().collect(),
                registry_credential: spec.registry_credential,
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?
        .into_inner();

    let action = controller_proto::ApplyAction::try_from(resp.action)
        .map(|a| format!("{a:?}").to_ascii_lowercase())
        .unwrap_or_else(|_| "applied".to_string());
    println!(
        "container/{} {} (node: {})",
        manifest.metadata.name, action, resp.node_id
    );
    if !resp.changed_fields.is_empty() {
        println!("  changed: {}", resp.changed_fields.join(", "));
    }
    Ok(())
}

pub async fn apply_registry_credential_from_manifest(
    info: &ConnectionInfo,
    path: &str,
) -> Result<()> {
    let data = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let manifest: RegistryCredentialManifest = serde_yaml::from_str(&data)
        .with_context(|| format!("parsing RegistryCredential manifest {path}"))?;
    if !manifest.kind.eq_ignore_ascii_case("RegistryCredential") {
        bail!("expected kind=RegistryCredential, got {}", manifest.kind);
    }

    let password = match (
        manifest.spec.password_file.as_deref(),
        manifest.spec.password_env.as_deref(),
    ) {
        (Some(_), Some(_)) => {
            bail!("specify either spec.passwordFile or spec.passwordEnv, not both")
        }
        (None, None) => {
            bail!("either spec.passwordFile or spec.passwordEnv is required (inline passwords are not allowed)")
        }
        (Some(rel), None) => {
            let p = Path::new(rel);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                Path::new(path)
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(p)
            };
            std::fs::read_to_string(&resolved)
                .with_context(|| format!("reading passwordFile {}", resolved.display()))?
                .trim_end_matches(&['\r', '\n'][..])
                .to_string()
        }
        (None, Some(var)) => {
            let value = std::env::var(var)
                .with_context(|| format!("reading passwordEnv environment variable {var}"))?;
            if value.is_empty() {
                bail!("passwordEnv environment variable {var} is set but empty");
            }
            value
        }
    };

    let mut client = client::controller_client(info).await?;
    let resp = client
        .create_registry_credential(controller_proto::CreateRegistryCredentialRequest {
            name: manifest.metadata.name.clone(),
            server: manifest.spec.server,
            username: manifest.spec.username,
            password,
        })
        .await?
        .into_inner();

    let action = controller_proto::ApplyAction::try_from(resp.action)
        .map(|a| format!("{a:?}").to_ascii_lowercase())
        .unwrap_or_else(|_| "applied".to_string());
    println!("registrycredential/{} {}", manifest.metadata.name, action);
    Ok(())
}

pub async fn start(info: &ConnectionInfo, name: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    client
        .set_workload_desired_state(controller_proto::SetWorkloadDesiredStateRequest {
            kind: controller_proto::WorkloadKind::Container as i32,
            workload_id: name.to_string(),
            desired_state: controller_proto::WorkloadDesiredState::Running as i32,
            target_node: String::new(),
        })
        .await?;
    println!("Started {name}");
    Ok(())
}

pub async fn stop(info: &ConnectionInfo, name: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    client
        .set_workload_desired_state(controller_proto::SetWorkloadDesiredStateRequest {
            kind: controller_proto::WorkloadKind::Container as i32,
            workload_id: name.to_string(),
            desired_state: controller_proto::WorkloadDesiredState::Stopped as i32,
            target_node: String::new(),
        })
        .await?;
    println!("Stopped {name}");
    Ok(())
}

pub async fn delete(info: &ConnectionInfo, name: &str, delete_volumes: bool) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .delete_workload(controller_proto::DeleteWorkloadRequest {
            kind: controller_proto::WorkloadKind::Container as i32,
            workload_id: name.to_string(),
            target_node: String::new(),
            // The controller always force-removes a running container. Volume
            // deletion is a separate, explicit request.
            delete_volumes,
        })
        .await?
        .into_inner();
    if resp.success {
        if delete_volumes {
            println!("Deleted {name} and its volumes");
        } else {
            println!("Deleted {name}");
        }
    } else {
        println!("Failed to delete {name}");
    }
    Ok(())
}

pub async fn list(info: &ConnectionInfo) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .list_workloads(controller_proto::ListWorkloadsRequest {
            kind: controller_proto::WorkloadKind::Container as i32,
            target_node: String::new(),
        })
        .await?
        .into_inner();

    println!("{:<24} {:<16} {:<16} {}", "NAME", "NODE", "STATUS", "IMAGE");
    for c in resp.containers {
        println!(
            "{:<24} {:<16} {:<16} {}",
            c.name, c.node_id, c.status, c.image
        );
    }
    Ok(())
}

pub async fn get(info: &ConnectionInfo, name: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .get_workload(controller_proto::GetWorkloadRequest {
            kind: controller_proto::WorkloadKind::Container as i32,
            workload_id: name.to_string(),
            target_node: String::new(),
        })
        .await?
        .into_inner();

    if let Some(c) = resp.container_info {
        println!("Name:    {}", c.name);
        println!("ID:      {}", c.id);
        println!("Node:    {}", c.node_id);
        println!("Image:   {}", c.image);
        println!("Status:  {}", c.status);
    } else {
        println!("Container {name} not found");
    }
    Ok(())
}

pub async fn logs(info: &ConnectionInfo, name: &str, tail: u32) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .get_container_logs(controller_proto::GetContainerLogsRequest {
            name: name.to_string(),
            tail,
        })
        .await?
        .into_inner();
    print!("{}", resp.logs);
    Ok(())
}
