use crate::apply_summary::render_apply_summary;
use crate::client::{self, controller_proto, node_proto};
use crate::commands::node;
use crate::config::{self, ConnectionInfo};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::{Duration, Instant};

const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(10);
const WAIT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeManifest {
    pub kind: String,
    pub metadata: NodeMetadata,
    pub spec: NodeSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeMetadata {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<NodeInstallerSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default = "default_dc_id")]
    pub dc_id: String,
    #[serde(default)]
    pub controller: NodeControllerSpec,
    #[serde(default)]
    pub disks: NodeDisksSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<NodeStorageSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management: Option<NodeManagementSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<NodeSshSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NodeNetworkSpec>,
}

fn default_dc_id() -> String {
    "DC1".to_string()
}

fn default_os_size() -> String {
    "100G".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeInstallerSpec {
    pub address: String,
    #[serde(default)]
    pub insecure: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeControllerSpec {
    #[serde(default)]
    pub run: bool,
    #[serde(default)]
    pub join: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeDisksSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_disk: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub data_disks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raid: Option<NodeRaidSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeRaidSpec {
    pub level: u32,
    #[serde(default = "default_os_size")]
    pub os_size: String,
    pub disks: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeStorageSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lvm_vg_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lvm_lv_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs_pool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs_dataset_prefix: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeManagementSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeSshSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listen_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorized_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_authentication: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeNetworkSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interfaces: Vec<NodeInterfaceSpec>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disable_vxlan: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeInterfaceSpec {
    pub name: String,
    #[serde(default)]
    pub addresses: Vec<String>,
}

/// Canonical view of `NodeSpec` without `installer`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CanonicalNodeSpec<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    hostname: Option<&'a str>,
    dc_id: &'a str,
    controller: &'a NodeControllerSpec,
    disks: &'a NodeDisksSpec,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<&'a NodeStorageSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    management: Option<&'a NodeManagementSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh: Option<&'a NodeSshSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network: Option<&'a NodeNetworkSpec>,
}

pub fn validate_ipv4(addr: &str, field: &str) -> Result<()> {
    let trimmed = addr.trim();
    trimmed
        .parse::<Ipv4Addr>()
        .map_err(|_| anyhow::anyhow!("{field}: invalid IPv4 address '{addr}'"))?;
    Ok(())
}

pub fn validate_ipv4_cidr(cidr: &str, field: &str) -> Result<()> {
    let trimmed = cidr.trim();
    let (ip, prefix) = trimmed.split_once('/').ok_or_else(|| {
        anyhow::anyhow!("{field}: invalid IPv4 CIDR '{cidr}' (expected IP/PREFIX)")
    })?;
    ip.parse::<Ipv4Addr>()
        .map_err(|_| anyhow::anyhow!("{field}: invalid IPv4 address in CIDR '{cidr}'"))?;
    let prefix_len: u8 = prefix
        .parse()
        .map_err(|_| anyhow::anyhow!("{field}: invalid prefix length in CIDR '{cidr}'"))?;
    if prefix_len > 32 {
        bail!("{field}: CIDR prefix length {prefix_len} exceeds 32 in '{cidr}'");
    }
    Ok(())
}

/// Parse CLI `--management-address`, `--ssh-listen-address`, `--ssh-authorized-key`,
/// `--ssh-password-auth`, and `--interface-address NIC=CIDR` flags into a
/// `NodeManagementConfig`. Returns `Ok(None)` when none of the flags are set.
pub fn build_management_config_from_cli(
    management_address: Option<&str>,
    ssh_listen_addresses: &[String],
    ssh_authorized_keys: &[String],
    ssh_password_auth: Option<bool>,
    interface_addresses: &[String],
) -> Result<Option<node_proto::NodeManagementConfig>> {
    let mgmt_addr = management_address
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if mgmt_addr.is_none()
        && ssh_listen_addresses.is_empty()
        && ssh_authorized_keys.is_empty()
        && ssh_password_auth.is_none()
        && interface_addresses.is_empty()
    {
        return Ok(None);
    }

    if let Some(ref ip) = mgmt_addr {
        validate_ipv4(ip, "--management-address")?;
    }

    let mut clean_ssh_listen = Vec::with_capacity(ssh_listen_addresses.len());
    for addr in ssh_listen_addresses {
        validate_ipv4(addr, "--ssh-listen-address")?;
        clean_ssh_listen.push(addr.trim().to_string());
    }

    let clean_keys: Vec<String> = ssh_authorized_keys
        .iter()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .collect();

    let mut by_iface: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in interface_addresses {
        let (nic, cidr) = entry.split_once('=').ok_or_else(|| {
            anyhow::anyhow!("--interface-address '{entry}' must be in NIC=CIDR format")
        })?;
        let nic = nic.trim();
        let cidr = cidr.trim();
        if nic.is_empty() {
            bail!("--interface-address '{entry}' has an empty interface name");
        }
        validate_ipv4_cidr(cidr, "--interface-address")?;
        by_iface
            .entry(nic.to_string())
            .or_default()
            .push(cidr.to_string());
    }

    let interfaces = by_iface
        .into_iter()
        .map(|(name, cidrs)| node_proto::InterfaceAddress { name, cidrs })
        .collect();

    Ok(Some(node_proto::NodeManagementConfig {
        management_address: mgmt_addr.unwrap_or_default(),
        ssh_listen_addresses: clean_ssh_listen,
        ssh_authorized_keys: clean_keys,
        ssh_password_authentication: ssh_password_auth,
        interfaces,
    }))
}

fn sort_json_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted: BTreeMap<String, serde_json::Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, sort_json_value(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(sort_json_value).collect())
        }
        other => other,
    }
}

