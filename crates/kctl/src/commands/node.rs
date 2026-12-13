use crate::client::{self, controller_proto, node_proto};
use crate::config::{self, ConnectionInfo};
use crate::output;
use crate::pki;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::Path;
use tokio::io::AsyncReadExt;
use tokio_stream::wrappers::ReceiverStream;

pub async fn approve(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .approve_node(controller_proto::ApproveNodeRequest {
            node_id: node_id.to_string(),
        })
        .await?
        .into_inner();

    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("approve failed: {}", resp.message)
    }
}

pub async fn cordon(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .cordon_node(controller_proto::CordonNodeRequest {
            node_id: node_id.to_string(),
        })
        .await?
        .into_inner();
    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("cordon failed: {}", resp.message)
    }
}

pub async fn uncordon(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .uncordon_node(controller_proto::UncordonNodeRequest {
            node_id: node_id.to_string(),
            force: false,
        })
        .await?
        .into_inner();
    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("uncordon failed: {}", resp.message)
    }
}

pub async fn maintenance(info: &ConnectionInfo, node_id: &str, enable: bool) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .set_node_maintenance(controller_proto::SetNodeMaintenanceRequest {
            node_id: node_id.to_string(),
            enable,
        })
        .await?
        .into_inner();
    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("maintenance failed: {}", resp.message)
    }
}

pub async fn delete(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .delete_node(controller_proto::DeleteNodeRequest {
            node_id: node_id.to_string(),
        })
        .await?
        .into_inner();
    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("delete failed: {}", resp.message)
    }
}

pub async fn reject(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .reject_node(controller_proto::RejectNodeRequest {
            node_id: node_id.to_string(),
        })
        .await?
        .into_inner();

    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("reject failed: {}", resp.message)
    }
}

pub async fn list_nodes(info: &ConnectionInfo) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .list_nodes(controller_proto::ListNodesRequest {})
        .await?
        .into_inner();

    if resp.nodes.is_empty() {
        println!("No nodes found");
        return Ok(());
    }

    output::print_node_table(&resp.nodes);
    Ok(())
}

pub async fn get_node(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .get_node(controller_proto::GetNodeRequest {
            node_id: node_id.to_string(),
        })
        .await?
        .into_inner();

    let node = resp.node.as_ref().context("node not found")?;
    output::print_node_detail(node);

    let vms_resp = client
        .list_vms(controller_proto::ListVmsRequest {
            target_node: node_id.to_string(),
        })
        .await?
        .into_inner();

    if !vms_resp.vms.is_empty() {
        println!("\nVMs on this node ({}):", vms_resp.vms.len());
        for vm in &vms_resp.vms {
            let state = match vm.state {
                1 => "Stopped",
                2 => "Running",
                3 => "Paused",
                4 => "Error",
                _ => "Unknown",
            };
            println!("  {:<36}  {:<20}  {:<10}", vm.id, vm.name, state);
        }
    }

    // Network view (default + custom networks on this node).
    if let Ok(overview) = client
        .get_network_overview(controller_proto::GetNetworkOverviewRequest {})
        .await
        .map(|r| r.into_inner())
    {
        if let Some(node_net) = overview.nodes.iter().find(|n| n.node_id == node_id) {
            let gateway_if = if node_net.gateway_interface.trim().is_empty() {
                overview.default_gateway_interface.as_str()
            } else {
                node_net.gateway_interface.as_str()
            };
            println!("\nNetwork:");
            println!("  Gateway interface: {}", gateway_if);
            println!("  External IP:       {}", overview.default_external_ip);
            println!("  Gateway IP:        {}", overview.default_gateway_ip);
            println!("  Netmask:           {}", overview.default_internal_netmask);
            if let Some(subnet) = ipv4_subnet_from_gateway_mask(
                &overview.default_gateway_ip,
                &overview.default_internal_netmask,
            ) {
                println!("  Subnet:            {subnet}");
            }
            println!("  Network type:      nat (default)");
            println!("  DNS forwarders:    1.1.1.1, 8.8.8.8");
        }
    }

    if let Ok(networks) = client
        .list_networks(controller_proto::ListNetworksRequest {
            target_node: node_id.to_string(),
        })
        .await
        .map(|r| r.into_inner().networks)
    {
        if !networks.is_empty() {
            println!("\nConfigured networks on node:");
            for net in networks {
                let net_type = if net.network_type.is_empty() {
                    "nat".to_string()
                } else {
                    net.network_type
                };
                println!(
                    "  - {}: type={} gateway={} mask={} external={} vlan={}",
                    net.name,
                    net_type,
                    net.gateway_ip,
                    net.internal_netmask,
                    net.external_ip,
                    if net.vlan_id > 0 {
                        net.vlan_id.to_string()
                    } else {
                        "-".to_string()
                    }
                );
            }
        }
    }

    // Storage/disk inventory from node agent.
    if let Ok(storage) = client
        .get_storage_overview(controller_proto::GetStorageOverviewRequest {})
        .await
        .map(|r| r.into_inner())
    {
        if let Some(node_storage) = storage.nodes.into_iter().find(|n| n.node_id == node_id) {
            println!("\nDisks:");
            if node_storage.disks.is_empty() {
                println!("  (none reported)");
            } else {
                println!(
                    "  {:<10}  {:<22}  {:>10}  {:<8}  {:<18}  {:<20}",
                    "NAME", "PATH", "SIZE", "FSTYPE", "MOUNTPOINT", "MODEL"
                );
                for d in node_storage.disks {
                    println!(
                        "  {:<10}  {:<22}  {:>10}  {:<8}  {:<18}  {:<20}",
                        d.name, d.path, d.size, d.fstype, d.mountpoint, d.model
                    );
                }
            }
            println!("\nLVM:");
            if !node_storage.lvm_inventory_ok {
                println!("  unavailable: node did not report LVM inventory");
            } else {
                if node_storage.lvm_volume_groups.is_empty() {
                    println!("  Volume groups: (none)");
                } else {
                    println!("  Volume groups:");
                    for vg in node_storage.lvm_volume_groups {
                        println!(
                            "    - {} size={} free={} attr={}",
                            vg.name,
                            client::format_bytes(vg.size_bytes),
                            client::format_bytes(vg.free_bytes),
                            vg.attr
                        );
                    }
                }

                if node_storage.lvm_logical_volumes.is_empty() {
                    println!("  Logical volumes: (none)");
                } else {
                    println!("  Logical volumes:");
                    for lv in node_storage.lvm_logical_volumes {
                        println!(
                            "    - {}/{} size={} path={} attr={}{}{}{}{}",
                            lv.vg_name,
                            lv.name,
                            client::format_bytes(lv.size_bytes),
                            lv.path,
                            lv.attr,
                            if lv.pool.is_empty() {
                                String::new()
                            } else {
                                format!(" pool={}", lv.pool)
                            },
                            if lv.origin.is_empty() {
                                String::new()
                            } else {
                                format!(" origin={}", lv.origin)
                            },
                            if lv.data_percent.is_empty() {
                                String::new()
                            } else {
                                format!(" data%={}", lv.data_percent)
                            },
                            if lv.metadata_percent.is_empty() {
                                String::new()
                            } else {
                                format!(" meta%={}", lv.metadata_percent)
                            },
                        );
                    }
                }

                if node_storage.lvm_physical_volumes.is_empty() {
                    println!("  Physical volumes: (none)");
                } else {
                    println!("  Physical volumes:");
                    for pv in node_storage.lvm_physical_volumes {
                        println!(
                            "    - {} vg={} size={} free={} attr={}",
                            pv.name,
                            if pv.vg_name.is_empty() {
                                "-".to_string()
                            } else {
                                pv.vg_name
                            },
                            client::format_bytes(pv.size_bytes),
                            client::format_bytes(pv.free_bytes),
                            pv.attr
                        );
                    }
                }
            }
        }
    }

    if let Ok(vgpu) = client
        .get_node_vgpu(controller_proto::GetNodeVgpuRequest {
            node_id: node_id.to_string(),
        })
        .await
        .map(|r| r.into_inner())
    {
        print_node_vgpu(&vgpu);
    }
    Ok(())
}