fn storage_backend_to_proto(backend: &str) -> i32 {
    match backend.trim().to_ascii_lowercase().as_str() {
        "filesystem" | "fs" => node_proto::StorageBackendType::Filesystem as i32,
        "lvm" => node_proto::StorageBackendType::Lvm as i32,
        "zfs" => node_proto::StorageBackendType::Zfs as i32,
        "ceph" => node_proto::StorageBackendType::Ceph as i32,
        _ => node_proto::StorageBackendType::Unspecified as i32,
    }
}

impl NodeManifest {
    pub fn parse(yaml: &str) -> Result<Self> {
        let manifest: Self = serde_yaml::from_str(yaml).context("parsing Node manifest")?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.kind.eq_ignore_ascii_case("Node") {
            bail!("expected kind: Node, got kind: {}", self.kind);
        }
        if self.metadata.name.trim().is_empty() {
            bail!("metadata.name must not be empty");
        }
        if let Some(ref mgmt) = self.spec.management {
            if let Some(ref addr) = mgmt.address {
                if !addr.trim().is_empty() {
                    validate_ipv4(addr, "spec.management.address")?;
                }
            }
        }
        if let Some(ref ssh) = self.spec.ssh {
            for addr in &ssh.listen_addresses {
                validate_ipv4(addr, "spec.ssh.listenAddresses")?;
            }
        }
        if let Some(ref net) = self.spec.network {
            for iface in &net.interfaces {
                if iface.name.trim().is_empty() {
                    bail!("spec.network.interfaces[].name must not be empty");
                }
                for cidr in &iface.addresses {
                    validate_ipv4_cidr(
                        cidr,
                        &format!("spec.network.interfaces[{}].addresses", iface.name),
                    )?;
                }
            }
        }
        if let Some(ref raid) = self.spec.disks.raid {
            if raid.level != 1 {
                bail!("spec.disks.raid.level must be 1 (got {})", raid.level);
            }
            if raid.disks.len() < 2 {
                bail!(
                    "spec.disks.raid.disks requires at least two members (got {})",
                    raid.disks.len()
                );
            }
            if self
                .spec
                .disks
                .os_disk
                .as_ref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                bail!("spec.disks.raid cannot be combined with spec.disks.osDisk");
            }
            if !self.spec.disks.data_disks.is_empty() {
                bail!("spec.disks.raid cannot be combined with spec.disks.dataDisks");
            }
        }
        Ok(())
    }

    /// Additional checks required when installing a node for the first time
    /// from the live ISO.
    pub fn validate_for_first_install(&self) -> Result<()> {
        self.validate()?;
        let installer = self.spec.installer.as_ref().ok_or_else(|| {
            anyhow::anyhow!("spec.installer.address is required for first install")
        })?;
        if installer.address.trim().is_empty() {
            bail!("spec.installer.address must not be empty for first install");
        }
        let has_os_disk = self
            .spec
            .disks
            .os_disk
            .as_ref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if !has_os_disk && self.spec.disks.raid.is_none() {
            bail!("spec.disks.osDisk or spec.disks.raid is required for first install");
        }
        Ok(())
    }

    /// Canonical spec JSON without `installer`, camelCase, keys sorted.
    pub fn to_canonical_spec_json(&self) -> Result<String> {
        let canonical = CanonicalNodeSpec {
            hostname: self.spec.hostname.as_deref(),
            dc_id: &self.spec.dc_id,
            controller: &self.spec.controller,
            disks: &self.spec.disks,
            storage: self.spec.storage.as_ref(),
            management: self.spec.management.as_ref(),
            ssh: self.spec.ssh.as_ref(),
            network: self.spec.network.as_ref(),
        };
        let value = serde_json::to_value(&canonical).context("serializing canonical Node spec")?;
        let sorted = sort_json_value(value);
        serde_json::to_string(&sorted).context("encoding canonical Node spec JSON")
    }

    pub fn to_management_config(&self) -> Option<node_proto::NodeManagementConfig> {
        let mgmt_addr = self
            .spec
            .management
            .as_ref()
            .and_then(|m| m.address.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let ssh = self.spec.ssh.as_ref();
        let ssh_listen_addresses = ssh
            .map(|s| {
                s.listen_addresses
                    .iter()
                    .map(|a| a.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let ssh_authorized_keys = ssh.map(|s| s.authorized_keys.clone()).unwrap_or_default();
        let ssh_password_authentication = ssh.and_then(|s| s.password_authentication);
        let interfaces = self
            .spec
            .network
            .as_ref()
            .map(|n| {
                n.interfaces
                    .iter()
                    .map(|i| node_proto::InterfaceAddress {
                        name: i.name.trim().to_string(),
                        cidrs: i.addresses.iter().map(|c| c.trim().to_string()).collect(),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if mgmt_addr.is_none()
            && ssh_listen_addresses.is_empty()
            && ssh_authorized_keys.is_empty()
            && ssh_password_authentication.is_none()
            && interfaces.is_empty()
        {
            return None;
        }

        Some(node_proto::NodeManagementConfig {
            management_address: mgmt_addr.unwrap_or_default(),
            ssh_listen_addresses,
            ssh_authorized_keys,
            ssh_password_authentication,
            interfaces,
        })
    }

    /// Build an `InstallToDiskRequest` for a live node, including management config.
    pub fn to_install_request(&self) -> Result<node_proto::InstallToDiskRequest> {
        self.validate_for_first_install()?;
        let (os_disk, data_disks, raid_disks, os_partition_size) =
            if let Some(ref raid) = self.spec.disks.raid {
                let os_size = if raid.os_size.trim().is_empty() {
                    default_os_size()
                } else {
                    raid.os_size.trim().to_string()
                };
                (String::new(), Vec::new(), raid.disks.clone(), os_size)
            } else {
                (
                    self.spec
                        .disks
                        .os_disk
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    self.spec.disks.data_disks.clone(),
                    Vec::new(),
                    String::new(),
                )
            };

        let storage = self.spec.storage.as_ref();
        let backend_str = storage.and_then(|s| s.backend.as_deref());
        let storage_backend = backend_str
            .map(storage_backend_to_proto)
            .unwrap_or(node_proto::StorageBackendType::Unspecified as i32);
        let data_disk_mode = backend_str.unwrap_or("filesystem").trim().to_string();

        let controllers = self.spec.controller.join.clone();
        let primary_controller = controllers.first().cloned().unwrap_or_default();

        Ok(node_proto::InstallToDiskRequest {
            os_disk,
            data_disks,
            raid_disks,
            os_partition_size,
            listen_interface: String::new(),
            listen_address: String::new(),
            controller: primary_controller,
            controllers,
            run_controller: self.spec.controller.run,
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            data_disk_mode,
            storage_backend,
            lvm_vg_name: storage
                .and_then(|s| s.lvm_vg_name.as_deref())
                .unwrap_or("")
                .trim()
                .to_string(),
            lvm_lv_prefix: storage
                .and_then(|s| s.lvm_lv_prefix.as_deref())
                .unwrap_or("")
                .trim()
                .to_string(),
            zfs_pool_name: storage
                .and_then(|s| s.zfs_pool_name.as_deref())
                .unwrap_or("")
                .trim()
                .to_string(),
            zfs_dataset_prefix: storage
                .and_then(|s| s.zfs_dataset_prefix.as_deref())
                .unwrap_or("")
                .trim()
                .to_string(),
            disable_vxlan: self
                .spec
                .network
                .as_ref()
                .map(|n| n.disable_vxlan)
                .unwrap_or(false),
            dc_id: self.spec.dc_id.trim().to_string(),
            hostname: self
                .spec
                .hostname
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_string(),
            node_id: self.metadata.name.trim().to_string(),
            secrets_key_hex: String::new(),
            management: self.to_management_config(),
        })
    }
}

pub async fn apply_from_file(file: &str, config_path: &Path) -> Result<()> {
    let content = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    apply_from_str(&content, config_path)
        .await
        .with_context(|| format!("applying Node manifest {file}"))
}

pub async fn apply_from_str(content: &str, config_path: &Path) -> Result<()> {
    let manifest = NodeManifest::parse(content)?;
    let node_id = manifest.metadata.name.trim().to_string();

    // If a controller is already configured and this node is registered,
    // go straight to the day-2 reconcile path.
    if let Ok(ctl_info) = config::resolve_controller(config_path, &[], false, None, None) {
        if is_node_registered(&ctl_info, &node_id)
            .await
            .unwrap_or(false)
        {
            return reconcile_day2(&ctl_info, &manifest).await;
        }
    }

    // Not yet registered: inspect the live installer state.
    manifest.validate_for_first_install()?;
    let installer = manifest
        .spec
        .installer
        .as_ref()
        .expect("validated installer present");
    let installer_conn = ConnectionInfo {
        address: installer.address.trim().to_string(),
        addresses: vec![installer.address.trim().to_string()],
        insecure: installer.insecure,
        tls_server_name: None,
        cert_pem: None,
        key_pem: None,
        ca_pem: None,
        cert: None,
        key: None,
        ca: None,
    };

    let mut node_client = client::node_admin_client(&installer_conn)
        .await
        .with_context(|| format!("connecting to installer at {}", installer.address))?;
    let state_resp = node_client
        .get_install_state(node_proto::GetInstallStateRequest {})
        .await
        .context("get_install_state rpc")?
        .into_inner();

    let state = node_proto::get_install_state_response::State::try_from(state_resp.state)
        .unwrap_or(node_proto::get_install_state_response::State::Unspecified);

    match state {
        node_proto::get_install_state_response::State::LiveInstaller => {
            install_live_node(&manifest, &installer_conn, config_path).await?;
            println!(
                "Waiting for node '{node_id}' to register with the controller (timeout {}m)...",
                WAIT_TIMEOUT.as_secs() / 60
            );
            let ctl_info = wait_for_node_registration(config_path, &node_id).await?;
            let spec_json = manifest.to_canonical_spec_json()?;
            let mut ctl = client::controller_client(&ctl_info).await?;
            let resp = ctl
                .apply_node_spec(controller_proto::ApplyNodeSpecRequest {
                    node_id: node_id.clone(),
                    spec_json,
                })
                .await
                .context("apply_node_spec rpc (generation 1)")?
                .into_inner();
            println!(
                "{}",
                render_apply_summary(
                    resp.action,
                    &resp.changed_fields,
                    &format!("node '{node_id}'")
                )
            );
            Ok(())
        }
        node_proto::get_install_state_response::State::Installing => {
            if state_resp.install_log_path.is_empty() {
                println!("Node '{node_id}' is currently installing.");
            } else {
                println!(
                    "Node '{node_id}' is currently installing (log: {}).",
                    state_resp.install_log_path
                );
            }
            Ok(())
        }
        node_proto::get_install_state_response::State::Installed => {
            let ctl_info = config::resolve_controller(config_path, &[], false, None, None)
                .map_err(|e| anyhow::anyhow!("resolving controller for day-2 reconcile: {e}"))?;
            reconcile_day2(&ctl_info, &manifest).await
        }
        node_proto::get_install_state_response::State::Unspecified => {
            bail!(
                "installer at {} returned unspecified install state",
                installer.address
            );
        }
    }
}

async fn install_live_node(
    manifest: &NodeManifest,
    installer_conn: &ConnectionInfo,
    config_path: &Path,
) -> Result<()> {
    let (os_disk, data_disks, raid_disks, os_partition_size) =
        if let Some(ref raid) = manifest.spec.disks.raid {
            let os_size = if raid.os_size.trim().is_empty() {
                default_os_size()
            } else {
                raid.os_size.trim().to_string()
            };
            (String::new(), Vec::new(), raid.disks.clone(), os_size)
        } else {
            (
                manifest
                    .spec
                    .disks
                    .os_disk
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                manifest.spec.disks.data_disks.clone(),
                Vec::new(),
                String::new(),
            )
        };

    let storage = manifest.spec.storage.as_ref();
    let backend = storage.and_then(|s| s.backend.as_deref());
    let controller_info = config::resolve_controller(config_path, &[], false, None, None).ok();
    let certs_dir = config::resolve_install_certs_dir(config_path)
        .unwrap_or_else(|_| config::default_cluster_certs_dir("default"));

    node::install(
        installer_conn,
        controller_info.as_ref(),
        &os_disk,
        data_disks,
        raid_disks,
        &os_partition_size,
        &manifest.spec.controller.join,
        manifest.spec.controller.run,
        backend.unwrap_or("filesystem"),
        backend,
        storage.and_then(|s| s.lvm_vg_name.as_deref()),
        storage.and_then(|s| s.lvm_lv_prefix.as_deref()),
        storage.and_then(|s| s.zfs_pool_name.as_deref()),
        storage.and_then(|s| s.zfs_dataset_prefix.as_deref()),
        &certs_dir,
        manifest
            .spec
            .network
            .as_ref()
            .map(|n| n.disable_vxlan)
            .unwrap_or(false),
        &manifest.spec.dc_id,
        manifest.spec.hostname.as_deref(),
        Some(manifest.metadata.name.trim()),
        "",
        "",
        manifest.to_management_config(),
        config_path,
    )
    .await
}

async fn is_node_registered(ctl_info: &ConnectionInfo, node_id: &str) -> Result<bool> {
    let mut ctl = client::controller_client(ctl_info).await?;
    let resp = ctl
        .list_nodes(controller_proto::ListNodesRequest {})
        .await?
        .into_inner();
    Ok(resp.nodes.iter().any(|n| n.node_id == node_id))
}

async fn wait_for_node_registration(config_path: &Path, node_id: &str) -> Result<ConnectionInfo> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if let Ok(ctl_info) = config::resolve_controller(config_path, &[], false, None, None) {
            if is_node_registered(&ctl_info, node_id)
                .await
                .unwrap_or(false)
            {
                return Ok(ctl_info);
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {}s waiting for node '{node_id}' to register with the controller",
                WAIT_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(WAIT_POLL_INTERVAL).await;
    }
}

async fn reconcile_day2(ctl_info: &ConnectionInfo, manifest: &NodeManifest) -> Result<()> {
    let node_id = manifest.metadata.name.trim();
    let spec_json = manifest.to_canonical_spec_json()?;
    let mut ctl = client::controller_client(ctl_info).await?;

    let plan = ctl
        .plan_node_spec(controller_proto::PlanNodeSpecRequest {
            node_id: node_id.to_string(),
            spec_json: spec_json.clone(),
        })
        .await
        .context("plan_node_spec rpc")?
        .into_inner();

    if !plan.ok || !plan.refused_fields.is_empty() {
        eprintln!(
            "Refused immutable field changes on node '{node_id}': {}",
            plan.refused_fields.join(", ")
        );
        if !plan.message.is_empty() {
            eprintln!("{}", plan.message);
        }
        bail!(
            "cannot apply Node '{node_id}': refused fields: {}",
            plan.refused_fields.join(", ")
        );
    }

    let label = format!("node '{node_id}'");
    if controller_proto::ApplyAction::try_from(plan.action)
        == Ok(controller_proto::ApplyAction::Unchanged)
    {
        println!(
            "{}",
            render_apply_summary(plan.action, &plan.changed_fields, &label)
        );
        return Ok(());
    }

    let applied = ctl
        .apply_node_spec(controller_proto::ApplyNodeSpecRequest {
            node_id: node_id.to_string(),
            spec_json,
        })
        .await
        .context("apply_node_spec rpc")?
        .into_inner();

    println!(
        "{}",
        render_apply_summary(applied.action, &applied.changed_fields, &label)
    );
    Ok(())
}

pub async fn diff_from_file(info: &ConnectionInfo, file: &str) -> Result<()> {
    let content = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    let manifest = NodeManifest::parse(&content)?;
    let node_id = manifest.metadata.name.trim();
    let spec_json = manifest.to_canonical_spec_json()?;

    let mut ctl = client::controller_client(info).await?;
    let plan = ctl
        .plan_node_spec(controller_proto::PlanNodeSpecRequest {
            node_id: node_id.to_string(),
            spec_json,
        })
        .await
        .context("plan_node_spec rpc")?
        .into_inner();

    let label = format!("node '{node_id}'");
    println!(
        "{}",
        render_apply_summary(plan.action, &plan.changed_fields, &label)
    );
    if !plan.refused_fields.is_empty() {
        eprintln!("Refused fields: {}", plan.refused_fields.join(", "));
        if !plan.message.is_empty() {
            eprintln!("{}", plan.message);
        }
        bail!(
            "diff refused for node '{node_id}': {}",
            plan.refused_fields.join(", ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const FULL_MANIFEST: &str = r#"
kind: Node
metadata:
  name: kcorev1c7xs-waw1
spec:
  installer:
    address: 203.0.113.10:9091
    insecure: true
  hostname: kcorev1c7xs-waw1
  dcId: WAW1
  controller:
    run: true
    join: []
  disks:
    raid:
      level: 1
      osSize: 100G
      disks: [/dev/nvme0n1, /dev/nvme1n1]
  storage:
    backend: zfs
    zfsPoolName: tank0
    zfsDatasetPrefix: kcore-
  management:
    address: 203.0.113.10
  ssh:
    listenAddresses: [203.0.113.10, 198.51.100.2]
    authorizedKeys: ["ssh-ed25519 AAAA... admin@laptop"]
    passwordAuthentication: false
  network:
    interfaces:
      - name: enp2s0f1np1
        addresses: [198.51.100.2/24]
"#;

    #[test]
    fn parse_full_node_manifest() {
        let m = NodeManifest::parse(FULL_MANIFEST).expect("parse full Node manifest");
        assert_eq!(m.metadata.name, "kcorev1c7xs-waw1");
        assert_eq!(m.spec.dc_id, "WAW1");
        assert!(m.spec.controller.run);
        let mgmt = m.to_management_config().expect("management config");
        assert_eq!(mgmt.management_address, "203.0.113.10");
        assert_eq!(
            mgmt.ssh_listen_addresses,
            vec!["203.0.113.10", "198.51.100.2"]
        );
        assert_eq!(mgmt.ssh_password_authentication, Some(false));
        assert_eq!(mgmt.interfaces.len(), 1);
        assert_eq!(mgmt.interfaces[0].name, "enp2s0f1np1");
        assert_eq!(mgmt.interfaces[0].cidrs, vec!["198.51.100.2/24"]);
    }

    #[test]
    fn rejects_unknown_field() {
        let yaml = r#"
kind: Node
metadata:
  name: node-1
spec:
  bogusField: 123
  disks:
    osDisk: /dev/sda
"#;
        let err = NodeManifest::parse(yaml).unwrap_err();
        assert!(format!("{err:#}").contains("unknown field"));
    }

    #[test]
    fn canonical_json_is_stable_and_excludes_installer() {
        let m1 = NodeManifest::parse(FULL_MANIFEST).unwrap();
        let j1 = m1.to_canonical_spec_json().unwrap();
        let j2 = m1.to_canonical_spec_json().unwrap();
        assert_eq!(j1, j2);
        assert!(!j1.contains("installer"));

        // Reordered YAML keys produce the exact same canonical JSON.
        let reordered = r#"
kind: Node
metadata:
  name: kcorev1c7xs-waw1
spec:
  network:
    interfaces:
      - addresses: [198.51.100.2/24]
        name: enp2s0f1np1
  ssh:
    passwordAuthentication: false
    authorizedKeys: ["ssh-ed25519 AAAA... admin@laptop"]
    listenAddresses: [203.0.113.10, 198.51.100.2]
  management:
    address: 203.0.113.10
  storage:
    zfsDatasetPrefix: kcore-
    zfsPoolName: tank0
    backend: zfs
  disks:
    raid:
      disks: [/dev/nvme0n1, /dev/nvme1n1]
      osSize: 100G
      level: 1
  controller:
    join: []
    run: true
  dcId: WAW1
  hostname: kcorev1c7xs-waw1
"#;
        let m2 = NodeManifest::parse(reordered).unwrap();
        let j3 = m2.to_canonical_spec_json().unwrap();
        assert_eq!(j1, j3);

        // Verify top-level keys are sorted alphabetically.
        let v: serde_json::Value = serde_json::from_str(&j1).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn refuses_missing_installer_on_first_install() {
        let yaml = r#"
kind: Node
metadata:
  name: node-1
spec:
  disks:
    osDisk: /dev/sda
"#;
        let m = NodeManifest::parse(yaml).expect("valid day-2 manifest");
        let err = m.validate_for_first_install().unwrap_err();
        assert!(format!("{err:#}").contains("installer.address"));
    }

    #[test]
    fn refuses_bad_ipv4_and_cidr() {
        let bad_mgmt = r#"
kind: Node
metadata:
  name: node-1
spec:
  management:
    address: not-an-ip
"#;
        assert!(NodeManifest::parse(bad_mgmt).is_err());

        let bad_cidr = r#"
kind: Node
metadata:
  name: node-1
spec:
  network:
    interfaces:
      - name: eth1
        addresses: [10.0.0.1/99]
"#;
        assert!(NodeManifest::parse(bad_cidr).is_err());
    }

    #[test]
    fn to_install_request_includes_management() {
        let m = NodeManifest::parse(FULL_MANIFEST).unwrap();
        let req = m.to_install_request().unwrap();
        assert_eq!(req.node_id, "kcorev1c7xs-waw1");
        assert_eq!(req.hostname, "kcorev1c7xs-waw1");
        assert_eq!(req.dc_id, "WAW1");
        assert!(req.run_controller);
        assert_eq!(req.raid_disks, vec!["/dev/nvme0n1", "/dev/nvme1n1"]);
        assert_eq!(req.os_partition_size, "100G");
        let mgmt = req.management.expect("management populated");
        assert_eq!(mgmt.management_address, "203.0.113.10");
    }

    #[test]
    fn build_management_config_from_cli_groups_interfaces() {
        let cfg = build_management_config_from_cli(
            Some("198.51.100.2"),
            &["198.51.100.2".to_string()],
            &["ssh-ed25519 AAAA".to_string()],
            Some(false),
            &[
                "eth1=198.51.100.2/24".to_string(),
                "eth1=198.51.101.2/24".to_string(),
            ],
        )
        .unwrap()
        .expect("some config");
        assert_eq!(cfg.management_address, "198.51.100.2");
        assert_eq!(cfg.ssh_listen_addresses, vec!["198.51.100.2"]);
        assert_eq!(cfg.ssh_password_authentication, Some(false));
        assert_eq!(cfg.interfaces.len(), 1);
        assert_eq!(cfg.interfaces[0].name, "eth1");
        assert_eq!(
            cfg.interfaces[0].cidrs,
            vec!["198.51.100.2/24", "198.51.101.2/24"]
        );
    }

    #[test]
    fn examples_node_manifests_parse() {
        let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/node");
        let mut count = 0;
        for entry in std::fs::read_dir(&examples_dir)
            .unwrap_or_else(|e| panic!("reading {}: {e}", examples_dir.display()))
        {
            let path = entry.unwrap().path();
            if path.extension().and_then(|s| s.to_str()) == Some("yaml") {
                let content = std::fs::read_to_string(&path).unwrap();
                let manifest = NodeManifest::parse(&content)
                    .unwrap_or_else(|e| panic!("failed to parse {}: {e:#}", path.display()));
                manifest.validate_for_first_install().unwrap_or_else(|e| {
                    panic!("invalid install manifest {}: {e:#}", path.display())
                });
                count += 1;
            }
        }
        assert!(
            count >= 3,
            "expected at least 3 examples under examples/node"
        );
    }
}