fn ipv4_subnet_from_gateway_mask(gateway_ip: &str, netmask: &str) -> Option<String> {
    fn parse(ip: &str) -> Option<[u8; 4]> {
        let mut parts = ip.split('.');
        let a = parts.next()?.parse::<u8>().ok()?;
        let b = parts.next()?.parse::<u8>().ok()?;
        let c = parts.next()?.parse::<u8>().ok()?;
        let d = parts.next()?.parse::<u8>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some([a, b, c, d])
    }

    let ip = parse(gateway_ip)?;
    let mask = parse(netmask)?;
    let net = [
        ip[0] & mask[0],
        ip[1] & mask[1],
        ip[2] & mask[2],
        ip[3] & mask[3],
    ];
    let prefix_len = mask.iter().map(|b| b.count_ones()).sum::<u32>();
    Some(format!(
        "{}.{}.{}.{}/{}",
        net[0], net[1], net[2], net[3], prefix_len
    ))
}

pub async fn disks(info: &ConnectionInfo) -> Result<()> {
    let mut client = client::node_admin_client(info).await?;
    let resp = client
        .list_disks(node_proto::ListDisksRequest {})
        .await?
        .into_inner();

    if resp.disks.is_empty() {
        println!("No disks found");
        return Ok(());
    }

    output::print_disk_table(&resp.disks);
    Ok(())
}

pub async fn zfs_create(
    info: &ConnectionInfo,
    id: &str,
    size_bytes: i64,
    dataset: Option<&str>,
) -> Result<()> {
    if size_bytes <= 0 {
        anyhow::bail!("--size-bytes must be positive");
    }
    let mut client = client::node_storage_client(info).await?;
    let resp = client
        .create_volume(node_proto::CreateVolumeRequest {
            volume_id: id.to_string(),
            storage_class: "zfs".to_string(),
            size_bytes,
            parameters: std::collections::HashMap::new(),
            lv_name: dataset.unwrap_or("").to_string(),
        })
        .await?
        .into_inner();
    println!("{}", resp.backend_handle);
    Ok(())
}

pub async fn lvm_create(
    info: &ConnectionInfo,
    id: &str,
    size_bytes: i64,
    lv_name: Option<&str>,
) -> Result<()> {
    if size_bytes <= 0 {
        anyhow::bail!("--size-bytes must be positive");
    }
    let mut client = client::node_storage_client(info).await?;
    let resp = client
        .create_volume(node_proto::CreateVolumeRequest {
            volume_id: id.to_string(),
            storage_class: "lvm".to_string(),
            size_bytes,
            parameters: std::collections::HashMap::new(),
            lv_name: lv_name.unwrap_or("").to_string(),
        })
        .await?
        .into_inner();
    println!("{}", resp.backend_handle);
    Ok(())
}

pub async fn lvm_resize(
    info: &ConnectionInfo,
    device: &str,
    size_bytes: i64,
    allow_shrink: bool,
) -> Result<()> {
    let mut client = client::node_storage_client(info).await?;
    let resp = client
        .resize_volume(node_proto::ResizeVolumeRequest {
            backend_handle: device.to_string(),
            size_bytes,
            allow_shrink,
        })
        .await?
        .into_inner();
    if !resp.success {
        anyhow::bail!("{}", resp.message);
    }
    println!("{}", resp.message);
    Ok(())
}

pub async fn lvm_format(info: &ConnectionInfo, device: &str, fs: &str, force: bool) -> Result<()> {
    let mut client = client::node_storage_client(info).await?;
    let resp = client
        .format_volume(node_proto::FormatVolumeRequest {
            backend_handle: device.to_string(),
            fs_type: fs.to_string(),
            force,
        })
        .await?
        .into_inner();
    if !resp.success {
        anyhow::bail!("{}", resp.message);
    }
    println!("{}", resp.message);
    Ok(())
}

pub async fn lvm_mount(
    info: &ConnectionInfo,
    device: &str,
    path: &str,
    fs: Option<&str>,
    persistent: bool,
) -> Result<()> {
    let mut client = client::node_storage_client(info).await?;
    let resp = client
        .mount_volume(node_proto::MountVolumeRequest {
            backend_handle: device.to_string(),
            mount_point: path.to_string(),
            fs_type: fs.unwrap_or("").to_string(),
            persistent,
        })
        .await?
        .into_inner();
    if !resp.success {
        anyhow::bail!("{}", resp.message);
    }
    println!("{}", resp.message);
    Ok(())
}

pub async fn lvm_unmount(info: &ConnectionInfo, path: &str, persistent: bool) -> Result<()> {
    let mut client = client::node_storage_client(info).await?;
    let resp = client
        .unmount_volume(node_proto::UnmountVolumeRequest {
            mount_point: path.to_string(),
            persistent,
        })
        .await?
        .into_inner();
    if !resp.success {
        anyhow::bail!("{}", resp.message);
    }
    println!("{}", resp.message);
    Ok(())
}

pub async fn nics(info: &ConnectionInfo) -> Result<()> {
    let mut client = client::node_admin_client(info).await?;
    let resp = client
        .list_network_interfaces(node_proto::ListNetworkInterfacesRequest {})
        .await?
        .into_inner();

    if resp.interfaces.is_empty() {
        println!("No network interfaces found");
        return Ok(());
    }

    output::print_nic_table(&resp.interfaces);
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeInstallManifest {
    kind: Option<String>,
    metadata: Option<NodeInstallMetadata>,
    spec: NodeInstallSpec,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeInstallMetadata {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NodeInstallRaid {
    /// Only level 1 (mirroring) is supported.
    level: u32,
    disks: Vec<String>,
    #[serde(default = "default_os_size", alias = "os_size")]
    os_size: String,
}

fn default_os_size() -> String {
    "100G".to_string()
}

/// Management-plane address for the installed node. The node-agent, controller,
/// dashboard and sshd bind to `address` only, and `interface` carries it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeInstallListen {
    /// NIC that carries the management plane after install, e.g. `eth1`.
    pub interface: String,
    /// Static IPv4 address with prefix on that NIC, e.g. `198.51.100.2/24`.
    pub address: String,
}

/// Validate the management listen pair from a manifest or the CLI.
///
/// Returns `(interface, address)` with `address` normalized to `ip/prefix`.
/// Both values are empty when no listen address was requested.
pub fn validate_listen(interface: Option<&str>, address: Option<&str>) -> Result<(String, String)> {
    let (iface, addr) = match (interface, address) {
        (None, None) => return Ok((String::new(), String::new())),
        (Some(i), Some(a)) => (i.trim(), a.trim()),
        _ => anyhow::bail!("listen interface and listen address must be set together"),
    };
    if iface.is_empty() || addr.is_empty() {
        anyhow::bail!("listen interface and listen address must both be non-empty");
    }
    if iface.len() > 15
        || !iface
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        anyhow::bail!("listen interface {iface:?} is not a valid NIC name");
    }
    let (ip_text, prefix_text) = addr.split_once('/').ok_or_else(|| {
        anyhow::anyhow!("listen address {addr:?} must be IPv4 CIDR, e.g. 198.51.100.2/24")
    })?;
    let ip: std::net::Ipv4Addr = ip_text.parse().map_err(|_| {
        anyhow::anyhow!("listen address {addr:?}: {ip_text:?} is not an IPv4 address")
    })?;
    let prefix: u8 = prefix_text
        .parse()
        .map_err(|_| anyhow::anyhow!("listen address {addr:?}: prefix must be a number"))?;
    if !(1..=32).contains(&prefix) {
        anyhow::bail!("listen address {addr:?}: prefix must be between 1 and 32");
    }
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
        anyhow::bail!("listen address {ip} must be a unicast address on the management NIC");
    }
    Ok((iface.to_string(), format!("{ip}/{prefix}")))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NodeInstallSpec {
    node: String,
    /// Whole-disk OS target. Required unless `raid` is set.
    #[serde(default, alias = "os_disk")]
    os_disk: Option<String>,
    #[serde(default, alias = "data_disks")]
    data_disks: Vec<String>,
    /// Software RAID1 across both OS and data partitions on each member.
    #[serde(default)]
    raid: Option<NodeInstallRaid>,
    #[serde(default, alias = "run_controller")]
    run_controller: bool,
    #[serde(default, alias = "join_controllers")]
    join_controllers: Vec<String>,
    #[serde(alias = "storage_backend")]
    storage_backend: Option<String>,
    #[serde(alias = "data_disk_mode")]
    data_disk_mode: Option<String>,
    #[serde(alias = "lvm_vg_name")]
    lvm_vg_name: Option<String>,
    #[serde(alias = "lvm_lv_prefix")]
    lvm_lv_prefix: Option<String>,
    #[serde(alias = "zfs_pool_name")]
    zfs_pool_name: Option<String>,
    #[serde(alias = "zfs_dataset_prefix")]
    zfs_dataset_prefix: Option<String>,
    #[serde(default, alias = "disable_vxlan")]
    disable_vxlan: bool,
    #[serde(default = "default_dc_id", alias = "dc_id")]
    dc_id: String,
    hostname: Option<String>,
    #[serde(alias = "node_id")]
    node_id: Option<String>,
    #[serde(default = "default_true")]
    insecure: bool,
    /// Management NIC and address the installed node listens on. When set, the
    /// node certificate and controller address use this IP, not `node`.
    #[serde(default)]
    listen: Option<NodeInstallListen>,
}

fn default_dc_id() -> String {
    "DC1".to_string()
}
fn default_true() -> bool {
    true
}

pub async fn install_from_manifest(file: &str, config_path: &Path) -> Result<()> {
    let content = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    install_from_manifest_str(&content, config_path)
        .await
        .with_context(|| format!("parsing NodeInstall manifest {file}"))
}

pub async fn install_from_manifest_str(content: &str, config_path: &Path) -> Result<()> {
    eprintln!(
        "Warning: kind: NodeInstall is deprecated and will be removed in the next release; use kind: Node instead."
    );
    let manifest: NodeInstallManifest =
        serde_yaml::from_str(content).context("parsing NodeInstall manifest")?;

    let spec = &manifest.spec;
    let (os_disk, data_disks, raid_disks, os_partition_size) = resolve_install_disks(spec)?;
    let (listen_interface, listen_address) = validate_listen(
        spec.listen.as_ref().map(|l| l.interface.as_str()),
        spec.listen.as_ref().map(|l| l.address.as_str()),
    )?;

    let node_info = ConnectionInfo {
        address: spec.node.clone(),
        addresses: vec![spec.node.clone()],
        insecure: spec.insecure,
        tls_server_name: None,
        cert_pem: None,
        key_pem: None,
        ca_pem: None,
        cert: None,
        key: None,
        ca: None,
    };

    let controller_info = config::resolve_controller(config_path, &[], false, None, None).ok();

    let certs_dir = config::resolve_install_certs_dir(config_path)
        .unwrap_or_else(|_| config::default_cluster_certs_dir("default"));

    let node_id_from_manifest = spec
        .node_id
        .clone()
        .or_else(|| manifest.metadata.as_ref().and_then(|m| m.name.clone()));

    install(
        &node_info,
        controller_info.as_ref(),
        &os_disk,
        data_disks,
        raid_disks,
        &os_partition_size,
        &spec.join_controllers,
        spec.run_controller,
        spec.data_disk_mode.as_deref().unwrap_or("filesystem"),
        spec.storage_backend.as_deref(),
        spec.lvm_vg_name.as_deref(),
        spec.lvm_lv_prefix.as_deref(),
        spec.zfs_pool_name.as_deref(),
        spec.zfs_dataset_prefix.as_deref(),
        &certs_dir,
        spec.disable_vxlan,
        &spec.dc_id,
        spec.hostname.as_deref(),
        node_id_from_manifest.as_deref(),
        &listen_interface,
        &listen_address,
        None,
        config_path,
    )
    .await
}

fn resolve_install_disks(
    spec: &NodeInstallSpec,
) -> Result<(String, Vec<String>, Vec<String>, String)> {
    if let Some(raid) = &spec.raid {
        if raid.level != 1 {
            anyhow::bail!("NodeInstall raid.level must be 1 (got {})", raid.level);
        }
        if raid.disks.len() < 2 {
            anyhow::bail!(
                "NodeInstall raid.disks requires at least two members (got {})",
                raid.disks.len()
            );
        }
        if !spec.data_disks.is_empty() {
            anyhow::bail!("NodeInstall raid cannot be combined with dataDisks");
        }
        if spec
            .os_disk
            .as_ref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            anyhow::bail!("NodeInstall raid cannot be combined with osDisk");
        }
        let os_size = if raid.os_size.trim().is_empty() {
            default_os_size()
        } else {
            raid.os_size.trim().to_string()
        };
        return Ok((String::new(), Vec::new(), raid.disks.clone(), os_size));
    }

    let os_disk = spec
        .os_disk
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("NodeInstall requires osDisk or raid"))?;
    Ok((os_disk, spec.data_disks.clone(), Vec::new(), String::new()))
}

#[allow(clippy::too_many_arguments)]
pub async fn install(
    info: &ConnectionInfo,
    controller_info: Option<&ConnectionInfo>,
    os_disk: &str,
    data_disks: Vec<String>,
    raid_disks: Vec<String>,
    os_partition_size: &str,
    join_controllers: &[String],
    run_controller: bool,
    data_disk_mode: &str,
    storage_backend: Option<&str>,
    lvm_vg_name: Option<&str>,
    lvm_lv_prefix: Option<&str>,
    zfs_pool_name: Option<&str>,
    zfs_dataset_prefix: Option<&str>,
    certs_dir: &Path,
    disable_vxlan: bool,
    dc_id: &str,
    hostname: Option<&str>,
    node_id: Option<&str>,
    listen_interface: &str,
    listen_address: &str,
    management: Option<node_proto::NodeManagementConfig>,
    config_path: &Path,
) -> Result<()> {
    let join_controllers = validate_install_controller_mode(join_controllers, run_controller)?;
    let primary_controller = join_controllers.first().cloned().unwrap_or_default();

    // The installed node is dialed at its listen IP, so its certificate and the
    // controller address must name that IP. Without a listen address, keep the
    // host the install was sent to.
    let listen_ip = listen_address.split('/').next().unwrap_or_default();
    let mgmt_ip = management
        .as_ref()
        .map(|m| m.management_address.trim())
        .filter(|s| !s.is_empty());
    let node_host = if !listen_ip.is_empty() {
        listen_ip.to_string()
    } else if let Some(ip) = mgmt_ip {
        ip.to_string()
    } else {
        pki::host_from_address(&info.address).map_err(|e| anyhow::anyhow!("node address: {e}"))?
    };

    let effective_node_id = node_id
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string());

    let node_is_controller = run_controller;

    let install_pki = if node_is_controller {
        pki::load_install_pki(certs_dir, &node_host, true)
            .map_err(|e| anyhow::anyhow!("loading controller install PKI: {e}"))?
    } else {
        let ca_path = certs_dir.join("ca.crt");
        let ca_cert_pem = std::fs::read_to_string(&ca_path)
            .with_context(|| format!("reading {}", ca_path.display()))?;

        // For agent-only installs, ask the target controller to issue
        // the node bootstrap cert/key so cert issuance is tied to controller CA.
        // Use inline PEM data from the controller_info when available; fall back
        // to file paths from the certs_dir.
        let controller_conn = if let Some(ci) = controller_info {
            let has_inline = ci.cert_pem.is_some() && ci.key_pem.is_some() && ci.ca_pem.is_some();
            let has_files = ci.cert.is_some() && ci.key.is_some() && ci.ca.is_some();
            if has_inline || has_files {
                ConnectionInfo {
                    address: primary_controller.clone(),
                    addresses: join_controllers.clone(),
                    insecure: false,
                    tls_server_name: ci.tls_server_name.clone(),
                    cert_pem: ci.cert_pem.clone(),
                    key_pem: ci.key_pem.clone(),
                    ca_pem: ci.ca_pem.clone(),
                    cert: ci.cert.clone(),
                    key: ci.key.clone(),
                    ca: ci.ca.clone(),
                }
            } else {
                ConnectionInfo {
                    address: primary_controller.clone(),
                    addresses: join_controllers.clone(),
                    insecure: false,
                    tls_server_name: ci.tls_server_name.clone(),
                    cert_pem: None,
                    key_pem: None,
                    ca_pem: None,
                    cert: Some(certs_dir.join("kctl.crt").display().to_string()),
                    key: Some(certs_dir.join("kctl.key").display().to_string()),
                    ca: Some(certs_dir.join("ca.crt").display().to_string()),
                }
            }
        } else {
            ConnectionInfo {
                address: primary_controller.clone(),
                addresses: join_controllers.clone(),
                insecure: false,
                tls_server_name: None,
                cert_pem: None,
                key_pem: None,
                ca_pem: None,
                cert: Some(certs_dir.join("kctl.crt").display().to_string()),
                key: Some(certs_dir.join("kctl.key").display().to_string()),
                ca: Some(certs_dir.join("ca.crt").display().to_string()),
            }
        };

        let mut ctl = client::controller_client(&controller_conn)
            .await
            .with_context(|| {
                format!("connecting to controller {primary_controller} to issue bootstrap certs")
            })?;
        let bootstrap_node_id = effective_node_id
            .clone()
            .unwrap_or_else(|| format!("kcore-node-{node_host}"));
        let issued = ctl
            .issue_node_bootstrap_cert(controller_proto::IssueNodeBootstrapCertRequest {
                node_id: bootstrap_node_id.clone(),
                node_host: node_host.clone(),
            })
            .await
            .with_context(|| {
                format!("requesting node bootstrap cert from controller {primary_controller}")
            })?
            .into_inner();
        if !issued.success {
            anyhow::bail!(
                "controller refused bootstrap cert issuance: {}",
                issued.message
            );
        }

        pki::InstallPkiPayload {
            ca_cert_pem,
            node_cert_pem: issued.cert_pem,
            node_key_pem: issued.key_pem,
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
        }
    };

    let typed_storage_backend = storage_backend
        .map(storage_backend_to_proto)
        .unwrap_or(node_proto::StorageBackendType::Unspecified as i32);
    let mut client = client::node_admin_client(info).await?;
    let resp = client
        .install_to_disk(node_proto::InstallToDiskRequest {
            os_disk: os_disk.to_string(),
            data_disks,
            raid_disks,
            os_partition_size: os_partition_size.trim().to_string(),
            listen_interface: listen_interface.to_string(),
            listen_address: listen_address.to_string(),
            controller: primary_controller,
            controllers: join_controllers,
            run_controller,
            ca_cert_pem: install_pki.ca_cert_pem,
            node_cert_pem: install_pki.node_cert_pem,
            node_key_pem: install_pki.node_key_pem,
            controller_cert_pem: install_pki.controller_cert_pem,
            controller_key_pem: install_pki.controller_key_pem,
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            sub_ca_cert_pem: install_pki.sub_ca_cert_pem,
            sub_ca_key_pem: install_pki.sub_ca_key_pem,
            data_disk_mode: data_disk_mode.trim().to_string(),
            storage_backend: typed_storage_backend,
            lvm_vg_name: lvm_vg_name.unwrap_or("").trim().to_string(),
            lvm_lv_prefix: lvm_lv_prefix.unwrap_or("").trim().to_string(),
            zfs_pool_name: zfs_pool_name.unwrap_or("").trim().to_string(),
            zfs_dataset_prefix: zfs_dataset_prefix.unwrap_or("").trim().to_string(),
            disable_vxlan,
            dc_id: dc_id.trim().to_string(),
            hostname: hostname.unwrap_or("").trim().to_string(),
            node_id: effective_node_id.clone().unwrap_or_default(),
            secrets_key_hex: if run_controller {
                crate::commands::cluster::ensure_secrets_key(certs_dir).map_err(|e| {
                    anyhow::anyhow!("cluster secrets key required for controller install: {e:#}")
                })?
            } else {
                String::new()
            },
            management,
        })
        .await?
        .into_inner();

    if resp.accepted {
        println!("Install accepted: {}", resp.message);
        if run_controller {
            let new_addr = format!("{node_host}:9090");
            match crate::config::load_config(config_path) {
                Ok(mut cfg) => {
                    let ctx_name = cfg
                        .current_context
                        .clone()
                        .or_else(|| cfg.contexts.keys().next().cloned());
                    match ctx_name {
                        Some(name) => {
                            if let Some(ctx) = cfg.contexts.get_mut(&name) {
                                if !ctx.controllers.iter().any(|c| c == &new_addr) {
                                    ctx.controllers.push(new_addr.clone());
                                    match crate::config::save_config(config_path, &cfg) {
                                        Ok(()) => println!("Added {new_addr} to kctl controllers list in context '{name}'"),
                                        Err(e) => eprintln!("Warning: failed to save kctl config after adding controller: {e}"),
                                    }
                                }
                            }
                        }
                        None => eprintln!("Warning: no kctl context found; add {new_addr} to your config manually"),
                    }
                }
                Err(e) => {
                    eprintln!("Warning: could not load kctl config to add new controller: {e}")
                }
            }
        }
        Ok(())
    } else {
        anyhow::bail!("Install rejected: {}", resp.message);
    }
}

fn normalize_controller_endpoint(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.parse::<std::net::SocketAddr>().is_ok() {
        return trimmed.to_string();
    }
    if trimmed.starts_with('[') {
        return format!("{trimmed}:9090");
    }
    let colon_count = trimmed.chars().filter(|&c| c == ':').count();
    if colon_count > 1 {
        return format!("[{trimmed}]:9090");
    }
    if colon_count == 1 {
        return trimmed.to_string();
    }
    format!("{trimmed}:9090")
}

fn validate_install_controller_mode(
    join_controllers: &[String],
    run_controller: bool,
) -> Result<Vec<String>> {
    let normalized: Vec<String> = join_controllers
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| normalize_controller_endpoint(&v))
        .collect();
    let has_join = !normalized.is_empty();
    if !has_join && !run_controller {
        anyhow::bail!(
            "provide --join-controller <host:port> or --run-controller \
             (or both for a new controller joining an existing cluster)"
        );
    }
    Ok(normalized)
}

fn storage_backend_to_proto(value: &str) -> i32 {
    match value.trim().to_ascii_lowercase().as_str() {
        "filesystem" => node_proto::StorageBackendType::Filesystem as i32,
        "lvm" => node_proto::StorageBackendType::Lvm as i32,
        "zfs" => node_proto::StorageBackendType::Zfs as i32,
        "ceph" => node_proto::StorageBackendType::Ceph as i32,
        _ => node_proto::StorageBackendType::Unspecified as i32,
    }
}

pub async fn apply_nix(info: &ConnectionInfo, file: &str, rebuild: bool) -> Result<()> {
    let content = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;

    let mut client = client::node_admin_client(info).await?;
    let resp = client
        .apply_nix_config(node_proto::ApplyNixConfigRequest {
            configuration_nix: content,
            rebuild,
            apply_id: String::new(),
        })
        .await?
        .into_inner();

    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("Apply failed: {}", resp.message);
    }
}

pub async fn apply_disk_layout(
    info: &ConnectionInfo,
    file: &str,
    apply: bool,
    timeout_seconds: i32,
    rebuild: bool,
) -> Result<()> {
    let content = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    let mut client = client::node_admin_client(info).await?;
    let resp = client
        .apply_disk_layout(node_proto::ApplyDiskLayoutRequest {
            disk_layout_nix: content,
            apply,
            timeout_seconds,
            rebuild,
        })
        .await?
        .into_inner();
    if resp.success {
        println!("{}", resp.message);
        println!("disk management mode: {}", resp.mode);
        Ok(())
    } else if !resp.refusal_reason.is_empty() {
        anyhow::bail!(
            "disk layout apply refused (mode={}, reason={}): {}",
            resp.mode,
            resp.refusal_reason,
            resp.message
        )
    } else {
        anyhow::bail!(
            "disk layout apply failed (mode={}): {}",
            resp.mode,
            resp.message
        )
    }
}

pub async fn upload_image(
    info: &ConnectionInfo,
    file: &str,
    destination_name: Option<&str>,
    format: Option<&str>,
    image_sha256: Option<&str>,
) -> Result<()> {
    let mut f = tokio::fs::File::open(file)
        .await
        .with_context(|| format!("opening {file}"))?;
    let source_name = Path::new(file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();
    let detected = format
        .map(|f| f.to_string())
        .unwrap_or_else(|| infer_image_format_from_name(&source_name));
    if detected != "raw" && detected != "qcow2" {
        anyhow::bail!("image format must be raw or qcow2");
    }

    const CHUNK_SIZE: usize = 4 * 1024 * 1024;
    let (tx, rx) = tokio::sync::mpsc::channel::<node_proto::UploadImageChunk>(8);
    let source_name_clone = source_name.clone();
    let destination_name_clone = destination_name.unwrap_or("").to_string();
    let image_sha_clone = image_sha256.unwrap_or("").to_string();
    let detected_clone = detected.clone();
    tokio::spawn(async move {
        let mut first = true;
        loop {
            let mut buf = vec![0u8; CHUNK_SIZE];
            let read = match f.read(&mut buf).await {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("failed to read upload file chunk: {e}");
                    return;
                }
            };
            if read == 0 {
                if first {
                    let _ = tx
                        .send(node_proto::UploadImageChunk {
                            chunk_data: Vec::new(),
                            source_name: source_name_clone.clone(),
                            destination_name: destination_name_clone.clone(),
                            image_format: detected_clone.clone(),
                            image_sha256: image_sha_clone.clone(),
                        })
                        .await;
                }
                return;
            }
            buf.truncate(read);
            let msg = node_proto::UploadImageChunk {
                chunk_data: buf,
                source_name: if first {
                    source_name_clone.clone()
                } else {
                    String::new()
                },
                destination_name: if first {
                    destination_name_clone.clone()
                } else {
                    String::new()
                },
                image_format: if first {
                    detected_clone.clone()
                } else {
                    String::new()
                },
                image_sha256: if first {
                    image_sha_clone.clone()
                } else {
                    String::new()
                },
            };
            first = false;
            if tx.send(msg).await.is_err() {
                return;
            }
        }
    });

    let mut client = client::node_admin_client(info).await?;
    let resp = client
        .upload_image_stream(tonic::Request::new(ReceiverStream::new(rx)))
        .await?
        .into_inner();
    println!("Uploaded image to {}", resp.path);
    println!("  Size:   {}", client::format_bytes(resp.size_bytes));
    println!("  Format: {}", resp.image_format);
    println!("  SHA256: {}", resp.image_sha256);
    Ok(())
}

pub async fn check_vm_ssh_ready(
    info: &ConnectionInfo,
    vm_name: &str,
    network: Option<&str>,
    port: i32,
    timeout_ms: i32,
) -> Result<node_proto::CheckVmSshReadyResponse> {
    let mut client = client::node_admin_client(info).await?;
    let resp = client
        .check_vm_ssh_ready(node_proto::CheckVmSshReadyRequest {
            vm_name: vm_name.to_string(),
            network: network.unwrap_or("").to_string(),
            port,
            timeout_ms,
        })
        .await?
        .into_inner();
    Ok(resp)
}

fn infer_image_format_from_name(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".qcow2") || lower.ends_with(".qcow") {
        "qcow2".to_string()
    } else {
        "raw".to_string()
    }
}

fn print_node_vgpu(vgpu: &controller_proto::GetNodeVgpuResponse) {
    println!("\nvGPU host:");
    if !vgpu.enabled {
        println!("  disabled");
        return;
    }
    let cards = if vgpu.host_cards.is_empty() {
        "-".to_string()
    } else {
        vgpu.host_cards.join(", ")
    };
    let store = if vgpu.staged_store_path.is_empty() {
        "-".to_string()
    } else {
        vgpu.staged_store_path.clone()
    };
    let vendor = if vgpu.vendor.is_empty() {
        "nvidia"
    } else {
        vgpu.vendor.as_str()
    };
    let vfs = match (vgpu.num_vfs, vendor) {
        (0, "nvidia") => "all".to_string(),
        (0, _) => "per card".to_string(),
        (count, _) => count.to_string(),
    };
    println!("  enabled");
    println!("  Vendor:     {vendor}");
    println!("  Host cards: {cards}");
    println!("  VFs:        {vfs}");
    if vendor == "nvidia" {
        println!(
            "  Manager:    {} ({})",
            vgpu.manager_file, vgpu.manager_version
        );
        println!("  Store path: {store}");
    }
}

pub async fn vgpu_show(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let vgpu = client
        .get_node_vgpu(controller_proto::GetNodeVgpuRequest {
            node_id: node_id.to_string(),
        })
        .await?
        .into_inner();
    println!("node {node_id}");
    print_node_vgpu(&vgpu);
    Ok(())
}

#[derive(Debug)]
pub struct VgpuEnable {
    pub node_id: String,
    pub vendor: String,
    pub host_cards: Vec<String>,
    pub num_vfs: i32,
    pub url: Option<String>,
    pub sha256: Option<String>,
    pub file: Option<String>,
    pub version: String,
}

impl VgpuEnable {
    fn into_request(self) -> Result<controller_proto::ConfigureNodeVgpuRequest> {
        let vendor = kcore_gpu::VgpuVendor::parse(&self.vendor).map_err(anyhow::Error::msg)?;
        let manager = if vendor.splits_evenly() {
            for card in &self.host_cards {
                let (address, count) =
                    kcore_gpu::parse_split_card(card).map_err(anyhow::Error::msg)?;
                if count.unwrap_or(self.num_vfs) < 1 {
                    anyhow::bail!(
                        "{address}: give {} cards a count with --num-vfs or {address}=N",
                        vendor.as_str()
                    );
                }
            }
            if self.url.is_some() || self.sha256.is_some() || self.file.is_some() {
                anyhow::bail!(
                    "--url, --sha256, and --file stage the NVIDIA manager; {} cards do not use them",
                    vendor.as_str()
                );
            }
            None
        } else {
            let (Some(url), Some(sha256), Some(file)) = (self.url, self.sha256, self.file) else {
                anyhow::bail!("NVIDIA vGPU needs --url, --sha256, and --file for the manager");
            };
            Some(controller_proto::VgpuManager {
                url,
                sha256,
                file,
                version: self.version,
            })
        };
        Ok(controller_proto::ConfigureNodeVgpuRequest {
            node_id: self.node_id,
            enabled: true,
            host_cards: self.host_cards,
            num_vfs: self.num_vfs,
            manager,
            vendor: vendor.as_str().to_string(),
        })
    }
}

pub async fn vgpu_enable(info: &ConnectionInfo, enable: VgpuEnable, reboot: bool) -> Result<()> {
    let node_id = enable.node_id.clone();
    let node_id = node_id.as_str();
    let request = enable.into_request()?;
    let mut client = client::controller_client(info).await?;
    let resp = client.configure_node_vgpu(request).await?.into_inner();
    if !resp.success {
        anyhow::bail!("{}", resp.message);
    }
    println!("{}", resp.message);
    if !resp.store_path.is_empty() {
        println!("store path: {}", resp.store_path);
    }
    if resp.reboot_required {
        if reboot {
            println!("reboot required; scheduling it");
            reboot_node(&mut client, node_id, false).await?;
        } else {
            println!("reboot required; run `kctl node reboot {node_id}` before creating vGPU VMs");
        }
    }
    Ok(())
}

pub async fn vgpu_disable(info: &ConnectionInfo, node_id: &str) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .configure_node_vgpu(controller_proto::ConfigureNodeVgpuRequest {
            node_id: node_id.to_string(),
            enabled: false,
            ..Default::default()
        })
        .await?
        .into_inner();
    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("{}", resp.message)
    }
}

pub async fn reboot(info: &ConnectionInfo, node_id: &str, force: bool) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    reboot_node(&mut client, node_id, force).await
}

async fn reboot_node(
    client: &mut controller_proto::controller_client::ControllerClient<crate::client::MetaChannel>,
    node_id: &str,
    force: bool,
) -> Result<()> {
    let resp = client
        .reboot_node(controller_proto::RebootNodeRequest {
            node_id: node_id.to_string(),
            force,
        })
        .await?
        .into_inner();
    if resp.success {
        println!("{}", resp.message);
        Ok(())
    } else {
        anyhow::bail!("{}", resp.message)
    }
}

pub async fn apply_vgpu_from_file(info: &ConnectionInfo, file: &str) -> Result<()> {
    let content = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    let doc: serde_yaml::Value =
        serde_yaml::from_str(&content).context("invalid NodeVgpu manifest")?;
    let node_id = doc["metadata"]["name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .context("NodeVgpu metadata.name is required")?
        .to_string();
    let enabled = doc["spec"]["enabled"].as_bool().unwrap_or(true);
    if !enabled {
        return vgpu_disable(info, &node_id).await;
    }
    vgpu_enable(info, vgpu_enable_from_manifest(node_id, &doc)?, true).await
}

fn vgpu_enable_from_manifest(node_id: String, doc: &serde_yaml::Value) -> Result<VgpuEnable> {
    let spec = &doc["spec"];
    let host_cards = yaml_strings(spec, &["hostCards", "host_cards"]);
    if host_cards.is_empty() {
        anyhow::bail!("spec.hostCards must name at least one PCI address");
    }
    let num_vfs = spec["numVfs"]
        .as_i64()
        .or_else(|| spec["num_vfs"].as_i64())
        .unwrap_or(0) as i32;
    let manager = &spec["manager"];
    let manager_field = |key: &str| {
        yaml_str(manager, &[key]).with_context(|| format!("spec.manager.{key} is required"))
    };
    let vendor = yaml_str(spec, &["vendor"]).unwrap_or_else(|| "nvidia".to_string());
    let split = kcore_gpu::VgpuVendor::parse(&vendor)
        .map_err(anyhow::Error::msg)?
        .splits_evenly();
    let (url, sha256, file) = if split {
        (None, None, None)
    } else {
        (
            Some(manager_field("url")?),
            Some(manager_field("sha256")?),
            Some(manager_field("file")?),
        )
    };
    Ok(VgpuEnable {
        node_id,
        vendor,
        host_cards,
        num_vfs,
        url,
        sha256,
        file,
        version: yaml_str(manager, &["version"]).unwrap_or_else(|| "595.91.04".to_string()),
    })
}

fn yaml_str(value: &serde_yaml::Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(|item| item.as_str())
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
    })
}

fn yaml_strings(value: &serde_yaml::Value, keys: &[&str]) -> Vec<String> {
    for key in keys {
        if let Some(seq) = value.get(*key).and_then(|item| item.as_sequence()) {
            return seq
                .iter()
                .filter_map(|item| item.as_str().map(|s| s.trim().to_string()))
                .filter(|item| !item.is_empty())
                .collect();
        }
        if let Some(one) = value.get(*key).and_then(|item| item.as_str()) {
            let one = one.trim();
            if !one.is_empty() {
                return vec![one.to_string()];
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::{validate_install_controller_mode, vgpu_enable_from_manifest, VgpuEnable};

    fn manifest(spec: &str) -> serde_yaml::Value {
        serde_yaml::from_str(&format!(
            "kind: NodeVgpu\nmetadata:\n  name: node-1\nspec:\n{spec}"
        ))
        .unwrap()
    }

    #[test]
    fn shipped_vgpu_examples_build_requests() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/vgpu");
        let mut vendors = Vec::new();
        for vendor in ["nvidia", "intel", "amd"] {
            let path = format!("{dir}/{vendor}-host.yaml");
            let doc: serde_yaml::Value =
                serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let request = vgpu_enable_from_manifest("node-1".into(), &doc)
                .unwrap_or_else(|e| panic!("{path}: {e:#}"))
                .into_request()
                .unwrap_or_else(|e| panic!("{path}: {e:#}"));
            vendors.push(request.vendor);
        }
        assert_eq!(vendors, ["nvidia", "intel", "amd"]);
    }

    #[test]
    fn intel_manifest_needs_no_manager() {
        let doc = manifest("  vendor: intel\n  hostCards: [\"0000:03:00.0\"]\n  numVfs: 2\n");
        let request = vgpu_enable_from_manifest("node-1".into(), &doc)
            .unwrap()
            .into_request()
            .unwrap();
        assert_eq!(request.vendor, "intel");
        assert_eq!(request.num_vfs, 2);
        assert!(request.manager.is_none());
    }

    #[test]
    fn manifest_without_vendor_is_nvidia_and_needs_the_manager() {
        let doc = manifest("  hostCards: [\"0000:61:00.0\"]\n");
        let err = vgpu_enable_from_manifest("node-1".into(), &doc).unwrap_err();
        assert!(err.to_string().contains("spec.manager.url"), "{err}");
    }

    #[test]
    fn split_vendor_requires_a_vf_count_and_refuses_manager_flags() {
        let enable = |num_vfs, url: Option<&str>| VgpuEnable {
            node_id: "node-1".into(),
            vendor: "amd".into(),
            host_cards: vec!["0000:c3:00.0".into()],
            num_vfs,
            url: url.map(str::to_string),
            sha256: None,
            file: None,
            version: "595.91.04".into(),
        };
        assert!(enable(0, None).into_request().is_err());
        let mut per_card = enable(0, None);
        per_card.host_cards = vec!["0000:c3:00.0=4".into(), "0000:c4:00.0=6".into()];
        assert!(per_card.into_request().is_ok());
        let mut partly = enable(0, None);
        partly.host_cards = vec!["0000:c3:00.0=4".into(), "0000:c4:00.0".into()];
        assert!(partly.into_request().is_err());
        assert!(enable(4, Some("https://x/y.run")).into_request().is_err());
        assert_eq!(enable(4, None).into_request().unwrap().vendor, "amd");
    }

    #[test]
    fn validate_install_mode_rejects_neither() {
        let err = validate_install_controller_mode(&[], false).expect_err("should fail");
        assert!(err.to_string().contains("provide --join-controller"));
    }

    #[test]
    fn validate_install_mode_accepts_both() {
        let join = validate_install_controller_mode(&["192.168.1.10:9090".to_string()], true)
            .expect("should pass when both flags are set");
        assert_eq!(join, vec!["192.168.1.10:9090"]);
    }

    #[test]
    fn validate_install_mode_accepts_join_only() {
        let join = validate_install_controller_mode(&[" 192.168.1.10:9090 ".to_string()], false)
            .expect("should pass");
        assert_eq!(join, vec!["192.168.1.10:9090"]);
    }

    #[test]
    fn validate_install_mode_accepts_run_controller_only() {
        let join = validate_install_controller_mode(&[], true).expect("should pass");
        assert!(join.is_empty());
    }

    #[test]
    fn validate_install_mode_normalizes_port() {
        let join = validate_install_controller_mode(
            &["192.168.1.10".to_string(), "10.0.0.5:7777".to_string()],
            false,
        )
        .expect("should pass");
        assert_eq!(join, vec!["192.168.1.10:9090", "10.0.0.5:7777"]);
    }

    #[test]
    fn infer_image_format_from_name_handles_qcow2_and_raw() {
        assert_eq!(super::infer_image_format_from_name("debian.qcow2"), "qcow2");
        assert_eq!(super::infer_image_format_from_name("disk.raw"), "raw");
        assert_eq!(super::infer_image_format_from_name("disk.img"), "raw");
    }

    #[test]
    fn storage_backend_to_proto_maps_supported_values() {
        assert_eq!(
            super::storage_backend_to_proto("filesystem"),
            super::node_proto::StorageBackendType::Filesystem as i32
        );
        assert_eq!(
            super::storage_backend_to_proto("lvm"),
            super::node_proto::StorageBackendType::Lvm as i32
        );
        assert_eq!(
            super::storage_backend_to_proto("zfs"),
            super::node_proto::StorageBackendType::Zfs as i32
        );
        assert_eq!(
            super::storage_backend_to_proto(""),
            super::node_proto::StorageBackendType::Unspecified as i32
        );
    }

    #[test]
    fn nodeinstall_manifest_parses_camel_case() {
        let yaml = r#"
kind: NodeInstall
metadata:
  name: kvm-node-107
spec:
  node: 192.168.40.107:9091
  osDisk: /dev/sda
  dataDisks:
    - /dev/sdb
  runController: true
  storageBackend: lvm
  lvmVgName: vg_kcore
  dcId: DC1
  insecure: true
"#;
        let manifest: super::NodeInstallManifest =
            serde_yaml::from_str(yaml).expect("parse camelCase");
        assert_eq!(manifest.spec.node, "192.168.40.107:9091");
        assert_eq!(manifest.spec.os_disk.as_deref(), Some("/dev/sda"));
        assert_eq!(manifest.spec.data_disks, vec!["/dev/sdb"]);
        assert!(manifest.spec.run_controller);
        assert_eq!(manifest.spec.storage_backend.as_deref(), Some("lvm"));
        assert_eq!(manifest.spec.lvm_vg_name.as_deref(), Some("vg_kcore"));
        assert_eq!(manifest.spec.dc_id, "DC1");
        assert!(manifest.spec.insecure);
        assert_eq!(
            manifest.metadata.as_ref().unwrap().name.as_deref(),
            Some("kvm-node-107")
        );
    }

    #[test]
    fn nodeinstall_manifest_parses_snake_case() {
        let yaml = r#"
kind: NodeInstall
spec:
  node: 10.0.0.5:9091
  os_disk: /dev/nvme0n1
  run_controller: false
  join_controllers:
    - 10.0.0.1:9090
  storage_backend: zfs
  zfs_pool_name: tank0
  dc_id: DC2
  disable_vxlan: true
"#;
        let manifest: super::NodeInstallManifest =
            serde_yaml::from_str(yaml).expect("parse snake_case");
        assert_eq!(manifest.spec.os_disk.as_deref(), Some("/dev/nvme0n1"));
        assert!(!manifest.spec.run_controller);
        assert_eq!(manifest.spec.join_controllers, vec!["10.0.0.1:9090"]);
        assert_eq!(manifest.spec.storage_backend.as_deref(), Some("zfs"));
        assert_eq!(manifest.spec.zfs_pool_name.as_deref(), Some("tank0"));
        assert_eq!(manifest.spec.dc_id, "DC2");
        assert!(manifest.spec.disable_vxlan);
    }

    #[test]
    fn nodeinstall_manifest_defaults() {
        let yaml = r#"
kind: NodeInstall
spec:
  node: 10.0.0.5:9091
  osDisk: /dev/sda
  runController: true
"#;
        let manifest: super::NodeInstallManifest =
            serde_yaml::from_str(yaml).expect("parse defaults");
        assert_eq!(manifest.spec.dc_id, "DC1");
        assert!(manifest.spec.insecure);
        assert!(manifest.spec.data_disks.is_empty());
        assert!(manifest.spec.join_controllers.is_empty());
        assert!(!manifest.spec.disable_vxlan);
        assert!(manifest.spec.storage_backend.is_none());
    }

    #[test]
    fn nodeinstall_manifest_parses_raid() {
        let yaml = r#"
kind: NodeInstall
metadata:
  name: pmv1c7xs-waw1
spec:
  node: 203.0.113.10:9091
  runController: true
  raid:
    level: 1
    osSize: 100G
    disks:
      - /dev/nvme0n1
      - /dev/nvme1n1
"#;
        let manifest: super::NodeInstallManifest = serde_yaml::from_str(yaml).expect("parse raid");
        let (os, data, raid, size) = super::resolve_install_disks(&manifest.spec).unwrap();
        assert!(os.is_empty());
        assert!(data.is_empty());
        assert_eq!(raid, vec!["/dev/nvme0n1", "/dev/nvme1n1"]);
        assert_eq!(size, "100G");
    }

    #[test]
    fn nodeinstall_raid_rejects_data_disks() {
        let yaml = r#"
kind: NodeInstall
spec:
  node: 10.0.0.5:9091
  dataDisks:
    - /dev/sdb
  raid:
    level: 1
    disks:
      - /dev/nvme0n1
      - /dev/nvme1n1
"#;
        let manifest: super::NodeInstallManifest = serde_yaml::from_str(yaml).expect("parse");
        let err = super::resolve_install_disks(&manifest.spec).unwrap_err();
        assert!(format!("{err:#}").contains("dataDisks"));
    }

    #[test]
    fn nodeinstall_manifest_parses_listen() {
        let yaml = r#"
kind: NodeInstall
spec:
  node: 203.0.113.10:9091
  raid:
    level: 1
    disks: [/dev/nvme0n1, /dev/nvme1n1]
  listen:
    interface: eth1
    address: 198.51.100.2/24
"#;
        let manifest: super::NodeInstallManifest =
            serde_yaml::from_str(yaml).expect("parse listen");
        let listen = manifest.spec.listen.as_ref().expect("listen set");
        assert_eq!(listen.interface, "eth1");
        let (iface, addr) = super::validate_listen(
            Some(listen.interface.as_str()),
            Some(listen.address.as_str()),
        )
        .expect("valid listen");
        assert_eq!(iface, "eth1");
        assert_eq!(addr, "198.51.100.2/24");
    }

    #[test]
    fn nodeinstall_listen_is_optional() {
        let yaml = r#"
kind: NodeInstall
spec:
  node: 10.0.0.5:9091
  osDisk: /dev/sda
"#;
        let manifest: super::NodeInstallManifest = serde_yaml::from_str(yaml).expect("parse");
        assert!(manifest.spec.listen.is_none());
        assert_eq!(
            super::validate_listen(None, None).expect("unset"),
            (String::new(), String::new())
        );
    }

    #[test]
    fn nodeinstall_rejects_unknown_listen_fields() {
        let yaml = r#"
kind: NodeInstall
spec:
  node: 10.0.0.5:9091
  osDisk: /dev/sda
  listen:
    interface: eth1
    address: 198.51.100.2/24
    port: 9999
"#;
        let err = serde_yaml::from_str::<super::NodeInstallManifest>(yaml).unwrap_err();
        assert!(format!("{err:#}").contains("unknown field"), "{err:#}");
    }

    #[test]
    fn validate_listen_rejects_bad_input() {
        // Only one half of the pair.
        assert!(super::validate_listen(Some("eth1"), None).is_err());
        assert!(super::validate_listen(None, Some("198.51.100.2/24")).is_err());
        // Empty values from an empty `listen:` block.
        assert!(super::validate_listen(Some(""), Some("")).is_err());
        // NIC names that would be unsafe to write into NixOS config.
        assert!(super::validate_listen(Some("eth1\"; x"), Some("198.51.100.2/24")).is_err());
        assert!(
            super::validate_listen(Some("averyveryverylongname"), Some("198.51.100.2/24")).is_err()
        );
        // Not CIDR, bad octets, bad prefix, non-unicast.
        assert!(super::validate_listen(Some("eth1"), Some("198.51.100.2")).is_err());
        assert!(super::validate_listen(Some("eth1"), Some("10.10.5.300/24")).is_err());
        assert!(super::validate_listen(Some("eth1"), Some("198.51.100.2/0")).is_err());
        assert!(super::validate_listen(Some("eth1"), Some("198.51.100.2/33")).is_err());
        assert!(super::validate_listen(Some("eth1"), Some("0.0.0.0/24")).is_err());
        assert!(super::validate_listen(Some("eth1"), Some("127.0.0.1/8")).is_err());
        assert!(super::validate_listen(Some("eth1"), Some("fd00::2/64")).is_err());
    }

    #[test]
    fn nodeinstall_rejects_unknown_spec_fields() {
        let yaml = r#"
kind: NodeInstall
spec:
  node: 10.0.0.5:9091
  osDisk: /dev/sda
  notARealField: true
"#;
        let err = serde_yaml::from_str::<super::NodeInstallManifest>(yaml).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown field"), "unexpected error: {msg}");
    }
}
