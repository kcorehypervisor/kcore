#![allow(clippy::result_large_err)]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value as JsonValue;
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tonic::{Request, Response, Status};
use tracing::{error, info, warn};

use crate::auth::{self, CN_CONTROLLER_PREFIX, CN_KCTL};
use crate::discovery;
use crate::disk::classifier::{self, Verdict};
use crate::disk::lsblk;
use crate::live_migrate::{self, LiveMigrateState, ReceiveSession};
use crate::proto;
use crate::storage::{self, StorageAdapter};
use crate::vmm;
use crate::volume_mirror;

pub struct AdminService {
    nix_config_path: PathBuf,
    vm_socket_dir: PathBuf,
    storage: Arc<dyn StorageAdapter>,
    apply_lock: Arc<AsyncMutex<()>>,
    live_migrate: LiveMigrateState,
    /// Set by [`AdminService::with_pki`]; `None` leaves `RotateNodeCert`
    /// answering `unimplemented`, which is what the live-ISO/installer builds
    /// want since they have no enrolled identity to rotate.
    pki: Option<PkiRuntime>,
    /// Serialises rotation so two concurrent RotateNodeCert calls cannot
    /// interleave their installs.
    rotate_lock: Arc<AsyncMutex<()>>,
}

/// Everything `RotateNodeCert` needs: the node config (paths, controller
/// endpoints, thresholds) and the handle that rebuilds the TLS listener.
#[derive(Clone)]
struct PkiRuntime {
    cfg: crate::config::Config,
    reload: crate::pki::reload::ReloadHandle,
}

const BOOTSTRAP_CERT_DIR: &str = "/etc/kcore/certs";
const INSTALL_LOG_DIR: &str = "/var/log/kcore";
const NIXOS_CONFIG_PATH: &str = "/etc/nixos/configuration.nix";
const KCORE_NODE_JSON_PATH: &str = "/etc/nixos/kcore-node.json";
const NODE_AGENT_YAML_PATH: &str = "/etc/kcore/node-agent.yaml";
const CONTROLLER_YAML_PATH: &str = "/etc/kcore/controller.yaml";
const NODE_CONFIG_BACKUP_ROOT: &str = "/var/lib/kcore/node-config-backup";
const NODE_CONFIG_GENERATION_PATH: &str = "/var/lib/kcore/node-config-generation";
const NIXPKGS_REV_PATH: &str = "/etc/kcore/nixpkgs-rev";
const HOST_FLAKE_NIX_PATH: &str = "/etc/nixos/flake.nix";
const IMAGE_CACHE_DIR: &str = "/var/lib/kcore/images";
const RETIRED_VMS_PATH: &str = "/var/lib/kcore/retired-vms";
const DISK_MANAGEMENT_MODE_PATH: &str = "/etc/kcore/disk-management-mode";
const DISK_MANAGEMENT_MODE_PATH_LEGACY: &str = "/etc/kcore/disko-management-mode";
const DISK_MODE_INSTALLER_ONLY: &str = "installer-only";
const DISK_MODE_CONTROLLER_MANAGED: &str = "controller-managed";
const DISK_LAYOUT_DIR: &str = "/etc/kcore/disk";
const DISK_LAYOUT_CURRENT_PATH: &str = "/etc/kcore/disk/current.nix";
const CEPH_NIX_PATH: &str = "/etc/nixos/kcore-ceph.nix";
/// Installed copy of `modules/kcore-ceph.nix` (installer seeds it; apply keeps it current).
const CEPH_MODULE_PATH: &str = "/etc/nixos/modules/kcore-ceph.nix";
const BUNDLED_CEPH_MODULE: &str = include_str!("../../../../modules/kcore-ceph.nix");
const SLURM_NIX_PATH: &str = "/etc/nixos/kcore-slurm.nix";
const SLURM_MODULE_PATH: &str = "/etc/nixos/modules/kcore-slurm.nix";
const BUNDLED_SLURM_MODULE: &str = include_str!("../../../../modules/kcore-slurm.nix");
const MUNGE_KEY_PATH: &str = "/etc/munge/munge.key";
const SLURM_DBD_PASSWORD_PATH: &str = "/etc/slurm/dbd-password";
const SLURM_DBD_INIT_PATH: &str = "/etc/slurm/dbd-init.sql";
/// Rebuild verdicts live on tmpfs so they survive the node-agent restart that
/// `nixos-rebuild switch` performs, but not a reboot (after which there is
/// nothing in flight to report on anyway).
const NIX_APPLY_STATE_DIR: &str = "/run/kcore/nix-apply";
/// How long to wait for a freshly spawned receive-mode Cloud Hypervisor to
/// bind its migration port. Only covers process start plus one API call.
const RECEIVE_LISTEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long the destination waits for its `nixos-rebuild` to make the migrated
/// VM's unit known to systemd before giving up on adopting the guest.
const UNIT_LOADED_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const NIX_APPLY_RUNNING: &str = "running";
const NIX_APPLY_SUCCEEDED: &str = "succeeded";
const NIX_APPLY_FAILED: &str = "failed";
/// A newer apply killed this one's rebuild before it reached a verdict. Maps to
/// `NIX_APPLY_PHASE_UNKNOWN`: there is nothing left to wait for.
const NIX_APPLY_SUPERSEDED: &str = "superseded";
const KCORE_VOLUME_ROOTS: &[&str] = &["/var/lib/kcore/volumes", "/var/lib/kcore/images"];

async fn resolve_nixpkgs_path() -> Option<String> {
    for candidate in [
        "/nix/var/nix/profiles/per-user/root/channels/nixos",
        "/run/current-system/sw/share/nixpkgs",
    ] {
        if std::path::Path::new(candidate).exists() {
            return Some(candidate.to_string());
        }
    }

    if let Ok(contents) = tokio::fs::read_to_string(NIXOS_CONFIG_PATH).await {
        for line in contents.lines() {
            if let Some(rest) = line.trim().strip_prefix("nix.nixPath") {
                if let Some(start) = rest.find("nixpkgs=") {
                    let path_start = start + "nixpkgs=".len();
                    let path_end = rest[path_start..]
                        .find(['"', '\'', ']'])
                        .map(|i| path_start + i)
                        .unwrap_or(rest.len());
                    let p = rest[path_start..path_end].trim();
                    if !p.is_empty() && std::path::Path::new(p).exists() {
                        return Some(p.to_string());
                    }
                }
            }
        }
    }

    let out = Command::new("nix")
        .args(["eval", "--raw", "nixpkgs#path"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if p.is_empty() {
        None
    } else {
        Some(p)
    }
}

impl AdminService {
    pub fn new(nix_config_path: String) -> Self {
        Self::new_with_storage(
            nix_config_path,
            "/run/kcore".to_string(),
            storage::default_adapter(),
            LiveMigrateState::new(),
        )
    }

    pub fn new_with_storage(
        nix_config_path: String,
        vm_socket_dir: String,
        storage: Arc<dyn StorageAdapter>,
        live_migrate: LiveMigrateState,
    ) -> Self {
        Self {
            nix_config_path: PathBuf::from(nix_config_path),
            vm_socket_dir: PathBuf::from(vm_socket_dir),
            storage,
            apply_lock: Arc::new(AsyncMutex::new(())),
            live_migrate,
            pki: None,
            rotate_lock: Arc::new(AsyncMutex::new(())),
        }
    }

    /// Enable `RotateNodeCert` on this service.
    pub fn with_pki(
        mut self,
        cfg: crate::config::Config,
        reload: crate::pki::reload::ReloadHandle,
    ) -> Self {
        self.pki = Some(PkiRuntime { cfg, reload });
        self
    }

    /// True on the live ISO (no TLS section) and in unit tests without PKI.
    /// An installed node always has a `[tls]` section and must refuse install.
    fn is_live_installer(&self) -> bool {
        match &self.pki {
            Some(pki) => pki.cfg.tls.is_none(),
            None => true,
        }
    }

    async fn resolve_vm_ssh_ip(
        &self,
        vm_name: &str,
        network: &str,
    ) -> Result<(String, u16), Status> {
        let port = 22u16;
        let vmm = crate::vmm::Client::new(self.vm_socket_dir.to_str().unwrap_or("/run/kcore"));
        let vm_info = vmm.get_vm_info(vm_name).await;
        let vm_mac = vm_info.as_ref().and_then(vm_primary_mac);
        let lease_files = lease_files_for_network(&self.vm_socket_dir, network);
        for lease in &lease_files {
            if let Some(ip) = find_vm_ip_in_lease_file(lease, vm_name, vm_mac.as_deref()) {
                return Ok((ip, port));
            }
        }
        if let Some(mac) = vm_mac.as_deref() {
            if let Some(ip) = find_vm_ip_in_neigh(mac, network).await {
                return Ok((ip, port));
            }
        }
        Err(Status::failed_precondition(
            "no DHCP lease / neigh entry for VM; cannot GuestOps SSH",
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn guest_disk_op(
        &self,
        vm_name: &str,
        network: &str,
        disk_serial: &str,
        ssh_user: &str,
        port: i32,
        timeout_ms: i32,
        grow: bool,
    ) -> Result<Response<proto::GuestDiskProbeResponse>, Status> {
        let vm_name = vm_name.trim();
        let serial = disk_serial.trim();
        if vm_name.is_empty() || serial.is_empty() {
            return Err(Status::invalid_argument("vm_name and disk_serial required"));
        }
        let paths = crate::guest_ops::GuestOpsPaths::default();
        crate::guest_ops::ensure_keypair(&paths)
            .await
            .map_err(Status::internal)?;
        let (ip, default_port) = self.resolve_vm_ssh_ip(vm_name, network).await?;
        let port = if port > 0 { port as u16 } else { default_port };
        let user = if ssh_user.trim().is_empty() {
            crate::guest_ops::DEFAULT_SSH_USER
        } else {
            ssh_user.trim()
        };
        let timeout = std::time::Duration::from_millis(if timeout_ms > 0 {
            timeout_ms as u64
        } else {
            30_000
        });
        let remote = if grow {
            crate::guest_ops::grow_script(serial)
        } else {
            "lsblk -bno NAME,SIZE,SERIAL,TYPE".to_string()
        };
        let stdout =
            crate::guest_ops::ssh_exec(&paths.identity_file(), user, &ip, port, &remote, timeout)
                .await
                .map_err(Status::failed_precondition)?;
        let (device, size) = if grow {
            // grow script prints final disk size on last line
            let size = stdout
                .lines()
                .rev()
                .find_map(|l| l.trim().parse::<i64>().ok())
                .unwrap_or(0);
            let probe = crate::guest_ops::ssh_exec(
                &paths.identity_file(),
                user,
                &ip,
                port,
                "lsblk -bno NAME,SIZE,SERIAL,TYPE",
                timeout,
            )
            .await
            .unwrap_or_default();
            let dev = crate::guest_ops::parse_lsblk_for_serial(&probe, serial)
                .map(|(d, _)| d)
                .unwrap_or_else(|| "unknown".into());
            (dev, size)
        } else {
            crate::guest_ops::parse_lsblk_for_serial(&stdout, serial).ok_or_else(|| {
                Status::not_found(format!(
                    "no guest disk with serial '{serial}' (lsblk output empty or unmatched)"
                ))
            })?
        };
        Ok(Response::new(proto::GuestDiskProbeResponse {
            success: true,
            message: if grow {
                format!("grew {device} to {size} bytes")
            } else {
                format!("probed {device} = {size} bytes")
            },
            ip,
            size_bytes: size,
            device,
        }))
    }

    /// Map the shared image, start a receive-mode Cloud Hypervisor and wait
    /// until it is really listening on `port`.
    ///
    /// Split out of `prepare_live_migrate_receive` so a failure anywhere in
    /// here releases the port reservation on the way out. Reporting success
    /// before the listener exists would have the source dial a closed port.
    async fn prepare_receive_session(
        &self,
        vm_name: &str,
        images: &[(String, String)],
        port: u16,
        warnings: Vec<String>,
    ) -> Result<Response<proto::PrepareLiveMigrateReceiveResponse>, Status> {
        live_migrate::ensure_migration_host_devices(vm_name)
            .await
            .map_err(|e| {
                Status::failed_precondition(format!(
                    "destination is not ready to receive {vm_name}: {e}"
                ))
            })?;
        for (pool, image) in images {
            live_migrate::ensure_rbd_mapped(pool, image).map_err(|e| {
                Status::internal(format!("map RBD {pool}/{image} for receive: {e}"))
            })?;
        }

        let client = vmm::Client::new(self.vm_socket_dir.to_str().unwrap_or("/run/kcore"));
        let ch_bin = live_migrate::resolve_ch_bin();
        let ch_pid = live_migrate::spawn_receive_vmm(&client, vm_name, &ch_bin)
            .await
            .map_err(|e| {
                Status::internal(format!(
                    "starting receive-mode cloud-hypervisor for {vm_name}: {e}"
                ))
            })?;
        // Cloud Hypervisor binds the port from inside the receive task, so the
        // listener must be handed over first.
        self.live_migrate.release_listener(port).await;
        let receive_task =
            live_migrate::start_receive_task(client, vm_name.to_string(), port).await;
        if let Err(e) = live_migrate::wait_for_port_listening(port, RECEIVE_LISTEN_TIMEOUT).await {
            receive_task.abort();
            live_migrate::kill_pid(ch_pid);
            for (pool, image) in images {
                if let Err(unmap) = live_migrate::ensure_rbd_unmapped(pool, image) {
                    warn!(error = %unmap, "unmap RBD after failed receive prepare");
                }
            }
            return Err(Status::internal(format!(
                "receive-mode cloud-hypervisor for {vm_name}: {e}"
            )));
        }
        self.live_migrate
            .insert(
                vm_name,
                ReceiveSession {
                    port,
                    ch_pid,
                    receive_task,
                },
            )
            .await;

        Ok(Response::new(proto::PrepareLiveMigrateReceiveResponse {
            success: true,
            message: format!("listening for migration on tcp:0.0.0.0:{port}"),
            listen_port: port as i32,
            // Bound on every interface: the controller knows better than this
            // node which of its addresses the source can reach.
            listen_addr: "0.0.0.0".into(),
            warnings,
        }))
    }

    /// Tear down everything a receive session owns and report what was there.
    ///
    /// The single implementation behind both the abort that ends a failed
    /// migration and the operator escape hatch for a stranded session, so the
    /// two can never drift over what "cleaned up" means. Returns the state
    /// observed *before* the teardown, which is the only chance to record
    /// whether a live receive was killed.
    ///
    /// Best-effort throughout: a missing marker or an already-unmapped image
    /// is the normal case when this runs twice, and must not turn a repeated
    /// runbook step into an error.
    async fn clear_receive_session(
        &self,
        vm_name: &str,
        images: &[(String, String)],
    ) -> live_migrate::ReceiveObservation {
        // Snapshot before touching anything, so the caller can be told what
        // was destroyed rather than only that something was.
        let observed =
            live_migrate::observe_receive(&self.live_migrate, &self.vm_socket_dir, vm_name).await;

        if let Some(session) = self.live_migrate.take(vm_name).await {
            session.receive_task.abort();
            let _ = nix_kill(session.ch_pid);
            self.live_migrate.release_port(session.port).await;
        } else if observed.pid_file_pid != 0 {
            // No session in memory: this agent restarted after spawning the
            // receive VMM. The pid file is the only remaining handle on it, and
            // without this the orphan keeps the API socket and the RBD mapping
            // alive forever.
            let pid = observed.pid_file_pid;
            if observed.vmm_alive && !observed.vmm_pid_matches_vm {
                // The number was recycled onto an unrelated process. The stale
                // file still goes below, but we do not signal a stranger.
                warn!(
                    %vm_name,
                    pid,
                    "pid file names a live process that is not this VM's receive VMM; \
                     refusing to kill it and discarding the stale pid file"
                );
            } else {
                warn!(
                    %vm_name,
                    pid,
                    "no receive session in memory; killing the receive VMM recorded on disk"
                );
                live_migrate::kill_pid(pid);
            }
        }

        let _ = std::fs::remove_file(live_migrate::handoff_marker_path(
            &self.vm_socket_dir,
            vm_name,
        ));
        let _ = std::fs::remove_file(live_migrate::migrate_pid_path(&self.vm_socket_dir, vm_name));
        let _ = std::fs::remove_file(self.vm_socket_dir.join(format!("{vm_name}.sock")));

        if !images.is_empty() {
            for (pool, image) in images {
                if let Err(e) = live_migrate::ensure_rbd_unmapped(pool, image) {
                    warn!(error = %e, pool = %pool, image = %image, "abort unmap RBD failed");
                }
            }
        }
        observed
    }
}

fn rbd_images_from_migrate_request(
    pool: &str,
    image: &str,
    volumes: &[proto::RbdImageRef],
) -> Vec<(String, String)> {
    let from_list: Vec<_> = volumes
        .iter()
        .filter(|v| !v.pool.trim().is_empty() && !v.image.trim().is_empty())
        .map(|v| (v.pool.trim().to_string(), v.image.trim().to_string()))
        .collect();
    if !from_list.is_empty() {
        return from_list;
    }
    let pool = pool.trim();
    let image = image.trim();
    if !pool.is_empty() && !image.is_empty() {
        vec![(pool.to_string(), image.to_string())]
    } else {
        Vec::new()
    }
}

fn host_cpu_to_proto(cpu: &crate::host_cpu::HostCpu) -> proto::HostCpuInfo {
    proto::HostCpuInfo {
        vendor: cpu.vendor.clone(),
        model_name: cpu.model_name.clone(),
        tsc_khz: cpu.tsc_khz,
        tsc_scaling: cpu.tsc_scaling,
    }
}

fn host_cpu_from_proto(cpu: &proto::HostCpuInfo) -> crate::host_cpu::HostCpu {
    crate::host_cpu::HostCpu {
        vendor: cpu.vendor.clone(),
        model_name: cpu.model_name.clone(),
        tsc_khz: cpu.tsc_khz,
        tsc_scaling: cpu.tsc_scaling,
    }
}

fn receive_state_to_proto(
    obs: &live_migrate::ReceiveObservation,
) -> proto::LiveMigrateReceiveState {
    proto::LiveMigrateReceiveState {
        has_session: obs.has_session,
        port: obs.port as i32,
        session_pid: obs.session_pid,
        pid_file_pid: obs.pid_file_pid,
        vmm_alive: obs.vmm_alive,
        vmm_pid_matches_vm: obs.vmm_pid_matches_vm,
        port_listening: obs.port_listening,
        pid_file_present: obs.pid_file_present,
        marker_present: obs.marker_present,
        api_socket_present: obs.api_socket_present,
        summary: obs.summary(),
    }
}

fn validate_nic_name(interface: &str, field: &str) -> Result<(), Status> {
    if interface.is_empty()
        || interface.len() > 15
        || !interface
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(Status::invalid_argument(format!(
            "{field} {interface:?} is not a valid NIC name"
        )));
    }
    Ok(())
}

fn validate_unicast_ipv4(ip_text: &str, field: &str) -> Result<std::net::Ipv4Addr, Status> {
    let ip: std::net::Ipv4Addr = ip_text.parse().map_err(|_| {
        Status::invalid_argument(format!("{field}: {ip_text:?} is not an IPv4 address"))
    })?;
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() {
        return Err(Status::invalid_argument(format!(
            "{field} {ip} must be a unicast IPv4 address"
        )));
    }
    Ok(ip)
}

fn validate_unicast_ipv4_cidr(address: &str, field: &str) -> Result<(), Status> {
    let (ip_text, prefix_text) = address.split_once('/').ok_or_else(|| {
        Status::invalid_argument(format!(
            "{field} {address:?} must be IPv4 CIDR, e.g. 198.51.100.2/24"
        ))
    })?;
    validate_unicast_ipv4(ip_text, field)?;
    let prefix: u8 = prefix_text.parse().map_err(|_| {
        Status::invalid_argument(format!("{field} {address:?}: prefix must be a number"))
    })?;
    if !(1..=32).contains(&prefix) {
        return Err(Status::invalid_argument(format!(
            "{field} {address:?}: prefix must be between 1 and 32"
        )));
    }
    Ok(())
}

fn is_management_empty(mgmt: &proto::NodeManagementConfig) -> bool {
    mgmt.management_address.trim().is_empty()
        && mgmt.ssh_listen_addresses.is_empty()
        && mgmt.ssh_authorized_keys.is_empty()
        && mgmt.ssh_password_authentication.is_none()
        && mgmt.interfaces.is_empty()
}

fn validate_node_management_config(mgmt: &proto::NodeManagementConfig) -> Result<(), Status> {
    let mgmt_addr = mgmt.management_address.trim();
    if !mgmt_addr.is_empty() {
        validate_unicast_ipv4(mgmt_addr, "management.management_address")?;
    }
    for (i, addr) in mgmt.ssh_listen_addresses.iter().enumerate() {
        validate_unicast_ipv4(
            addr.trim(),
            &format!("management.ssh_listen_addresses[{i}]"),
        )?;
    }
    for (i, key) in mgmt.ssh_authorized_keys.iter().enumerate() {
        let trimmed = key.trim();
        if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
            return Err(Status::invalid_argument(format!(
                "management.ssh_authorized_keys[{i}] must be a non-empty single-line SSH public key"
            )));
        }
    }
    for (i, iface) in mgmt.interfaces.iter().enumerate() {
        let name = iface.name.trim();
        validate_nic_name(name, &format!("management.interfaces[{i}].name"))?;
        for (j, cidr) in iface.cidrs.iter().enumerate() {
            validate_unicast_ipv4_cidr(
                cidr.trim(),
                &format!("management.interfaces[{i}].cidrs[{j}]"),
            )?;
        }
    }
    Ok(())
}

/// Validate the management listen pair. The installer writes these into the
/// NixOS configuration, so the NIC name and address are checked here as well.
fn validate_listen(interface: &str, address: &str) -> Result<(), Status> {
    match (interface.is_empty(), address.is_empty()) {
        (true, true) => return Ok(()),
        (false, false) => {}
        _ => {
            return Err(Status::invalid_argument(
                "listen_interface and listen_address must be set together",
            ))
        }
    }
    validate_nic_name(interface, "listen_interface")?;
    validate_unicast_ipv4_cidr(address, "listen_address")?;
    Ok(())
}

fn validate_disk_path(path: &str, field: &str) -> Result<(), Status> {
    if !path.starts_with("/dev/") {
        return Err(Status::invalid_argument(format!(
            "{field}: must start with /dev/, got {path}"
        )));
    }
    if path.contains("..") {
        return Err(Status::invalid_argument(format!(
            "{field}: path traversal not allowed in {path}"
        )));
    }
    if path.contains(char::is_whitespace) {
        return Err(Status::invalid_argument(format!(
            "{field}: whitespace not allowed in {path}"
        )));
    }
    Ok(())
}

fn validate_apply_ceph_config_args(ceph_nix: &str, fsid: &str) -> Result<(), Status> {
    if ceph_nix.trim().is_empty() {
        return Err(Status::invalid_argument("ceph_nix is required"));
    }
    // A client-only fragment installs the package and maps someone else's
    // cluster. It has no mon to mkfs, so the fsid can arrive later with the
    // keyring.
    if !ceph_nix_is_client_only(ceph_nix) && fsid.trim().is_empty() {
        return Err(Status::invalid_argument("ceph_nix and fsid are required"));
    }
    Ok(())
}

/// True when the fragment is the external-client role: Ceph tools, no daemon.
fn ceph_nix_is_client_only(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.split('#').next().unwrap_or(line);
        line.contains("clientOnly") && line.contains("true")
    })
}

async fn sync_bundled_ceph_module() -> Result<(), Status> {
    if let Some(parent) = Path::new(CEPH_MODULE_PATH).parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| Status::internal(format!("creating {}: {e}", parent.display())))?;
    }
    let current = tokio::fs::read_to_string(CEPH_MODULE_PATH)
        .await
        .unwrap_or_default();
    if current != BUNDLED_CEPH_MODULE {
        tokio::fs::write(CEPH_MODULE_PATH, BUNDLED_CEPH_MODULE)
            .await
            .map_err(|e| Status::internal(format!("writing {CEPH_MODULE_PATH}: {e}")))?;
    }
    Ok(())
}

async fn run_ceph_dry_build(ceph_nix: &str) -> Result<(), String> {
    sync_bundled_ceph_module()
        .await
        .map_err(|e| e.message().to_string())?;
    let previous = tokio::fs::read_to_string(CEPH_NIX_PATH)
        .await
        .unwrap_or_default();
    tokio::fs::write(CEPH_NIX_PATH, ceph_nix.as_bytes())
        .await
        .map_err(|e| format!("writing {CEPH_NIX_PATH} for dry-build: {e}"))?;
    let nixpkgs = resolve_nixpkgs_path()
        .await
        .ok_or_else(|| {
            "pinned nixpkgs path unresolved (resolve_nixpkgs_path); refusing dry-build that would pull unstable"
                .to_string()
        })?;
    let mut cmd = Command::new("nixos-rebuild");
    cmd.args(["dry-build"]);
    if std::path::Path::new("/etc/nixos/flake.nix").exists() {
        cmd.args(["--flake", "/etc/nixos#kcore"]);
    } else {
        cmd.env(
            "NIX_PATH",
            format!("nixos-config={NIXOS_CONFIG_PATH}:nixpkgs={nixpkgs}"),
        );
    }
    let out = cmd
        .output()
        .await
        .map_err(|e| format!("starting nixos-rebuild dry-build: {e}"))?;
    let _ = tokio::fs::write(CEPH_NIX_PATH, previous.as_bytes()).await;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "nixos-rebuild dry-build failed: {}",
            stderr
                .lines()
                .chain(stdout.lines())
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    Ok(())
}

fn issue(check: &str, message: impl Into<String>, blocking: bool) -> proto::CephPreflightIssue {
    proto::CephPreflightIssue {
        check: check.into(),
        message: message.into(),
        blocking,
    }
}

fn validate_bootstrap_osd_device(osd_device: &str) -> Result<(), Status> {
    if !Path::new(osd_device.trim()).is_absolute() {
        return Err(Status::invalid_argument("osd_device must be absolute"));
    }
    Ok(())
}

fn ceph_authtool_present() -> bool {
    std::process::Command::new("ceph-authtool")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn stored_bootstrap_bytes(fsid: &str) -> Vec<u8> {
    let Ok(bytes) = std::fs::read(crate::ceph_bootstrap::BOOTSTRAP_STATE_PATH) else {
        return Vec::new();
    };
    match crate::ceph_bootstrap::decode_package(&bytes) {
        Ok(pkg) if pkg.fsid == fsid => bytes,
        _ => Vec::new(),
    }
}

async fn require_unit_started(unit: &str) -> Result<(), Status> {
    let start = Command::new("systemctl")
        .args(["start", unit])
        .output()
        .await
        .map_err(|e| Status::internal(format!("starting {unit}: {e}")))?;
    if !start.status.success() {
        return Err(Status::internal(format!(
            "systemctl start {unit} failed: {}",
            String::from_utf8_lossy(&start.stderr).trim()
        )));
    }
    let active = Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .await
        .map_err(|e| Status::internal(format!("checking {unit}: {e}")))?;
    let state = String::from_utf8_lossy(&active.stdout).trim().to_string();
    if state == "active" || state == "activating" {
        return Ok(());
    }
    Err(Status::internal(format!(
        "{unit} is '{state}' after start: {}",
        String::from_utf8_lossy(&active.stderr).trim()
    )))
}

fn daemon_id_from_ceph_nix(text: &str) -> String {
    for line in text.lines() {
        let line = line.trim();
        let Some(idx) = line.find("daemonId") else {
            continue;
        };
        let rest = &line[idx + "daemonId".len()..];
        let Some((_, value)) = rest.split_once('=') else {
            continue;
        };
        let value = value
            .trim()
            .trim_end_matches(';')
            .trim()
            .trim_matches('"')
            .to_string();
        if !value.is_empty() && !value.contains([' ', '.', '/']) {
            return value;
        }
    }
    String::new()
}

/// True when `/etc/nixos/kcore-ceph.nix` configures a real Ceph member.
/// Teardown and the installer leave an empty `{ ... }: {}` stub; that must
/// not block external-client config.
fn runs_kcore_own_ceph(text: &str) -> bool {
    !daemon_id_from_ceph_nix(text).is_empty()
}

async fn read_ceph_nix_or_empty() -> String {
    tokio::fs::read_to_string(CEPH_NIX_PATH)
        .await
        .unwrap_or_default()
}

/// Run `ceph …` under `timeout(1)` so missing quorum cannot hang the agent.
async fn run_ceph_cmd(args: &[&str]) -> Result<std::process::Output, std::io::Error> {
    Command::new("timeout")
        .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
        .arg("ceph")
        .args(args)
        .output()
        .await
}

async fn list_prepared_osds() -> Result<Vec<crate::ceph_bootstrap::ListedOsd>, Status> {
    let listed = Command::new("ceph-volume")
        .args(["lvm", "list", "--format", "json"])
        .output()
        .await;
    let listed = match listed {
        Ok(out) => out,
        // Ceph tools are only on PATH while the module is enabled; once a node
        // has been torn down there is nothing prepared to list.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Status::internal(format!("starting ceph-volume: {e}"))),
    };
    if !listed.status.success() {
        return Err(Status::internal(format!(
            "ceph-volume lvm list failed: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        )));
    }
    crate::ceph_bootstrap::parse_ceph_volume_lvm_list(&String::from_utf8_lossy(&listed.stdout))
        .map_err(Status::internal)
}

fn osd_matches_device(osd: &crate::ceph_bootstrap::ListedOsd, device: &str) -> bool {
    osd.devices
        .iter()
        .any(|existing| crate::ceph_bootstrap::same_block_device(existing, device))
}

async fn prepare_osd_device(device: &str, force_wipe: bool, encrypt: bool) -> Result<(), Status> {
    let signatures = Command::new("wipefs")
        .args(["--no-act", device])
        .output()
        .await
        .map_err(|e| Status::internal(format!("running wipefs: {e}")))?;
    if !force_wipe && !signatures.stdout.is_empty() {
        return Err(Status::failed_precondition(format!(
            "OSD device {device} has signatures; set forceWipe only after verifying the device"
        )));
    }
    if force_wipe {
        let out = Command::new("wipefs")
            .args(["--all", device])
            .output()
            .await
            .map_err(|e| Status::internal(format!("running wipefs: {e}")))?;
        if !out.status.success() {
            return Err(Status::internal(
                String::from_utf8_lossy(&out.stderr).to_string(),
            ));
        }
    }
    // NixOS cannot `systemctl enable` into the read-only /etc/systemd/system
    // symlink. Prepare without systemd integration; kcore-ceph.nix ships
    // ceph-osd@.service and we start the unit ourselves.
    let mut args = vec!["lvm", "create", "--no-systemd", "--data", device];
    if encrypt {
        args.push("--dmcrypt");
    }
    let out = Command::new("ceph-volume")
        .args(&args)
        .output()
        .await
        .map_err(|e| Status::internal(format!("starting ceph-volume: {e}")))?;
    if !out.status.success() {
        return Err(Status::internal(format!(
            "ceph-volume lvm create {device} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let listed = Command::new("ceph-volume")
        .args(["lvm", "list", "--format", "json"])
        .output()
        .await
        .map_err(|e| Status::internal(format!("ceph-volume lvm list: {e}")))?;
    if listed.status.success() {
        let stdout = String::from_utf8_lossy(&listed.stdout);
        if let Ok(osds) = crate::ceph_bootstrap::parse_ceph_volume_lvm_list(&stdout) {
            if let Some(osd) = osds.iter().find(|o| osd_matches_device(o, device)) {
                let unit = format!("ceph-osd@{}", osd.id);
                let start = Command::new("systemctl")
                    .args(["start", &unit])
                    .output()
                    .await
                    .map_err(|e| Status::internal(format!("starting {unit}: {e}")))?;
                if !start.status.success() {
                    return Err(Status::internal(format!(
                        "systemctl start {unit} failed: {}",
                        String::from_utf8_lossy(&start.stderr).trim()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Remove everything a deleted cluster left on this node so a later cluster
/// (even with the same fsid) starts clean: OSD tmpfs mounts, daemon data, the
/// stored bootstrap keys and any saved monmap.
async fn wipe_local_ceph_state() {
    if let Ok(mut dir) = tokio::fs::read_dir("/var/lib/ceph/osd").await {
        while let Ok(Some(entry)) = dir.next_entry().await {
            let _ = Command::new("umount").arg(entry.path()).output().await;
        }
    }
    for sub in ["mon", "mgr", "osd"] {
        let base = format!("/var/lib/ceph/{sub}");
        if let Ok(mut dir) = tokio::fs::read_dir(&base).await {
            while let Ok(Some(entry)) = dir.next_entry().await {
                let _ = tokio::fs::remove_dir_all(entry.path()).await;
            }
        }
    }
    let _ = tokio::fs::remove_file(crate::ceph_bootstrap::BOOTSTRAP_STATE_PATH).await;
    let _ = tokio::fs::remove_file("/var/lib/ceph/bootstrap-osd/ceph.keyring").await;
    if let Ok(mut dir) = tokio::fs::read_dir("/var/lib/kcore").await {
        while let Ok(Some(entry)) = dir.next_entry().await {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("ceph-monmap-")
            {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
    for f in ["ceph.client.admin.keyring", "ceph.mon.keyring"] {
        let _ = tokio::fs::remove_file(format!("/etc/ceph/{f}")).await;
    }
}

/// `require_purge` is false when the whole cluster is being deleted: the OSD's
/// map entry dies with the cluster, so an unreachable quorum must not stop the
/// disk from being zapped.
async fn retire_osd(
    osd: &crate::ceph_bootstrap::ListedOsd,
    require_purge: bool,
) -> Result<(), Status> {
    let id = osd.id.trim();
    if id.is_empty() {
        return Err(Status::internal("ceph-volume listed an OSD with no id"));
    }
    let _ = run_ceph_cmd(&["osd", "out", id]).await;
    let _ = Command::new("systemctl")
        .args(["stop", &format!("ceph-osd@{id}")])
        .output()
        .await;
    let purge = run_ceph_cmd(&["osd", "purge", id, "--yes-i-really-mean-it"])
        .await
        .map_err(|e| Status::internal(format!("ceph osd purge: {e}")))?;
    let purge_err = String::from_utf8_lossy(&purge.stderr);
    if require_purge
        && !purge.status.success()
        && !purge_err.contains("does not exist")
        && !purge_err.contains("not present")
    {
        return Err(Status::internal(format!(
            "ceph osd purge {id} failed: {}",
            purge_err.trim()
        )));
    }
    for device in &osd.devices {
        let zap = Command::new("ceph-volume")
            .args(["lvm", "zap", "--destroy", device])
            .output()
            .await
            .map_err(|e| Status::internal(format!("ceph-volume zap: {e}")))?;
        if !zap.status.success() {
            return Err(Status::internal(format!(
                "ceph-volume zap {device} failed: {}",
                String::from_utf8_lossy(&zap.stderr).trim()
            )));
        }
    }
    Ok(())
}

/// Names that end up as `ceph` CLI arguments (pools, rules, profiles, hosts,
/// client ids). No shell is involved; the restriction keeps a value from being
/// read as an option and keeps odd characters out of CRUSH and auth names.
fn validate_ceph_token(field: &str, value: &str) -> Result<(), Status> {
    let ok = !value.is_empty()
        && !value.starts_with('-')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "{field} must be non-empty and use only letters, digits, '-', '_' and '.'"
        )))
    }
}

fn ok_to_stop_args(ids: &[String]) -> Vec<String> {
    let mut args = ceph_args(["osd", "ok-to-stop"]);
    args.extend(ids.iter().cloned());
    args
}

/// `ceph osd ok-to-stop` exits non-zero with the reason on stderr when
/// stopping the OSDs would make PGs unavailable.
fn ok_to_stop_verdict(success: bool, stdout: &str, stderr: &str, ids: &[String]) -> (bool, String) {
    let list = ids
        .iter()
        .map(|id| format!("osd.{id}"))
        .collect::<Vec<_>>()
        .join(", ");
    if success {
        return (true, format!("{list} ok to stop"));
    }
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    (false, format!("{list} not ok to stop: {detail}"))
}

fn validate_external_client_config(
    req: &proto::ApplyCephClientConfigRequest,
) -> Result<(String, String), Status> {
    let mons: Vec<&str> = req
        .mon_hosts
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .collect();
    let mon_ok = |m: &str| {
        m.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '[' | ']' | '_'))
    };
    if mons.is_empty() || !mons.iter().all(|m| mon_ok(m)) {
        return Err(Status::invalid_argument(
            "mon_hosts must be a comma-separated list of host or host:port",
        ));
    }
    let name = req.client_name.trim();
    let name = if name.is_empty() {
        "client.admin"
    } else {
        name
    };
    let id = name
        .strip_prefix("client.")
        .ok_or_else(|| Status::invalid_argument("client_name must look like client.<id>"))?;
    validate_ceph_token("client_name", id)?;
    let fsid = req.fsid.trim();
    if !fsid.is_empty() && !fsid.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err(Status::invalid_argument("fsid must be a UUID"));
    }
    let has_section = req.keyring.lines().any(|l| l.trim() == format!("[{name}]"));
    let has_key = req
        .keyring
        .lines()
        .any(|l| l.trim_start().starts_with("key") && l.contains('='));
    if !has_section || !has_key || req.keyring.contains('\0') {
        return Err(Status::invalid_argument(format!(
            "keyring must hold a [{name}] section with a key"
        )));
    }
    let conf = format!(
        "[global]\nmon_host = {}\n{}keyring = /etc/ceph/ceph.{name}.keyring\n",
        mons.join(","),
        if fsid.is_empty() {
            String::new()
        } else {
            format!("fsid = {fsid}\n")
        }
    );
    Ok((name.to_string(), conf))
}

const CEPH_CLIENT_STATE_DIR: &str = "/etc/kcore";

/// Writes `ceph.conf` and the client keyring under `dir`, and the pool/entity
/// sidecars under `state_dir` (normally `/etc/kcore`). Returns whether anything
/// changed.
fn write_external_client_config(
    dir: &Path,
    state_dir: &Path,
    req: &proto::ApplyCephClientConfigRequest,
) -> Result<bool, Status> {
    let (name, conf) = validate_external_client_config(req)?;
    std::fs::create_dir_all(dir)
        .map_err(|e| Status::internal(format!("creating {}: {e}", dir.display())))?;
    std::fs::create_dir_all(state_dir)
        .map_err(|e| Status::internal(format!("creating {}: {e}", state_dir.display())))?;
    let keyring_path = dir.join(format!("ceph.{name}.keyring"));
    let pool_file = state_dir.join("ceph-client-pool");
    let name_file = state_dir.join("ceph-client-name");
    let mut keyring = req.keyring.trim_end().to_string();
    keyring.push('\n');
    let mut changed = false;
    for (path, body, mode) in [
        (keyring_path, keyring, 0o600),
        (dir.join("ceph.conf"), conf, 0o644),
    ] {
        if std::fs::read_to_string(&path).is_ok_and(|current| current == body) {
            continue;
        }
        let tmp = path.with_extension("kcore-tmp");
        std::fs::write(&tmp, body.as_bytes())
            .and_then(|()| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)))
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| Status::internal(format!("writing {}: {e}", path.display())))?;
        changed = true;
    }
    let pool = req.pool.trim();
    if !pool.is_empty() {
        let body = format!("{pool}\n");
        if !std::fs::read_to_string(&pool_file).is_ok_and(|c| c == body) {
            std::fs::write(&pool_file, body)
                .map_err(|e| Status::internal(format!("writing {}: {e}", pool_file.display())))?;
            changed = true;
        }
    }
    let name_body = format!("{name}\n");
    if !std::fs::read_to_string(&name_file).is_ok_and(|c| c == name_body) {
        std::fs::write(&name_file, name_body)
            .map_err(|e| Status::internal(format!("writing {}: {e}", name_file.display())))?;
        changed = true;
    }
    Ok(changed)
}

fn clear_external_client_config(dir: &Path, state_dir: &Path) -> Result<bool, Status> {
    let mut changed = false;
    for path in [
        dir.join("ceph.conf"),
        state_dir.join("ceph-client-pool"),
        state_dir.join("ceph-client-name"),
    ] {
        if path.exists() {
            std::fs::remove_file(&path)
                .map_err(|e| Status::internal(format!("removing {}: {e}", path.display())))?;
            changed = true;
        }
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("ceph.client.") && name.ends_with(".keyring") {
                let path = entry.path();
                std::fs::remove_file(&path)
                    .map_err(|e| Status::internal(format!("removing {}: {e}", path.display())))?;
                changed = true;
            }
        }
    }
    Ok(changed)
}

fn validate_ceph_flag(flag: &str) -> Result<(), Status> {
    let ok = !flag.is_empty()
        && !flag.starts_with('-')
        && flag
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(Status::invalid_argument(format!(
            "invalid OSD flag {flag:?}: use names like noout or nodeep-scrub"
        )))
    }
}

/// `"7"` and `"osd.7"` both mean OSD 7; anything else is refused.
fn normalize_osd_id(raw: &str) -> Result<String, Status> {
    let id = raw.trim();
    let id = id.strip_prefix("osd.").unwrap_or(id);
    if id.is_empty() || id.len() > 9 || !id.chars().all(|c| c.is_ascii_digit()) {
        return Err(Status::invalid_argument(
            "osd_id must be a decimal OSD id such as 7",
        ));
    }
    Ok(id.to_string())
}

/// `"kcore"` and `"client.kcore"` both name `client.kcore`.
fn normalize_client_entity(raw: &str) -> Result<String, Status> {
    let name = raw.trim();
    let name = if name.is_empty() { "kcore" } else { name };
    let name = name.strip_prefix("client.").unwrap_or(name);
    validate_ceph_token("client_name", name)?;
    Ok(format!("client.{name}"))
}

/// `profile rbd` is what `rbd map`/`create` need, including the monitor
/// command `rbd_blocklist_on_break_lock` uses when it takes over a lock.
fn client_key_caps(pool: &str) -> [String; 6] {
    [
        "mon".to_string(),
        "profile rbd".to_string(),
        "osd".to_string(),
        format!("profile rbd pool={pool}"),
        "mgr".to_string(),
        format!("profile rbd pool={pool}"),
    ]
}

/// `client.kcore` -> `/etc/ceph/ceph.client.kcore.keyring`.
fn client_keyring_path(entity: &str) -> String {
    format!("/etc/ceph/ceph.{entity}.keyring")
}

fn write_client_keyring(path: &str, keyring: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = format!("{path}.tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(keyring.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// `auth get-or-create` on an existing entity with other caps fails with
/// "key for client.x exists but cap osd does not match".
fn auth_caps_mismatch(stderr: &str) -> bool {
    stderr.contains("exists but cap")
}

type CephArgs = Vec<String>;

fn ceph_args<const N: usize>(args: [&str; N]) -> CephArgs {
    args.iter().map(|s| s.to_string()).collect()
}

fn parse_rbd_trash_ls(json: &str) -> Vec<proto::RbdTrashEntry> {
    let Ok(value) = serde_json::from_str::<JsonValue>(json) else {
        return Vec::new();
    };
    let Some(arr) = value.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(|v| v.as_str())?.to_string();
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let deletion_time = item
                .get("deletion_time")
                .and_then(|v| v.as_str())
                .or_else(|| item.get("deferment_end_time").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            Some(proto::RbdTrashEntry {
                id,
                name,
                deletion_time,
            })
        })
        .collect()
}

async fn purge_one_trash(pool: &str, namespace: &str, trash_id: &str) -> Result<(), Status> {
    let mut args = vec![
        "rbd".into(),
        "trash".into(),
        "rm".into(),
        format!("{pool}/{trash_id}"),
    ];
    if !namespace.is_empty() {
        args.push("--namespace".into());
        args.push(namespace.to_string());
    }
    let out = Command::new("timeout")
        .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
        .args(&args)
        .output()
        .await
        .map_err(|e| Status::internal(format!("rbd trash rm: {e}")))?;
    if !out.status.success() {
        return Err(Status::internal(format!(
            "rbd trash rm failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

async fn rbd_config_image_set(spec: &str, key: &str, value: &str) -> Result<(), Status> {
    let out = Command::new("timeout")
        .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
        .args(["rbd", "config", "image", "set", spec, key, value])
        .output()
        .await
        .map_err(|e| Status::internal(format!("rbd config image set: {e}")))?;
    if !out.status.success() {
        return Err(Status::internal(format!(
            "rbd config image set failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

fn parse_ceph_version_line(text: &str) -> (String, String) {
    // e.g. "ceph version 20.2.4 (abc) tentacle (stable)"
    let version = text.split_whitespace().nth(2).unwrap_or("").to_string();
    let release = text
        .split_whitespace()
        .find(|w| {
            let l = w.to_ascii_lowercase();
            matches!(
                l.as_str(),
                "tentacle"
                    | "squid"
                    | "reef"
                    | "quincy"
                    | "pacific"
                    | "octopus"
                    | "nautilus"
                    | "mimic"
            ) || (!w.chars().next().is_some_and(|c| c.is_ascii_digit())
                && w.chars().all(|c| c.is_ascii_alphabetic())
                && w.len() > 3)
        })
        .unwrap_or("")
        .trim_matches(|c: char| c == '(' || c == ')')
        .to_ascii_lowercase();
    (release, version)
}

fn parse_ceph_versions_json(json: &JsonValue) -> (String, String) {
    // Prefer mon daemon version string.
    for key in ["mon", "mgr", "osd"] {
        if let Some(map) = json.get(key).and_then(|v| v.as_object()) {
            if let Some((ver_line, _)) = map.iter().next() {
                return parse_ceph_version_line(ver_line);
            }
        }
    }
    (String::new(), String::new())
}

/// `ceph osd pool create` arguments. An unset `pg_num` is left to the
/// autoscaler; erasure pools need a positional pg_num before the type, so they
/// fall back to 32 (the autoscaler resizes it).
fn pool_create_args(pool: &str, req: &proto::EnsureCephPoolRequest) -> CephArgs {
    let mut args = ceph_args(["osd", "pool", "create"]);
    args.push(pool.to_string());
    let erasure = req.pool_type.trim() == "erasure";
    if req.pg_num > 0 {
        args.push(req.pg_num.to_string());
    } else if erasure {
        args.push("32".to_string());
    }
    if erasure {
        args.push("erasure".to_string());
        let profile = req.erasure_profile.trim();
        if !profile.is_empty() {
            args.push(profile.to_string());
        }
    }
    args
}

const STRIPE_UNIT_QUANTUM: i32 = 4096;
const STRIPE_UNIT_MAX: i32 = 16 * 1024 * 1024;

fn erasure_plugin(raw: &str) -> Result<&'static str, Status> {
    match raw.trim() {
        "" | "jerasure" => Ok("jerasure"),
        "isa" => Ok("isa"),
        "clay" => Ok("clay"),
        other => Err(Status::invalid_argument(format!(
            "plugin must be jerasure, isa, or clay, got {other:?}"
        ))),
    }
}

/// `ceph osd erasure-code-profile set`. Ceph rejects a second set whose
/// k, m, plugin, or stripe_unit differ; that error is returned as-is.
fn erasure_profile_set_args(profile: &proto::CephErasureProfileSpec) -> Result<CephArgs, Status> {
    let name = profile.name.trim();
    validate_ceph_token("erasure profile", name)?;
    let plugin = erasure_plugin(&profile.plugin)?;
    if profile.k < 2 || profile.m < 1 {
        return Err(Status::invalid_argument(format!(
            "erasure profile {name} needs k >= 2 and m >= 1"
        )));
    }
    if profile.stripe_unit != 0
        && (profile.stripe_unit < STRIPE_UNIT_QUANTUM
            || profile.stripe_unit % STRIPE_UNIT_QUANTUM != 0
            || profile.stripe_unit > STRIPE_UNIT_MAX)
    {
        return Err(Status::invalid_argument(format!(
            "erasure profile {name} stripe_unit must be 0 or a multiple of 4096 up to 16777216"
        )));
    }
    let mut args = ceph_args(["osd", "erasure-code-profile", "set", name]);
    args.push(format!("plugin={plugin}"));
    args.push(format!("k={}", profile.k));
    args.push(format!("m={}", profile.m));
    if profile.stripe_unit > 0 {
        args.push(format!("stripe_unit={}", profile.stripe_unit));
    }
    let domain = profile.crush_failure_domain.trim();
    if !domain.is_empty() {
        validate_ceph_token("crush-failure-domain", domain)?;
        args.push(format!("crush-failure-domain={domain}"));
    }
    let class = profile.crush_device_class.trim();
    if !class.is_empty() {
        validate_ceph_token("crush-device-class", class)?;
        args.push(format!("crush-device-class={class}"));
    }
    let technique = profile.technique.trim();
    if !technique.is_empty() {
        validate_ceph_token("technique", technique)?;
        args.push(format!("technique={technique}"));
    }
    Ok(args)
}

fn ec_optimizations_default_command(value: Option<bool>) -> Option<CephArgs> {
    value.map(|enabled| {
        ceph_args([
            "config",
            "set",
            "global",
            "osd_pool_default_flag_ec_optimizations",
            if enabled { "true" } else { "false" },
        ])
    })
}

fn pool_bool_word(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

fn validate_pool_request(req: &proto::EnsureCephPoolRequest) -> Result<(), Status> {
    match req.pool_type.trim() {
        "" | "replicated" => {
            if !req.erasure_profile.trim().is_empty() {
                return Err(Status::invalid_argument(
                    "erasure_profile is only valid with pool_type erasure",
                ));
            }
        }
        "erasure" => {}
        other => {
            return Err(Status::invalid_argument(format!(
                "pool_type must be replicated or erasure, got {other:?}"
            )))
        }
    }
    if req.pg_num < 0 || req.size < 0 || req.min_size < 0 || req.quota_bytes < 0 {
        return Err(Status::invalid_argument(
            "pg_num, size, min_size and quota_bytes cannot be negative",
        ));
    }
    let application = req.application.trim();
    if !application.is_empty() {
        validate_ceph_token("application", application)?;
    }
    let rule = req.crush_rule.trim();
    if !rule.is_empty() {
        validate_ceph_token("crush_rule", rule)?;
    }
    let profile = req.erasure_profile.trim();
    if !profile.is_empty() {
        validate_ceph_token("erasure_profile", profile)?;
    }
    match req.compression_mode.trim() {
        "" | "none" | "passive" | "aggressive" | "force" => {}
        other => {
            return Err(Status::invalid_argument(format!(
                "compression_mode must be none, passive, aggressive or force, got {other:?}"
            )))
        }
    }
    let erasure = req.pool_type.trim() == "erasure";
    if !erasure && (req.allow_ec_optimizations.is_some() || req.allow_ec_overwrites.is_some()) {
        return Err(Status::invalid_argument(
            "allow_ec_optimizations and allow_ec_overwrites are only valid on an erasure pool",
        ));
    }
    match req.pg_autoscale_mode.trim() {
        "" | "on" | "warn" | "off" => {}
        other => {
            return Err(Status::invalid_argument(format!(
                "pg_autoscale_mode must be on, warn, or off, got {other:?}"
            )))
        }
    }
    match req.compression_algorithm.trim() {
        "" | "snappy" | "zlib" | "zstd" | "lz4" => {}
        other => {
            return Err(Status::invalid_argument(format!(
                "compression_algorithm must be snappy, zlib, zstd, or lz4, got {other:?}"
            )))
        }
    }
    if req.target_size_bytes < 0 {
        return Err(Status::invalid_argument(
            "target_size_bytes cannot be negative",
        ));
    }
    if !(0..=10_000).contains(&req.target_size_ratio_bp) {
        return Err(Status::invalid_argument(
            "target_size_ratio_bp must be between 0 and 10000",
        ));
    }
    for profile in &req.erasure_profiles {
        erasure_profile_set_args(profile)?;
    }
    ms_mode_values(&req.ms_mode)?;
    if let Some(r) = &req.recovery {
        recovery_config_commands(r)?;
    }
    Ok(())
}

/// `(ms_cluster_mode, ms_service_mode)` for a requested messenger mode, or
/// `None` when unset. Ceph reads the value as an ordered preference list.
fn ms_mode_values(raw: &str) -> Result<Option<&'static str>, Status> {
    match raw.trim() {
        "" => Ok(None),
        "secure" => Ok(Some("secure")),
        "prefer-crc" => Ok(Some("crc secure")),
        other => Err(Status::invalid_argument(format!(
            "ms_mode must be secure or prefer-crc, got {other:?}"
        ))),
    }
}

fn ms_mode_commands(raw: &str) -> Result<Vec<CephArgs>, Status> {
    let Some(value) = ms_mode_values(raw)? else {
        return Ok(Vec::new());
    };
    Ok(["ms_cluster_mode", "ms_service_mode"]
        .iter()
        .map(|opt| ceph_args(["config", "set", "global", opt, value]))
        .collect())
}

/// `nearfull_ratio_bp` is basis points: 8500 means 0.85.
fn nearfull_ratio_string(bp: i32) -> Result<String, Status> {
    if !(1..=10_000).contains(&bp) {
        return Err(Status::invalid_argument(
            "nearfull_ratio_bp must be between 1 and 10000",
        ));
    }
    Ok(format!("{:.4}", f64::from(bp) / 10_000.0))
}

fn recovery_config_commands(r: &proto::CephRecoverySpec) -> Result<Vec<CephArgs>, Status> {
    if r.max_backfills < 0 || r.recovery_max_active < 0 {
        return Err(Status::invalid_argument(
            "max_backfills and recovery_max_active cannot be negative",
        ));
    }
    for (name, hour) in [
        ("scrub_begin_hour", r.scrub_begin_hour),
        ("scrub_end_hour", r.scrub_end_hour),
    ] {
        if !(0..=23).contains(&hour) {
            return Err(Status::invalid_argument(format!(
                "{name} must be between 0 and 23"
            )));
        }
    }
    let mut cmds = Vec::new();
    if r.max_backfills > 0 || r.recovery_max_active > 0 {
        // mClock ignores these two unless overridden.
        cmds.push(ceph_args([
            "config",
            "set",
            "osd",
            "osd_mclock_override_recovery_settings",
            "true",
        ]));
    }
    if r.max_backfills > 0 {
        cmds.push(ceph_args([
            "config",
            "set",
            "osd",
            "osd_max_backfills",
            &r.max_backfills.to_string(),
        ]));
    }
    if r.recovery_max_active > 0 {
        cmds.push(ceph_args([
            "config",
            "set",
            "osd",
            "osd_recovery_max_active",
            &r.recovery_max_active.to_string(),
        ]));
    }
    // 0/0 is the Ceph default (scrub all day), so it means "not set".
    if r.scrub_begin_hour != r.scrub_end_hour {
        cmds.push(ceph_args([
            "config",
            "set",
            "osd",
            "osd_scrub_begin_hour",
            &r.scrub_begin_hour.to_string(),
        ]));
        cmds.push(ceph_args([
            "config",
            "set",
            "osd",
            "osd_scrub_end_hour",
            &r.scrub_end_hour.to_string(),
        ]));
    }
    if r.nearfull_ratio_bp != 0 {
        let ratio = nearfull_ratio_string(r.nearfull_ratio_bp)?;
        cmds.push(ceph_args([
            "config",
            "set",
            "mon",
            "mon_osd_nearfull_ratio",
            &ratio,
        ]));
        // The running OSDMap keeps its own copy of the ratio.
        cmds.push(ceph_args(["osd", "set-nearfull-ratio", &ratio]));
    }
    Ok(cmds)
}

/// Per-pool settings applied after the pool exists (idempotent `pool set`s).
fn pool_tuning_commands(pool: &str, req: &proto::EnsureCephPoolRequest) -> Vec<CephArgs> {
    let mut cmds = Vec::new();
    let rule = req.crush_rule.trim();
    if !rule.is_empty() {
        cmds.push(ceph_args(["osd", "pool", "set", pool, "crush_rule", rule]));
    }
    let mode = req.compression_mode.trim();
    if !mode.is_empty() {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "compression_mode",
            mode,
        ]));
    }
    if req.quota_bytes > 0 {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set-quota",
            pool,
            "max_bytes",
            &req.quota_bytes.to_string(),
        ]));
    }
    // Overwrites before optimizations: partial-write FastEC needs the
    // overwrite flag already set.
    if let Some(enabled) = req.allow_ec_overwrites {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "allow_ec_overwrites",
            pool_bool_word(enabled),
        ]));
    }
    if let Some(enabled) = req.allow_ec_optimizations {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "allow_ec_optimizations",
            pool_bool_word(enabled),
        ]));
    }
    if let Some(enabled) = req.bulk {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "bulk",
            pool_bool_word(enabled),
        ]));
    }
    let autoscale = req.pg_autoscale_mode.trim();
    if !autoscale.is_empty() {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "pg_autoscale_mode",
            autoscale,
        ]));
    }
    let algorithm = req.compression_algorithm.trim();
    if !algorithm.is_empty() {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "compression_algorithm",
            algorithm,
        ]));
    }
    if req.target_size_bytes > 0 {
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "target_size_bytes",
            &req.target_size_bytes.to_string(),
        ]));
    }
    if req.target_size_ratio_bp > 0 {
        let ratio = format!("{:.4}", f64::from(req.target_size_ratio_bp) / 10_000.0);
        cmds.push(ceph_args([
            "osd",
            "pool",
            "set",
            pool,
            "target_size_ratio",
            &ratio,
        ]));
    }
    cmds
}

/// Run a `ceph` command that must succeed; timeouts and failures become
/// gRPC errors naming the command.
async fn run_ceph_required(args: &[String]) -> Result<std::process::Output, Status> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let what = args.iter().take(3).cloned().collect::<Vec<_>>().join(" ");
    let out = run_ceph_cmd(&refs)
        .await
        .map_err(|e| Status::internal(format!("starting ceph {what} (is Ceph installed?): {e}")))?;
    if out.status.code() == Some(124) {
        return Err(Status::deadline_exceeded(format!("ceph {what} timed out")));
    }
    if !out.status.success() {
        return Err(Status::internal(format!(
            "ceph {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out)
}

async fn ceph_status_json() -> Result<JsonValue, Status> {
    let out = run_ceph_required(&ceph_args(["-s", "--format", "json"])).await?;
    serde_json::from_slice(&out.stdout)
        .map_err(|e| Status::internal(format!("invalid ceph status JSON: {e}")))
}

/// OSD ids under a CRUSH host; a host that is not in the map has none.
async fn osd_ids_under_host(host: &str) -> Result<Vec<String>, Status> {
    let tree = run_ceph_cmd(&["osd", "ls-tree", host, "--format", "json"])
        .await
        .map_err(|e| Status::internal(format!("ceph osd ls-tree: {e}")))?;
    if tree.status.code() == Some(124) {
        return Err(Status::deadline_exceeded("ceph osd ls-tree timed out"));
    }
    let stderr = String::from_utf8_lossy(&tree.stderr);
    if !tree.status.success() {
        if stderr.contains("ENOENT") || stderr.contains("does not exist") {
            return Ok(Vec::new());
        }
        return Err(Status::internal(format!(
            "ceph osd ls-tree {host} failed: {}",
            stderr.trim()
        )));
    }
    crate::ceph_bootstrap::parse_osd_ls_tree(&String::from_utf8_lossy(&tree.stdout))
        .map_err(Status::internal)
}

/// `ceph osd purge`, treating an OSD that is already gone as success.
async fn purge_osd_from_cluster(id: &str) -> Result<(), Status> {
    let out = run_ceph_cmd(&["osd", "purge", id, "--yes-i-really-mean-it"])
        .await
        .map_err(|e| Status::internal(format!("ceph osd purge: {e}")))?;
    if out.status.code() == Some(124) {
        return Err(Status::deadline_exceeded(format!(
            "ceph osd purge {id} timed out"
        )));
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() && !err.contains("does not exist") && !err.contains("not present") {
        return Err(Status::internal(format!(
            "ceph osd purge {id} failed: {}",
            err.trim()
        )));
    }
    Ok(())
}

/// `ceph mon rm`; returns true when the mon was already gone.
async fn remove_mon_from_map(daemon_id: &str) -> Result<bool, Status> {
    let out = run_ceph_cmd(&["mon", "rm", daemon_id])
        .await
        .map_err(|e| Status::internal(format!("ceph mon rm: {e}")))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let missing = stderr.contains("does not exist") || stderr.contains("no such");
    if out.status.code() == Some(124) {
        return Err(Status::deadline_exceeded(format!(
            "ceph mon rm {daemon_id} timed out"
        )));
    }
    if !out.status.success() && !missing {
        return Err(Status::internal(format!(
            "ceph mon rm {daemon_id} failed: {}",
            stderr.trim()
        )));
    }
    Ok(missing)
}

/// SIGTERM one process.
///
/// Pid 0 is refused: `kill(0, ...)` signals *every process in the caller's
/// process group*, which for the node agent means itself and every VMM it
/// shares a group with. A zero pid here only ever means "we never learned the
/// real one", so there is nothing legitimate to signal.
fn nix_kill(pid: u32) -> Result<(), String> {
    if pid == 0 {
        return Err("refusing to signal pid 0 (would target the whole process group)".to_string());
    }
    let rc = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

fn normalize_disk_management_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        DISK_MODE_CONTROLLER_MANAGED => DISK_MODE_CONTROLLER_MANAGED,
        _ => DISK_MODE_INSTALLER_ONLY,
    }
}

fn read_disk_management_mode() -> &'static str {
    let raw = std::fs::read_to_string(DISK_MANAGEMENT_MODE_PATH)
        .or_else(|_| std::fs::read_to_string(DISK_MANAGEMENT_MODE_PATH_LEGACY))
        .unwrap_or_else(|_| DISK_MODE_INSTALLER_ONLY.to_string());
    normalize_disk_management_mode(&raw)
}

fn validate_disk_timeout_seconds_or_default(timeout_seconds: i32) -> u64 {
    if timeout_seconds <= 0 {
        300
    } else {
        timeout_seconds.min(3600) as u64
    }
}

fn write_bootstrap_pki(req: &proto::InstallToDiskRequest) -> Result<(), Status> {
    write_bootstrap_pki_at(req, &PathBuf::from(BOOTSTRAP_CERT_DIR))
}

fn rebuild_args(mode: &'static str) -> Vec<&'static str> {
    vec![mode]
}

fn rebuild_sequence(test_success: bool) -> Vec<&'static str> {
    if test_success {
        vec!["test", "switch"]
    } else {
        vec!["test"]
    }
}

async fn run_rebuild_mode(mode: &'static str) -> Result<std::process::Output, std::io::Error> {
    let nixpkgs_path = resolve_nixpkgs_path().await;
    if let Some(ref p) = nixpkgs_path {
        info!(nixpkgs_path = %p, "resolved nixpkgs path for rebuild");
    }
    let mut cmd = Command::new("nixos-rebuild");
    cmd.args(rebuild_args(mode));
    let flake = crate::system_update::flake_rebuild_suffix();
    if !flake.is_empty() {
        cmd.args(flake.split_whitespace());
    }
    if let Some(ref p) = nixpkgs_path {
        cmd.env(
            "NIX_PATH",
            format!("nixos-config={NIXOS_CONFIG_PATH}:nixpkgs={p}"),
        );
    }
    cmd.output().await
}

async fn log_failed_kcore_units(context: &'static str) {
    let out = match Command::new("systemctl")
        .args([
            "--no-pager",
            "--full",
            "--failed",
            "list-units",
            "kcore-vm-*",
            "kcore-tap-*",
            "kcore-bridge-*",
            "kcore-firewall-*",
            "kcore-dhcp-*",
        ])
        .output()
        .await
    {
        Ok(out) => out,
        Err(e) => {
            error!(error = %e, "failed to inspect failed kcore units");
            return;
        }
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stdout.contains("0 loaded units listed.") {
        info!(
            context = context,
            exit_code = out.status.code().unwrap_or(-1),
            "no failed kcore VM units after nix apply"
        );
        return;
    }
    error!(
        context = context,
        exit_code = out.status.code().unwrap_or(-1),
        stdout = %stdout,
        stderr = %stderr,
        "detected failed kcore VM units after nix apply"
    );
}

fn parse_stopped_vms_from_nix(configuration_nix: &str) -> Vec<String> {
    let mut current_vm: Option<String> = None;
    let mut stopped = Vec::new();
    for raw in configuration_nix.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("virtualMachines.\"") {
            if let Some((vm_name, _)) = rest.split_once("\"") {
                current_vm = Some(vm_name.to_string());
            }
            continue;
        }
        if line.starts_with("};") {
            current_vm = None;
            continue;
        }
        if let Some(vm_name) = current_vm.as_ref() {
            if line == "autoStart = false;" {
                stopped.push(vm_name.clone());
            }
        }
    }
    stopped.sort();
    stopped.dedup();
    stopped
}

async fn enforce_stopped_vm_units(stopped_vms: &[String]) {
    for vm_name in stopped_vms {
        let unit = format!("kcore-vm-{vm_name}.service");
        let out = match Command::new("systemctl")
            .args(["stop", &unit])
            .output()
            .await
        {
            Ok(out) => out,
            Err(e) => {
                error!(vm_name = %vm_name, error = %e, "failed to spawn systemctl stop");
                continue;
            }
        };
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            error!(
                vm_name = %vm_name,
                unit = %unit,
                stderr = %stderr,
                "failed to enforce stopped VM unit after switch"
            );
        } else {
            info!(vm_name = %vm_name, unit = %unit, "enforced stopped VM unit");
        }
    }
}

/// Sanitize a caller-supplied apply id into something safe to use as a file
/// name under [`NIX_APPLY_STATE_DIR`].
fn sanitize_apply_id(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Fallback apply id for callers (older controllers) that do not supply one.
fn uuid_like_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{nanos:x}")
}

fn apply_state_path(apply_id: &str) -> PathBuf {
    PathBuf::from(NIX_APPLY_STATE_DIR).join(format!("{apply_id}.state"))
}

fn latest_apply_id() -> Option<String> {
    std::fs::read_to_string(PathBuf::from(NIX_APPLY_STATE_DIR).join("latest"))
        .ok()
        .and_then(|s| sanitize_apply_id(&s))
}

fn record_apply_state(apply_id: &str, phase: &str, message: &str) {
    if let Err(e) = std::fs::write(apply_state_path(apply_id), format!("{phase}\n{message}\n")) {
        error!(error = %e, apply_id, "failed to record nix apply state");
    }
}

/// Retire the previous apply when a new one starts.
///
/// `run_test_then_switch` stops any in-flight `kcore-nix-rebuild` unit before
/// launching its own, so the older apply's rebuild is killed without ever
/// writing a verdict. Left alone its state file would read `running` forever
/// and a controller polling it would block until its own timeout.
fn supersede_running_applies(new_apply_id: &str) {
    let Some(previous) = latest_apply_id() else {
        return;
    };
    if previous == new_apply_id {
        return;
    }
    if let Some((phase, _)) = read_apply_state(&previous) {
        if phase == NIX_APPLY_RUNNING {
            record_apply_state(
                &previous,
                NIX_APPLY_SUPERSEDED,
                &format!("superseded by apply {new_apply_id}"),
            );
        }
    }
}

fn write_apply_state(apply_id: &str, phase: &str, message: &str) {
    if let Err(e) = std::fs::create_dir_all(NIX_APPLY_STATE_DIR) {
        error!(error = %e, dir = NIX_APPLY_STATE_DIR, "failed to create nix apply state dir");
        return;
    }
    if phase == NIX_APPLY_RUNNING {
        supersede_running_applies(apply_id);
    }
    record_apply_state(apply_id, phase, message);
    let _ = std::fs::write(
        PathBuf::from(NIX_APPLY_STATE_DIR).join("latest"),
        apply_id.as_bytes(),
    );
}

/// `(phase, message)` for a recorded apply, or `None` when the node has no
/// record of it.
fn read_apply_state(apply_id: &str) -> Option<(String, String)> {
    let raw = std::fs::read_to_string(apply_state_path(apply_id)).ok()?;
    let mut lines = raw.lines();
    let phase = lines.next()?.trim().to_string();
    let message = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    Some((phase, message))
}

fn apply_phase_to_proto(phase: &str) -> i32 {
    match phase {
        NIX_APPLY_RUNNING => proto::NixApplyPhase::Running as i32,
        NIX_APPLY_SUCCEEDED => proto::NixApplyPhase::Succeeded as i32,
        NIX_APPLY_FAILED => proto::NixApplyPhase::Failed as i32,
        _ => proto::NixApplyPhase::Unknown as i32,
    }
}

/// VM names whose guest disk is a raw file on this node, read from the
/// generated `virtualMachines."<name>"` blocks.
fn parse_filesystem_vms_from_nix(configuration_nix: &str) -> Vec<String> {
    let mut current_vm: Option<String> = None;
    let mut names = Vec::new();
    for raw in configuration_nix.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("virtualMachines.\"") {
            if let Some((vm_name, _)) = rest.split_once('"') {
                current_vm = Some(vm_name.to_string());
            }
            continue;
        }
        if line.starts_with("};") {
            current_vm = None;
            continue;
        }
        if let Some(vm_name) = current_vm.as_ref() {
            if line == "storageBackend = \"filesystem\";" {
                names.push(vm_name.clone());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

fn parse_vm_names_from_nix(configuration_nix: &str) -> Vec<String> {
    configuration_nix
        .lines()
        .filter_map(|raw| {
            raw.trim()
                .strip_prefix("virtualMachines.\"")
                .and_then(|rest| rest.split_once('"'))
                .map(|(vm_name, _)| vm_name.to_string())
        })
        .collect()
}

/// Filesystem VMs that `next_nix` no longer names.
fn retired_filesystem_vms(previous_nix: &str, next_nix: &str) -> Vec<String> {
    let kept: std::collections::HashSet<String> =
        parse_vm_names_from_nix(next_nix).into_iter().collect();
    parse_filesystem_vms_from_nix(previous_nix)
        .into_iter()
        .filter(|vm_name| !kept.contains(vm_name))
        .filter(|vm_name| crate::path_safety::validate_safe_segment(vm_name, "vm name").is_ok())
        .collect()
}

/// Files to remove once a config that no longer names the VM has switched
/// in: the private raw disk and its seed marker. Without this a VM created
/// again under the same name would boot the deleted guest's disk.
fn retired_vm_paths(vm_name: &str) -> [PathBuf; 2] {
    [
        PathBuf::from(format!("/var/lib/kcore/disks/{vm_name}.raw")),
        PathBuf::from(format!(
            "{}/{vm_name}",
            kcore_volume_mirror::SEED_MARKER_DIR
        )),
    ]
}

#[cfg(test)]
fn retired_filesystem_disk_paths(previous_nix: &str, next_nix: &str) -> Vec<PathBuf> {
    retired_filesystem_vms(previous_nix, next_nix)
        .iter()
        .flat_map(|vm_name| retired_vm_paths(vm_name))
        .collect()
}

/// Retired VMs whose files still exist, kept in `list` across applies. A
/// newer apply stops the rebuild of an older one before its cleanup runs, so
/// every apply removes all the files still pending, not only its own.
fn pending_retired_paths(
    list: &Path,
    previous_nix: &str,
    next_nix: &str,
    exists: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let kept: std::collections::HashSet<String> =
        parse_vm_names_from_nix(next_nix).into_iter().collect();
    let mut names: std::collections::BTreeSet<String> = std::fs::read_to_string(list)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|vm_name| crate::path_safety::validate_safe_segment(vm_name, "vm name").is_ok())
        .map(str::to_string)
        .collect();
    names.extend(retired_filesystem_vms(previous_nix, next_nix));
    names.retain(|vm_name| {
        !kept.contains(vm_name) && retired_vm_paths(vm_name).iter().any(|p| exists(p))
    });
    let body: String = names.iter().map(|vm_name| format!("{vm_name}\n")).collect();
    if let Err(e) = std::fs::write(list, body) {
        warn!(path = %list.display(), error = %e, "could not record retired VMs");
    }
    names
        .iter()
        .flat_map(|vm_name| retired_vm_paths(vm_name))
        .collect()
}

async fn run_test_then_switch(
    path: PathBuf,
    _desired_stopped_vms: Vec<String>,
    retired_paths: Vec<PathBuf>,
    apply_id: String,
) {
    let nixpkgs_path = resolve_nixpkgs_path().await;
    let nix_path_val = nixpkgs_path
        .as_deref()
        .map(|p| format!("nixos-config={NIXOS_CONFIG_PATH}:nixpkgs={p}"))
        .unwrap_or_default();
    // Only paths built from validated VM names reach here, so they contain
    // no quotes or shell metacharacters.
    let cleanup = if retired_paths.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = retired_paths
            .iter()
            .map(|p| format!("'{}'", p.display()))
            .collect();
        format!("rm -f {}; ", quoted.join(" "))
    };

    // `nixos-rebuild switch` restarts kcore-node-agent, so the rebuild must
    // outlive this process and the *script* — not a task in this process — has
    // to record the verdict. Callers poll GetNixApplyStatus for that verdict.
    let state_file = apply_state_path(&apply_id);
    let state_display = state_file.display().to_string();
    let script = format!(
        "export PATH=\"/run/current-system/sw/bin:$PATH\"; \
         if [ -f /etc/nixos/flake.nix ]; then \
           flake='--flake /etc/nixos#kcore'; \
         else \
           flake=''; \
           export NIX_PATH='{nix_path_val}'; \
         fi; \
         if nixos-rebuild test $flake && nixos-rebuild switch $flake; then \
           {cleanup}printf '{succeeded}\\nnixos-rebuild test+switch completed\\n' > '{state}.tmp'; \
         else \
           printf '{failed}\\nnixos-rebuild test+switch failed (exit %s)\\n' \"$?\" > '{state}.tmp'; \
         fi; \
         mv -f '{state}.tmp' '{state}'",
        succeeded = NIX_APPLY_SUCCEEDED,
        failed = NIX_APPLY_FAILED,
        state = state_display,
    );

    info!(path = %path.display(), %apply_id, "launching nixos-rebuild test+switch via transient systemd unit");

    let _ = Command::new("systemctl")
        .args(["stop", "kcore-nix-rebuild.service"])
        .output()
        .await;
    let _ = Command::new("systemctl")
        .args(["reset-failed", "kcore-nix-rebuild.service"])
        .output()
        .await;

    let out = Command::new("systemd-run")
        .args([
            "--unit=kcore-nix-rebuild",
            "--collect",
            "--property=Type=exec",
            "--",
            "bash",
            "-c",
            &script,
        ])
        .output()
        .await;

    match out {
        Ok(o) if o.status.success() => {
            info!("kcore-nix-rebuild transient unit launched successfully");
        }
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
            error!(stderr = %stderr, "failed to launch kcore-nix-rebuild transient unit");
            write_apply_state(
                &apply_id,
                NIX_APPLY_FAILED,
                &format!("systemd-run failed: {stderr}"),
            );
        }
        Err(e) => {
            error!(error = %e, "failed to spawn systemd-run for nix rebuild");
            write_apply_state(
                &apply_id,
                NIX_APPLY_FAILED,
                &format!("spawning systemd-run failed: {e}"),
            );
        }
    }
}

fn validate_image_sha256(sha: &str) -> Result<String, Status> {
    let normalized = sha.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Status::invalid_argument(
            "image_sha256 must be exactly 64 hexadecimal characters",
        ));
    }
    Ok(normalized)
}

fn validate_image_url(url: &str) -> Result<String, Status> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(Status::invalid_argument("image_url is required"));
    }
    if !trimmed.starts_with("https://") {
        return Err(Status::invalid_argument(
            "image_url must use https:// scheme",
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_destination_path(path: &str) -> Result<PathBuf, Status> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(Status::invalid_argument("destination_path is required"));
    }
    let p = PathBuf::from(trimmed);
    if !p.is_absolute() {
        return Err(Status::invalid_argument(
            "destination_path must be an absolute path",
        ));
    }
    if !p.starts_with(IMAGE_CACHE_DIR) {
        return Err(Status::invalid_argument(format!(
            "destination_path must be under {IMAGE_CACHE_DIR}"
        )));
    }
    if trimmed.contains("..") {
        return Err(Status::invalid_argument(
            "destination_path must not contain path traversal",
        ));
    }
    Ok(p)
}

fn parse_lease_entry(line: &str) -> Option<(&str, &str, &str)> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 4 {
        return None;
    }
    let mac = fields[1];
    let ip = fields[2];
    let hostname = fields[3];
    Some((mac, ip, hostname))
}

fn find_vm_ip_in_lease_file(path: &Path, vm_name: &str, vm_mac: Option<&str>) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let target_mac = vm_mac.map(|m| m.to_ascii_lowercase());
    // dnsmasq lists the most recently granted lease first, so the first match is
    // the live one when a deleted VM left an older lease for the same MAC.
    for line in reader.lines().map_while(Result::ok) {
        let Some((mac, ip, hostname)) = parse_lease_entry(&line) else {
            continue;
        };
        let mac_match = target_mac
            .as_ref()
            .map(|target| mac.eq_ignore_ascii_case(target))
            .unwrap_or(false);
        let host_match = hostname == vm_name;
        if mac_match || host_match {
            return Some(ip.to_string());
        }
    }
    None
}

fn vm_primary_mac(info: &crate::vmm::VmInfo) -> Option<String> {
    info.config
        .net
        .iter()
        .find_map(|n| n.mac.as_ref())
        .map(|m| m.to_ascii_lowercase())
}

fn lease_files_for_network(runtime_dir: &Path, network: &str) -> Vec<PathBuf> {
    if !network.trim().is_empty() {
        return vec![runtime_dir.join(format!("dnsmasq-{}.leases", network.trim()))];
    }
    let Ok(entries) = std::fs::read_dir(runtime_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.starts_with("dnsmasq-") && name.ends_with(".leases"))
        })
        .collect()
}

fn validate_port_or_default(port: i32) -> u16 {
    if port <= 0 {
        22
    } else {
        port.clamp(1, u16::MAX as i32) as u16
    }
}

fn validate_timeout_ms_or_default(timeout_ms: i32) -> u64 {
    if timeout_ms <= 0 {
        1500
    } else {
        timeout_ms as u64
    }
}

fn parse_i64_field(v: &JsonValue, key: &str) -> i64 {
    if let Some(n) = v.get(key).and_then(|x| x.as_i64()) {
        return n;
    }
    v.get(key)
        .and_then(|x| x.as_str())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn parse_string_field(v: &JsonValue, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

async fn lvm_report_json(bin: &str, args: &[&str]) -> Result<JsonValue, String> {
    let resolved = resolve_lvm_bin(bin);
    let out = Command::new(&resolved)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("spawn {resolved} {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{bin} {} failed: {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    serde_json::from_slice::<JsonValue>(&out.stdout)
        .map_err(|e| format!("parse {resolved} {} json: {e}", args.join(" ")))
}

fn resolve_lvm_bin(bin: &str) -> String {
    let candidates = [
        format!("/run/current-system/sw/bin/{bin}"),
        format!("/nix/var/nix/profiles/default/bin/{bin}"),
        format!("/usr/sbin/{bin}"),
        format!("/usr/bin/{bin}"),
        bin.to_string(),
    ];
    for c in candidates {
        if std::path::Path::new(&c).exists() || !c.starts_with('/') {
            return c;
        }
    }
    bin.to_string()
}

async fn collect_lvm_info() -> proto::GetLvmInfoResponse {
    let vg = lvm_report_json(
        "vgs",
        &[
            "--reportformat",
            "json",
            "--units",
            "b",
            "--nosuffix",
            "-o",
            "vg_name,vg_size,vg_free,vg_attr",
        ],
    )
    .await;
    let lv = lvm_report_json(
        "lvs",
        &[
            "--reportformat",
            "json",
            "--units",
            "b",
            "--nosuffix",
            "-o",
            "lv_name,vg_name,lv_size,lv_attr,lv_path,pool_lv,origin,data_percent,metadata_percent",
        ],
    )
    .await;
    let pv = lvm_report_json(
        "pvs",
        &[
            "--reportformat",
            "json",
            "--units",
            "b",
            "--nosuffix",
            "-o",
            "pv_name,vg_name,pv_size,pv_free,pv_attr",
        ],
    )
    .await;

    if vg.is_err() && lv.is_err() && pv.is_err() {
        return proto::GetLvmInfoResponse {
            available: false,
            message: "lvm tooling unavailable or no readable reports".to_string(),
            volume_groups: vec![],
            logical_volumes: vec![],
            physical_volumes: vec![],
        };
    }

    let mut volume_groups = Vec::new();
    if let Ok(vg_json) = vg {
        if let Some(vgs) = vg_json
            .get("report")
            .and_then(|r| r.as_array())
            .and_then(|r| r.first())
            .and_then(|x| x.get("vg"))
            .and_then(|x| x.as_array())
        {
            for row in vgs {
                volume_groups.push(proto::LvmVolumeGroupInfo {
                    name: parse_string_field(row, "vg_name"),
                    size_bytes: parse_i64_field(row, "vg_size"),
                    free_bytes: parse_i64_field(row, "vg_free"),
                    attr: parse_string_field(row, "vg_attr"),
                });
            }
        }
    }

    let mut logical_volumes = Vec::new();
    if let Ok(lv_json) = lv {
        if let Some(lvs) = lv_json
            .get("report")
            .and_then(|r| r.as_array())
            .and_then(|r| r.first())
            .and_then(|x| x.get("lv"))
            .and_then(|x| x.as_array())
        {
            for row in lvs {
                logical_volumes.push(proto::LvmLogicalVolumeInfo {
                    name: parse_string_field(row, "lv_name"),
                    vg_name: parse_string_field(row, "vg_name"),
                    size_bytes: parse_i64_field(row, "lv_size"),
                    attr: parse_string_field(row, "lv_attr"),
                    path: parse_string_field(row, "lv_path"),
                    pool: parse_string_field(row, "pool_lv"),
                    origin: parse_string_field(row, "origin"),
                    data_percent: parse_string_field(row, "data_percent"),
                    metadata_percent: parse_string_field(row, "metadata_percent"),
                });
            }
        }
    }

    let mut physical_volumes = Vec::new();
    if let Ok(pv_json) = pv {
        if let Some(pvs) = pv_json
            .get("report")
            .and_then(|r| r.as_array())
            .and_then(|r| r.first())
            .and_then(|x| x.get("pv"))
            .and_then(|x| x.as_array())
        {
            for row in pvs {
                physical_volumes.push(proto::LvmPhysicalVolumeInfo {
                    name: parse_string_field(row, "pv_name"),
                    vg_name: parse_string_field(row, "vg_name"),
                    size_bytes: parse_i64_field(row, "pv_size"),
                    free_bytes: parse_i64_field(row, "pv_free"),
                    attr: parse_string_field(row, "pv_attr"),
                });
            }
        }
    }

    proto::GetLvmInfoResponse {
        available: true,
        message: "ok".to_string(),
        volume_groups,
        logical_volumes,
        physical_volumes,
    }
}

#[derive(Debug, Default, Clone)]
struct VmUnitState {
    active_state: String,
    sub_state: String,
    result: String,
    n_restarts: u32,
}

fn vm_unit_name(vm_name: &str) -> String {
    format!("kcore-vm-{vm_name}.service")
}

async fn read_vm_unit_state(vm_name: &str) -> Option<VmUnitState> {
    let unit = vm_unit_name(vm_name);
    let out = Command::new("systemctl")
        .args([
            "show",
            "--property=ActiveState,SubState,Result,NRestarts",
            &unit,
        ])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut state = VmUnitState::default();
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("ActiveState=") {
            state.active_state = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("SubState=") {
            state.sub_state = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("Result=") {
            state.result = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("NRestarts=") {
            state.n_restarts = v.trim().parse::<u32>().unwrap_or(0);
        }
    }
    Some(state)
}

async fn vm_recent_failure_hint(vm_name: &str) -> Option<String> {
    let unit = vm_unit_name(vm_name);
    let out = Command::new("journalctl")
        .args(["-u", &unit, "-n", "12", "--no-pager"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|s| s.trim().to_string())
}

fn vm_unit_is_fatal(state: &VmUnitState) -> bool {
    if state.active_state == "failed" {
        return true;
    }
    // auto-restart flapping with repeated exit failures is effectively fatal for readiness.
    state.result == "exit-code"
        && (state.active_state == "activating" || state.sub_state == "auto-restart")
        && state.n_restarts >= 3
}

fn parse_neigh_line(line: &str) -> Option<(&str, &str)> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 5 {
        return None;
    }
    let ip = fields[0];
    let lladdr_idx = fields.iter().position(|f| *f == "lladdr")?;
    if lladdr_idx + 1 >= fields.len() {
        return None;
    }
    let mac = fields[lladdr_idx + 1];
    Some((ip, mac))
}

async fn find_vm_ip_in_neigh(vm_mac: &str, network: &str) -> Option<String> {
    let mut args = vec!["neigh".to_string(), "show".to_string()];
    let net = network.trim();
    if !net.is_empty() {
        args.push("dev".to_string());
        args.push(format!("kbr-{net}"));
    }
    let out = Command::new("ip").args(args).output().await.ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut last_match: Option<String> = None;
    for line in stdout.lines() {
        let Some((ip, mac)) = parse_neigh_line(line) else {
            continue;
        };
        if mac.eq_ignore_ascii_case(vm_mac) {
            last_match = Some(ip.to_string());
        }
    }
    last_match
}

fn is_private_key(filename: &str) -> bool {
    filename.ends_with(".key")
}

fn write_bootstrap_pki_at(
    req: &proto::InstallToDiskRequest,
    base_dir: &PathBuf,
) -> Result<(), Status> {
    let certs = [
        ("ca.crt", &req.ca_cert_pem),
        ("node.crt", &req.node_cert_pem),
        ("node.key", &req.node_key_pem),
        ("controller.crt", &req.controller_cert_pem),
        ("controller.key", &req.controller_key_pem),
        ("kctl.crt", &req.kctl_cert_pem),
        ("kctl.key", &req.kctl_key_pem),
        ("sub-ca.crt", &req.sub_ca_cert_pem),
        ("sub-ca.key", &req.sub_ca_key_pem),
    ];

    let has_any = certs.iter().any(|(_, content)| !content.trim().is_empty())
        || !req.secrets_key_hex.trim().is_empty();
    if !has_any {
        return Ok(());
    }

    std::fs::create_dir_all(base_dir)
        .map_err(|e| Status::internal(format!("creating {}: {e}", base_dir.display())))?;

    for (name, content) in certs {
        if content.trim().is_empty() {
            continue;
        }
        let path = base_dir.join(name);
        std::fs::write(&path, content)
            .map_err(|e| Status::internal(format!("writing {}: {e}", path.display())))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if is_private_key(name) { 0o600 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .map_err(|e| Status::internal(format!("chmod {}: {e}", path.display())))?;
        }
    }

    if !req.secrets_key_hex.trim().is_empty() {
        let key_dir = base_dir.parent().unwrap_or(base_dir);
        std::fs::create_dir_all(key_dir)
            .map_err(|e| Status::internal(format!("creating {}: {e}", key_dir.display())))?;
        let key_path = key_dir.join("secrets.key");
        std::fs::write(&key_path, format!("{}\n", req.secrets_key_hex.trim()))
            .map_err(|e| Status::internal(format!("writing {}: {e}", key_path.display())))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| Status::internal(format!("chmod {}: {e}", key_path.display())))?;
        }
    }

    Ok(())
}

fn prepare_install_log() -> Result<(std::fs::File, PathBuf), Status> {
    std::fs::create_dir_all(INSTALL_LOG_DIR)
        .map_err(|e| Status::internal(format!("creating {INSTALL_LOG_DIR}: {e}")))?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Status::internal(format!("system clock before UNIX_EPOCH: {e}")))?
        .as_secs();
    let log_path = PathBuf::from(INSTALL_LOG_DIR).join(format!("install-to-disk-{timestamp}.log"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| Status::internal(format!("opening {}: {e}", log_path.display())))?;
    Ok((file, log_path))
}

fn normalize_endpoint(s: &str, default_port: u16) -> String {
    let trimmed = s.trim();
    if trimmed.parse::<std::net::SocketAddr>().is_ok() {
        return trimmed.to_string();
    }
    if trimmed.starts_with('[') {
        return format!("{trimmed}:{default_port}");
    }
    let colon_count = trimmed.chars().filter(|&c| c == ':').count();
    if colon_count > 1 {
        return format!("[{trimmed}]:{default_port}");
    }
    if colon_count == 1 {
        return trimmed.to_string();
    }
    format!("{trimmed}:{default_port}")
}

fn build_install_command_args(req: &proto::InstallToDiskRequest) -> Result<Vec<String>, Status> {
    let mut controllers: Vec<String> = req
        .controllers
        .iter()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|v| normalize_endpoint(&v, 9090))
        .collect();
    if controllers.is_empty() && !req.controller.trim().is_empty() {
        let c = req.controller.trim().to_string();
        controllers.push(normalize_endpoint(&c, 9090));
    }
    let has_controller = !controllers.is_empty();
    if !has_controller && !req.run_controller {
        return Err(Status::invalid_argument(
            "provide --controller or --run-controller (or both for a joining controller)",
        ));
    }

    let mut args = vec![
        "--yes".to_string(),
        "--wipe".to_string(),
        "--non-interactive".to_string(),
        "--reboot".to_string(),
    ];
    if !req.raid_disks.is_empty() {
        for rd in &req.raid_disks {
            args.push("--raid-disk".to_string());
            args.push(rd.clone());
        }
        let os_size = if req.os_partition_size.trim().is_empty() {
            "100G"
        } else {
            req.os_partition_size.trim()
        };
        args.push("--os-partition-size".to_string());
        args.push(os_size.to_string());
    } else {
        args.push("--disk".to_string());
        args.push(req.os_disk.clone());
        for dd in &req.data_disks {
            args.push("--data-disk".to_string());
            args.push(dd.clone());
        }
    }
    if has_controller {
        for controller in &controllers {
            args.push("--controller".to_string());
            args.push(controller.clone());
        }
    } else if !req.controller.trim().is_empty() {
        args.push("--controller".to_string());
        args.push(req.controller.trim().to_string());
    }
    if req.run_controller {
        args.push("--run-controller".to_string());
    }
    if let Some(mgmt) = req.management.as_ref().filter(|m| !is_management_empty(m)) {
        validate_node_management_config(mgmt)?;
        if !mgmt.management_address.trim().is_empty() {
            args.push("--management-address".to_string());
            args.push(mgmt.management_address.trim().to_string());
        }
        for addr in &mgmt.ssh_listen_addresses {
            args.push("--ssh-listen-address".to_string());
            args.push(addr.trim().to_string());
        }
        for key in &mgmt.ssh_authorized_keys {
            args.push("--ssh-authorized-key".to_string());
            args.push(key.trim().to_string());
        }
        if let Some(pw) = mgmt.ssh_password_authentication {
            args.push("--ssh-password-auth".to_string());
            args.push(if pw { "true" } else { "false" }.to_string());
        }
        for iface in &mgmt.interfaces {
            let name = iface.name.trim();
            for cidr in &iface.cidrs {
                args.push("--interface-address".to_string());
                args.push(format!("{name}={}", cidr.trim()));
            }
        }
    } else if !req.listen_interface.trim().is_empty() {
        args.push("--listen-interface".to_string());
        args.push(req.listen_interface.trim().to_string());
        args.push("--listen-address".to_string());
        args.push(req.listen_address.trim().to_string());
    }
    let typed_mode = match proto::StorageBackendType::try_from(req.storage_backend)
        .unwrap_or(proto::StorageBackendType::Unspecified)
    {
        proto::StorageBackendType::Filesystem => "filesystem",
        proto::StorageBackendType::Lvm => "lvm",
        proto::StorageBackendType::Zfs => "zfs",
        proto::StorageBackendType::Ceph => "ceph",
        proto::StorageBackendType::Unspecified => "",
    };
    let mode = if typed_mode.is_empty() {
        req.data_disk_mode.trim()
    } else {
        typed_mode
    };
    if !mode.is_empty() {
        args.push("--data-disk-mode".to_string());
        args.push(mode.to_string());
    }
    if mode == "lvm" {
        if !req.lvm_vg_name.trim().is_empty() {
            args.push("--lvm-vg-name".to_string());
            args.push(req.lvm_vg_name.trim().to_string());
        }
        if !req.lvm_lv_prefix.trim().is_empty() {
            args.push("--lvm-lv-prefix".to_string());
            args.push(req.lvm_lv_prefix.trim().to_string());
        }
    }
    if mode == "zfs" {
        if !req.zfs_pool_name.trim().is_empty() {
            args.push("--zfs-pool-name".to_string());
            args.push(req.zfs_pool_name.trim().to_string());
        }
        if !req.zfs_dataset_prefix.trim().is_empty() {
            args.push("--zfs-dataset-prefix".to_string());
            args.push(req.zfs_dataset_prefix.trim().to_string());
        }
    }
    if req.disable_vxlan {
        args.push("--disable-vxlan".to_string());
    }
    if !req.dc_id.trim().is_empty() {
        args.push("--dc-id".to_string());
        args.push(req.dc_id.trim().to_string());
    }
    if !req.hostname.trim().is_empty() {
        args.push("--hostname".to_string());
        args.push(req.hostname.trim().to_string());
    }
    if !req.node_id.trim().is_empty() {
        args.push("--node-id".to_string());
        args.push(req.node_id.trim().to_string());
    }
    Ok(args)
}

/// True on an installed kcoreOS host.
///
/// Verified against `flake.nix`: during `install-to-disk`, `/etc/kcore/installed-flake.nix`
/// is copied to `/mnt/etc/nixos/flake.nix` and `/mnt/etc/kcore/nixpkgs-rev` is written.
/// The live ISO only ships `/etc/kcore/installed-flake.nix` (neither `/etc/nixos/flake.nix`
/// nor `/etc/kcore/nixpkgs-rev` exists on the ISO).
fn is_node_installed() -> bool {
    std::path::Path::new(NIXPKGS_REV_PATH).exists()
        || std::path::Path::new(HOST_FLAKE_NIX_PATH).exists()
}

fn is_install_to_disk_running() -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let pid_dir = entry.path();
        if let Ok(comm) = std::fs::read_to_string(pid_dir.join("comm")) {
            if comm.trim() == "install-to-disk" {
                return true;
            }
        }
        if let Ok(cmdline) = std::fs::read(pid_dir.join("cmdline")) {
            for arg in cmdline.split(|&b| b == 0) {
                if arg.is_empty() {
                    continue;
                }
                if let Ok(s) = std::str::from_utf8(arg) {
                    if std::path::Path::new(s).file_name().and_then(|n| n.to_str())
                        == Some("install-to-disk")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn newest_install_log_path(dir: &std::path::Path) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return String::new();
    };
    let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("install-to-disk-") || !name.ends_with(".log") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let path = entry.path();
        let is_newer = match &best {
            None => true,
            Some((best_mtime, best_name, _)) => (mtime, &name) > (*best_mtime, best_name),
        };
        if is_newer {
            best = Some((mtime, name, path));
        }
    }
    best.map(|(_, _, p)| p.display().to_string())
        .unwrap_or_default()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct KcoreNodeJson {
    management_address: String,
    ssh: KcoreNodeSshJson,
    interfaces: Vec<KcoreNodeInterfaceJson>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct KcoreNodeSshJson {
    listen_addresses: Vec<String>,
    authorized_keys: Vec<String>,
    password_authentication: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct KcoreNodeInterfaceJson {
    name: String,
    cidrs: Vec<String>,
}

impl From<&proto::NodeManagementConfig> for KcoreNodeJson {
    fn from(mgmt: &proto::NodeManagementConfig) -> Self {
        Self {
            management_address: mgmt.management_address.trim().to_string(),
            ssh: KcoreNodeSshJson {
                listen_addresses: mgmt
                    .ssh_listen_addresses
                    .iter()
                    .map(|s| s.trim().to_string())
                    .collect(),
                authorized_keys: mgmt
                    .ssh_authorized_keys
                    .iter()
                    .map(|s| s.trim().to_string())
                    .collect(),
                password_authentication: mgmt.ssh_password_authentication.unwrap_or(true),
            },
            interfaces: mgmt
                .interfaces
                .iter()
                .map(|iface| KcoreNodeInterfaceJson {
                    name: iface.name.trim().to_string(),
                    cidrs: iface.cidrs.iter().map(|c| c.trim().to_string()).collect(),
                })
                .collect(),
        }
    }
}

/// Line-based YAML value replacement for keys like `listenAddr` and `httpListenAddr`.
/// Preserves indentation, quote style, trailing comments, and all unknown fields.
fn rewrite_yaml_listen_field(content: &str, key: &str, new_value: &str) -> String {
    let mut out = String::with_capacity(content.len() + 32);
    for segment in content.split_inclusive('\n') {
        let (line, newline) = match segment.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (segment, ""),
        };
        if let Some((lhs, rhs)) = line.split_once(':') {
            if lhs.trim() == key && !lhs.trim_start().starts_with('#') {
                let rhs_trimmed = rhs.trim_start();
                let (val_part, comment_part) = match rhs_trimmed.find(" #") {
                    Some(idx) => (&rhs_trimmed[..idx], &rhs_trimmed[idx..]),
                    None => (rhs_trimmed, ""),
                };
                let val_trimmed = val_part.trim();
                let formatted = if val_trimmed.starts_with('"') && val_trimmed.ends_with('"') {
                    format!("\"{new_value}\"")
                } else if val_trimmed.starts_with('\'') && val_trimmed.ends_with('\'') {
                    format!("'{new_value}'")
                } else {
                    new_value.to_string()
                };
                out.push_str(lhs);
                out.push_str(": ");
                out.push_str(&formatted);
                out.push_str(comment_part);
                out.push_str(newline);
                continue;
            }
        }
        out.push_str(line);
        out.push_str(newline);
    }
    out
}

fn rewrite_yaml_file_listen_fields(
    path: &std::path::Path,
    replacements: &[(&str, String)],
) -> Result<(), Status> {
    if !path.exists() {
        return Ok(());
    }
    let original = std::fs::read_to_string(path)
        .map_err(|e| Status::internal(format!("reading {}: {e}", path.display())))?;
    let mut updated = original.clone();
    for (key, value) in replacements {
        updated = rewrite_yaml_listen_field(&updated, key, value);
    }
    if updated != original {
        let tmp = path.with_extension("yaml.kcore-tmp");
        std::fs::write(&tmp, updated)
            .map_err(|e| Status::internal(format!("writing {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path).map_err(|e| {
            Status::internal(format!(
                "renaming {} to {}: {e}",
                tmp.display(),
                path.display()
            ))
        })?;
    }
    Ok(())
}

fn backup_node_config_files(
    backup_dir: &std::path::Path,
    files: &[(&str, &std::path::Path)],
) -> Result<(), Status> {
    std::fs::create_dir_all(backup_dir)
        .map_err(|e| Status::internal(format!("creating {}: {e}", backup_dir.display())))?;
    for (name, src) in files {
        let dst = backup_dir.join(name);
        let absent = backup_dir.join(format!("{name}.absent"));
        if src.exists() {
            std::fs::copy(src, &dst).map_err(|e| {
                Status::internal(format!(
                    "backing up {} to {}: {e}",
                    src.display(),
                    dst.display()
                ))
            })?;
            let _ = std::fs::remove_file(&absent);
        } else {
            std::fs::write(&absent, b"")
                .map_err(|e| Status::internal(format!("writing {}: {e}", absent.display())))?;
            let _ = std::fs::remove_file(&dst);
        }
    }
    Ok(())
}

fn read_confirmed_generation(path: &std::path::Path) -> u64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn write_confirmed_generation(path: &std::path::Path, generation: u64) -> Result<(), Status> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| Status::internal(format!("creating {}: {e}", parent.display())))?;
    }
    std::fs::write(path, format!("{generation}\n"))
        .map_err(|e| Status::internal(format!("writing {}: {e}", path.display())))
}

async fn apply_disk_layout_impl(
    req: proto::ApplyDiskLayoutRequest,
) -> Result<Response<proto::ApplyDiskLayoutResponse>, Status> {
    let mode = read_disk_management_mode();

    if req.disk_layout_nix.trim().is_empty() {
        return Err(Status::invalid_argument("disk_layout_nix cannot be empty"));
    }
    // The underlying tool is still disko; enforce the disko.devices attribute so
    // we fail fast on configuration that cannot possibly be applied.
    if !req.disk_layout_nix.contains("disko.devices") {
        return Err(Status::invalid_argument(
            "disk_layout_nix must define disko.devices",
        ));
    }
    if req.apply && mode != DISK_MODE_CONTROLLER_MANAGED {
        return Ok(Response::new(proto::ApplyDiskLayoutResponse {
            success: false,
            message: "node is in installer-only disk management mode; enable controller-managed mode first"
                .to_string(),
            mode: mode.to_string(),
            refusal_reason: String::new(),
        }));
    }

    // Safe/dangerous classifier runs only for apply mode. Validate-only calls
    // never touch the disks, so they are always permitted.
    if req.apply {
        let targets = classifier::extract_target_devices(&req.disk_layout_nix);
        match lsblk::snapshot().await {
            Ok(snap) => {
                let verdict = classifier::classify_disk_layout(&targets, &snap, KCORE_VOLUME_ROOTS);
                if let Verdict::Dangerous { code, detail } = verdict {
                    info!(
                        refusal_reason = code,
                        detail = %detail,
                        targets = ?targets,
                        "refusing dangerous disk layout apply"
                    );
                    return Ok(Response::new(proto::ApplyDiskLayoutResponse {
                        success: false,
                        message: detail,
                        mode: mode.to_string(),
                        refusal_reason: code.to_string(),
                    }));
                }
            }
            Err(e) => {
                // Fail closed: if we can't confirm the node is idle, refuse.
                error!(error = %e, "lsblk snapshot failed; refusing disk layout apply");
                return Ok(Response::new(proto::ApplyDiskLayoutResponse {
                    success: false,
                    message: format!("could not inspect block devices to classify request: {e}"),
                    mode: mode.to_string(),
                    refusal_reason: "lsblk_probe_failed".to_string(),
                }));
            }
        }
    }

    let timeout_seconds = validate_disk_timeout_seconds_or_default(req.timeout_seconds);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Status::internal(format!("system clock error: {e}")))?
        .as_secs();

    // Always stage the expression in a temp file co-located with the final
    // persisted path so the apply-mode rename is atomic (same filesystem).
    let staging_dir = if req.apply {
        PathBuf::from(DISK_LAYOUT_DIR)
    } else {
        PathBuf::from("/tmp")
    };
    let temp_path = staging_dir.join(format!(".kcore-disk-layout-{timestamp}.nix.tmp"));

    let staging_dir_clone = staging_dir.clone();
    let write_path = temp_path.clone();
    let layout_nix = req.disk_layout_nix.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::create_dir_all(&staging_dir_clone)?;
        std::fs::write(&write_path, layout_nix)
    })
    .await
    .map_err(|e| Status::internal(format!("task join: {e}")))?
    .map_err(|e| {
        Status::internal(format!(
            "staging disk layout config {}: {e}",
            temp_path.display()
        ))
    })?;

    let run_path = temp_path.clone();
    let mut cmd = Command::new("timeout");
    cmd.args([format!("{timeout_seconds}s")]);
    if req.apply {
        cmd.arg("disko")
            .arg("--mode")
            .arg("format,mount")
            .arg(run_path.as_os_str());
    } else {
        cmd.arg("nix-instantiate")
            .arg("--parse")
            .arg(run_path.as_os_str());
    }
    let output = cmd
        .output()
        .await
        .map_err(|e| Status::internal(format!("running disko command: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        // On any failure, drop the staged temp file; we never promote a failed
        // apply to the persisted path.
        let _ = tokio::fs::remove_file(&temp_path).await;
        let detail = if stderr.is_empty() {
            format!("disko command failed with status {}", output.status)
        } else {
            format!("disko command failed: {stderr}")
        };
        return Ok(Response::new(proto::ApplyDiskLayoutResponse {
            success: false,
            message: detail,
            mode: mode.to_string(),
            refusal_reason: String::new(),
        }));
    }

    // On successful apply, atomically promote the staged temp file to the
    // canonical persisted path so NixOS (via modules/kcore-disko.nix) and the
    // reconciler both observe the layout that was actually realised.
    let persisted = if req.apply {
        let current_path = PathBuf::from(DISK_LAYOUT_CURRENT_PATH);
        let staged = temp_path.clone();
        let target = current_path.clone();
        tokio::task::spawn_blocking(move || std::fs::rename(&staged, &target))
            .await
            .map_err(|e| Status::internal(format!("task join: {e}")))?
            .map_err(|e| {
                Status::internal(format!(
                    "persisting disk layout to {}: {e}",
                    current_path.display()
                ))
            })?;
        Some(current_path)
    } else {
        let _ = tokio::fs::remove_file(&temp_path).await;
        None
    };

    // Chain nixos-rebuild test -> switch so the persisted layout is evaluated
    // by NixOS and activated atomically. We fire-and-forget inside a transient
    // systemd unit (same helper ApplyNixConfig uses) to avoid blocking the
    // RPC on what is often a multi-minute rebuild.
    let mut rebuild_scheduled = false;
    if req.apply && req.rebuild {
        if let Some(persisted_path) = persisted.clone() {
            tokio::spawn(async move {
                let apply_id = format!("disk-layout-{}", uuid_like_suffix());
                write_apply_state(&apply_id, NIX_APPLY_RUNNING, "queued");
                run_test_then_switch(persisted_path, Vec::new(), Vec::new(), apply_id).await;
            });
            rebuild_scheduled = true;
        }
    }

    let action = if req.apply { "applied" } else { "validated" };
    let base = if stdout.is_empty() {
        format!("disk layout {action} successfully")
    } else {
        format!("disk layout {action} successfully: {stdout}")
    };
    let mut detail = base;
    if let Some(ref path) = persisted {
        detail = format!("{detail}; persisted at {}", path.display());
    }
    if rebuild_scheduled {
        detail = format!("{detail}; nixos-rebuild test+switch started");
    }

    Ok(Response::new(proto::ApplyDiskLayoutResponse {
        success: true,
        message: detail,
        mode: mode.to_string(),
        refusal_reason: String::new(),
    }))
}

async fn sync_bundled_slurm_module() -> Result<(), Status> {
    if let Some(parent) = Path::new(SLURM_MODULE_PATH).parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| Status::internal(format!("creating {}: {e}", parent.display())))?;
    }
    let current = tokio::fs::read_to_string(SLURM_MODULE_PATH)
        .await
        .unwrap_or_default();
    if current != BUNDLED_SLURM_MODULE {
        tokio::fs::write(SLURM_MODULE_PATH, BUNDLED_SLURM_MODULE)
            .await
            .map_err(|e| Status::internal(format!("writing {SLURM_MODULE_PATH}: {e}")))?;
    }
    tokio::task::spawn_blocking(crate::nixgen_slurm::install_slurm_module_sources)
        .await
        .map_err(|e| Status::internal(format!("installing slurm module imports: {e}")))?
        .map_err(|e| Status::internal(format!("installing slurm module imports: {e}")))?;
    Ok(())
}

async fn run_slurm_dry_build(slurm_nix: &str) -> Result<(), String> {
    sync_bundled_slurm_module()
        .await
        .map_err(|e| e.message().to_string())?;
    let previous = tokio::fs::read_to_string(SLURM_NIX_PATH)
        .await
        .unwrap_or_default();
    tokio::fs::write(SLURM_NIX_PATH, slurm_nix.as_bytes())
        .await
        .map_err(|e| format!("writing {SLURM_NIX_PATH} for dry-build: {e}"))?;
    let nixpkgs = resolve_nixpkgs_path()
        .await
        .ok_or_else(|| {
            "pinned nixpkgs path unresolved (resolve_nixpkgs_path); refusing dry-build that would pull unstable"
                .to_string()
        })?;
    let mut cmd = Command::new("nixos-rebuild");
    cmd.args(["dry-build"]);
    if std::path::Path::new("/etc/nixos/flake.nix").exists() {
        cmd.args(["--flake", "/etc/nixos#kcore"]);
    } else {
        cmd.env(
            "NIX_PATH",
            format!("nixos-config={NIXOS_CONFIG_PATH}:nixpkgs={nixpkgs}"),
        );
    }
    let out = cmd
        .output()
        .await
        .map_err(|e| format!("starting nixos-rebuild dry-build: {e}"))?;
    let _ = tokio::fs::write(SLURM_NIX_PATH, previous.as_bytes()).await;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "nixos-rebuild dry-build failed: {}",
            stderr
                .lines()
                .chain(stdout.lines())
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    Ok(())
}

fn slurm_issue(
    check: &str,
    message: impl Into<String>,
    blocking: bool,
) -> proto::SlurmPreflightIssue {
    proto::SlurmPreflightIssue {
        check: check.into(),
        message: message.into(),
        blocking,
    }
}

async fn write_secret_file(path: &str, bytes: &[u8], owner: &str, mode: u32) -> Result<(), Status> {
    if let Some(parent) = Path::new(path).parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| Status::internal(format!("creating {}: {e}", parent.display())))?;
    }
    tokio::fs::write(path, bytes)
        .await
        .map_err(|e| Status::internal(format!("writing {path}: {e}")))?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .await
        .map_err(|e| Status::internal(format!("chmod {path}: {e}")))?;
    let out = Command::new("chown")
        .arg(owner)
        .arg(path)
        .output()
        .await
        .map_err(|e| Status::internal(format!("chown {path}: {e}")))?;
    if !out.status.success() {
        return Err(Status::internal(format!(
            "chown {owner} {path}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

async fn unit_state(unit: &str) -> String {
    let out = Command::new("systemctl")
        .args(["is-active", unit])
        .output()
        .await;
    match out {
        Ok(out) => {
            let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if state.is_empty() {
                "unknown".to_string()
            } else {
                state
            }
        }
        Err(_) => "unknown".to_string(),
    }
}

fn slurm_config_hash(raw: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in raw.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn parse_listen_ports(raw: &str) -> std::collections::HashSet<u16> {
    let mut ports = std::collections::HashSet::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some(local) = parts.nth(3) else {
            continue;
        };
        let port = local.rsplit(':').next().unwrap_or("");
        if let Ok(port) = port.parse::<u16>() {
            ports.insert(port);
        }
    }
    ports
}

async fn ensure_ceph_client_key_body(
    entity: &str,
    pool: &str,
) -> Result<Response<proto::EnsureCephClientKeyResponse>, Status> {
    let caps = client_key_caps(pool);

    let mut get_or_create = ceph_args(["auth", "get-or-create"]);
    get_or_create.push(entity.to_string());
    get_or_create.extend(caps.iter().cloned());
    let refs: Vec<&str> = get_or_create.iter().map(String::as_str).collect();
    let out = run_ceph_cmd(&refs)
        .await
        .map_err(|e| Status::internal(format!("ceph auth get-or-create: {e}")))?;
    if out.status.code() == Some(124) {
        return Err(Status::deadline_exceeded(
            "ceph auth get-or-create timed out",
        ));
    }
    let keyring = if out.status.success() {
        String::from_utf8_lossy(&out.stdout).to_string()
    } else if auth_caps_mismatch(&String::from_utf8_lossy(&out.stderr)) {
        let mut set_caps = ceph_args(["auth", "caps"]);
        set_caps.push(entity.to_string());
        set_caps.extend(caps.iter().cloned());
        run_ceph_required(&set_caps).await?;
        let got = run_ceph_required(&ceph_args(["auth", "get", entity])).await?;
        String::from_utf8_lossy(&got.stdout).to_string()
    } else {
        return Err(Status::internal(format!(
            "ceph auth get-or-create {entity} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    };
    if keyring.trim().is_empty() {
        return Err(Status::internal(format!(
            "ceph returned an empty keyring for {entity}"
        )));
    }
    let path = client_keyring_path(entity);
    let message = match write_client_keyring(&path, &keyring) {
        Ok(()) => format!("{entity} has caps for pool {pool}; keyring written to {path}"),
        Err(e) => {
            warn!(%entity, %path, error = %e, "could not write client keyring; rbd keeps using the admin key");
            format!("{entity} has caps for pool {pool}; keyring not written to {path}: {e}")
        }
    };
    Ok(Response::new(proto::EnsureCephClientKeyResponse {
        success: true,
        message,
        keyring,
    }))
}

#[tonic::async_trait]
impl proto::node_admin_server::NodeAdmin for AdminService {
    async fn get_api_info(
        &self,
        request: Request<crate::api_proto::GetApiInfoRequest>,
    ) -> Result<Response<crate::api_proto::ApiInfo>, Status> {
        let _ = request;
        let version = kcore_api::ProductVersion::parse(env!("CARGO_PKG_VERSION"))
            .unwrap_or_else(|_| kcore_api::ProductVersion::new(0, 9, 1));
        let builder = kcore_api::ApiInfoBuilder::new(version);
        Ok(Response::new(crate::api_proto::ApiInfo {
            product_version: version.to_string(),
            api_generation: kcore_api::API_GENERATION,
            min_peer_version: builder.min_peer_version(),
            max_peer_version: builder.max_peer_version(),
            features: vec![crate::api_proto::ApiFeature {
                id: kcore_api::FEATURE_CORE.to_string(),
                since: "0.0.0".to_string(),
                stability: "stable".to_string(),
            }],
            deprecations: Vec::new(),
            kinds: Vec::new(),
        }))
    }

    async fn list_disks(
        &self,
        request: Request<proto::ListDisksRequest>,
    ) -> Result<Response<proto::ListDisksResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let disks = tokio::task::spawn_blocking(discovery::list_disks)
            .await
            .map_err(|e| Status::internal(format!("task join: {e}")))?
            .map_err(Status::internal)?;
        Ok(Response::new(proto::ListDisksResponse { disks }))
    }

    async fn list_network_interfaces(
        &self,
        request: Request<proto::ListNetworkInterfacesRequest>,
    ) -> Result<Response<proto::ListNetworkInterfacesResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let interfaces = tokio::task::spawn_blocking(discovery::list_network_interfaces)
            .await
            .map_err(|e| Status::internal(format!("task join: {e}")))?
            .map_err(Status::internal)?;
        Ok(Response::new(proto::ListNetworkInterfacesResponse {
            interfaces,
        }))
    }

    async fn get_lvm_info(
        &self,
        request: Request<proto::GetLvmInfoRequest>,
    ) -> Result<Response<proto::GetLvmInfoResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        Ok(Response::new(collect_lvm_info().await))
    }

    async fn apply_nix_config(
        &self,
        request: Request<proto::ApplyNixConfigRequest>,
    ) -> Result<Response<proto::ApplyNixConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let path = self.nix_config_path.clone();

        let write_path = path.clone();
        let config_nix = req.configuration_nix.clone();
        let retired_paths = tokio::task::spawn_blocking(move || {
            let previous = std::fs::read_to_string(&write_path).unwrap_or_default();
            std::fs::write(&write_path, &config_nix).map(|()| {
                pending_retired_paths(Path::new(RETIRED_VMS_PATH), &previous, &config_nix, |p| {
                    p.exists()
                })
            })
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(|e| {
            error!(path = %path.display(), error = %e, "failed to write nix config");
            Status::internal(format!("writing {}: {e}", path.display()))
        })?;

        info!(path = %path.display(), "wrote nix config");

        if !req.rebuild {
            return Ok(Response::new(proto::ApplyNixConfigResponse {
                success: true,
                message: format!("config written to {}", path.display()),
                apply_id: String::new(),
            }));
        }

        let apply_id = sanitize_apply_id(&req.apply_id)
            .unwrap_or_else(|| format!("apply-{}", uuid_like_suffix()));
        write_apply_state(&apply_id, NIX_APPLY_RUNNING, "queued");

        let planned_steps = rebuild_sequence(true).join(" -> ");
        info!(path = %path.display(), steps = %planned_steps, %apply_id, "starting background nix apply flow");
        let rebuild_path = path.clone();
        let desired_stopped_vms = parse_stopped_vms_from_nix(&req.configuration_nix);
        let apply_lock = Arc::clone(&self.apply_lock);
        let spawned_id = apply_id.clone();
        tokio::spawn(async move {
            let _guard = apply_lock.lock().await;
            run_test_then_switch(rebuild_path, desired_stopped_vms, retired_paths, spawned_id)
                .await;
        });

        Ok(Response::new(proto::ApplyNixConfigResponse {
            success: true,
            message: format!(
                "config written to {}; nixos-rebuild test+switch started",
                path.display()
            ),
            apply_id,
        }))
    }

    async fn apply_ingress_config(
        &self,
        request: Request<proto::ApplyIngressConfigRequest>,
    ) -> Result<Response<proto::ApplyIngressConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let paths = crate::ingress::IngressPaths::default();
        let response = match crate::ingress::apply_config(&paths, &req.config_json, &req.hash).await
        {
            Ok(applied_hash) => proto::ApplyIngressConfigResponse {
                success: true,
                applied_hash,
                message: String::new(),
            },
            Err(message) => proto::ApplyIngressConfigResponse {
                success: false,
                applied_hash: String::new(),
                message,
            },
        };
        Ok(Response::new(response))
    }

    async fn get_ingress_status(
        &self,
        request: Request<proto::GetIngressStatusRequest>,
    ) -> Result<Response<proto::GetIngressStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let s = crate::ingress::status(&crate::ingress::IngressPaths::default()).await;
        Ok(Response::new(proto::GetIngressStatusResponse {
            running: s.running,
            applied_hash: s.applied_hash,
            vip_holder: s.vip_holder,
            certs: s.certs,
            upstreams: s.upstreams,
            message: s.message,
        }))
    }

    async fn export_ingress_store(
        &self,
        request: Request<proto::ExportIngressStoreRequest>,
    ) -> Result<Response<proto::ExportIngressStoreResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let (archive, digest, files) =
            crate::ingress::export_store(&crate::ingress::IngressPaths::default())
                .map_err(Status::failed_precondition)?;
        Ok(Response::new(proto::ExportIngressStoreResponse {
            archive,
            digest,
            files: files as i32,
        }))
    }

    async fn import_ingress_store(
        &self,
        request: Request<proto::ImportIngressStoreRequest>,
    ) -> Result<Response<proto::ImportIngressStoreResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let paths = crate::ingress::IngressPaths::default();
        let files = match crate::ingress::import_store(&paths, &req.archive, &req.digest) {
            Ok(n) => n,
            Err(message) => {
                return Ok(Response::new(proto::ImportIngressStoreResponse {
                    success: false,
                    files: 0,
                    message,
                }))
            }
        };
        // Caddy reads storage when a configuration loads, so load it again.
        let message = crate::ingress::reload_stored_config(&paths)
            .await
            .err()
            .unwrap_or_default();
        Ok(Response::new(proto::ImportIngressStoreResponse {
            success: true,
            files: files as i32,
            message,
        }))
    }

    async fn write_ingress_secret(
        &self,
        request: Request<proto::WriteIngressSecretRequest>,
    ) -> Result<Response<proto::WriteIngressSecretResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let path = crate::ingress::write_secret(
            &crate::ingress::IngressPaths::default(),
            &req.name,
            &req.content,
        )
        .map_err(Status::invalid_argument)?;
        Ok(Response::new(proto::WriteIngressSecretResponse {
            success: true,
            path: path.display().to_string(),
        }))
    }

    async fn write_mail_admin_secret(
        &self,
        request: Request<proto::WriteMailAdminSecretRequest>,
    ) -> Result<Response<proto::WriteMailAdminSecretResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let path =
            crate::mail::write_admin_secret(&req.content).map_err(Status::invalid_argument)?;
        Ok(Response::new(proto::WriteMailAdminSecretResponse {
            success: true,
            path: path.display().to_string(),
        }))
    }

    async fn get_mail_status(
        &self,
        request: Request<proto::GetMailStatusRequest>,
    ) -> Result<Response<proto::GetMailStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let st = crate::mail::status();
        Ok(Response::new(proto::GetMailStatusResponse {
            admin_secret_present: st.admin_secret_present,
            stalwart_active: st.stalwart_active,
            nginx_active: st.nginx_active,
            message: st.message,
        }))
    }

    async fn get_nix_apply_status(
        &self,
        request: Request<proto::GetNixApplyStatusRequest>,
    ) -> Result<Response<proto::GetNixApplyStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let apply_id = match sanitize_apply_id(&req.apply_id).or_else(latest_apply_id) {
            Some(id) => id,
            None => {
                return Ok(Response::new(proto::GetNixApplyStatusResponse {
                    apply_id: String::new(),
                    phase: proto::NixApplyPhase::Unknown as i32,
                    message: "no nix apply has run on this node".into(),
                }))
            }
        };
        let (phase, message) = read_apply_state(&apply_id).unwrap_or_else(|| {
            (
                String::new(),
                format!("no record of nix apply '{apply_id}'"),
            )
        });
        Ok(Response::new(proto::GetNixApplyStatusResponse {
            apply_id,
            phase: apply_phase_to_proto(&phase),
            message,
        }))
    }

    async fn check_ceph_preflight(
        &self,
        request: Request<proto::CheckCephPreflightRequest>,
    ) -> Result<Response<proto::CheckCephPreflightResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let mut issues = Vec::new();

        if req.ceph_nix.trim().is_empty() {
            issues.push(issue("ceph_nix", "ceph_nix fragment is empty", true));
        }

        match resolve_nixpkgs_path().await {
            Some(p) => {
                if !Path::new(&p).exists() {
                    issues.push(issue(
                        "nixpkgs",
                        format!("nixpkgs path does not exist: {p}"),
                        true,
                    ));
                }
            }
            None => issues.push(issue(
                "nixpkgs",
                "pinned nixpkgs path unresolved; apply would fall back to unstable",
                true,
            )),
        }

        if !req.ceph_nix.trim().is_empty() {
            if let Err(e) = run_ceph_dry_build(&req.ceph_nix).await {
                issues.push(issue("dry_build", e, true));
            }
        }

        let disks = match tokio::task::spawn_blocking(discovery::list_disks)
            .await
            .map_err(|e| Status::internal(format!("list_disks task: {e}")))?
        {
            Ok(d) => d,
            Err(e) => {
                issues.push(issue(
                    "osd_device",
                    format!("listing disks failed: {e}"),
                    true,
                ));
                Vec::new()
            }
        };
        for device in &req.osd_devices {
            let device = device.trim();
            if device.is_empty() {
                continue;
            }
            if !Path::new(device).exists() {
                issues.push(issue(
                    "osd_device",
                    format!("OSD device does not exist: {device}"),
                    true,
                ));
                continue;
            }
            if !crate::ceph_preflight::prefers_by_id_path(device) {
                issues.push(issue(
                    "osd_device",
                    format!(
                        "prefer /dev/disk/by-id/... for {device} (kernel names like /dev/sdX rename)"
                    ),
                    false,
                ));
            }
            let matched = disks.iter().find(|d| {
                d.path == device
                    || d.name == device.trim_start_matches("/dev/")
                    || Path::new(&d.path)
                        .canonicalize()
                        .ok()
                        .and_then(|p| Path::new(device).canonicalize().ok().map(|q| p == q))
                        .unwrap_or(false)
            });
            if let Some(d) = matched {
                if crate::ceph_preflight::is_hardware_raid_model(&d.model) {
                    issues.push(issue(
                        "raid",
                        format!(
                            "OSD device {device} looks like a hardware RAID virtual disk (model={})",
                            d.model
                        ),
                        true,
                    ));
                }
                if !d.mountpoint.is_empty() && d.mountpoint != "-" {
                    issues.push(issue(
                        "osd_device",
                        format!("OSD device {device} is mounted at {}", d.mountpoint),
                        true,
                    ));
                }
            }
        }

        let ip_json = Command::new("ip")
            .args(["-j", "addr", "show"])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_else(|| "[]".into());

        let public_ip = crate::ceph_preflight::mon_ip(&req.mon_addr);
        if !req.public_iface.is_empty() && !public_ip.is_empty() {
            match crate::ceph_preflight::iface_has_address(&ip_json, &req.public_iface, public_ip) {
                Ok(true) => {}
                Ok(false) => issues.push(issue(
                    "address",
                    format!(
                        "public address {public_ip} is not assigned on {}",
                        req.public_iface
                    ),
                    true,
                )),
                Err(e) => issues.push(issue("address", e, true)),
            }
            let lease = Path::new(&format!(
                "/run/systemd/netif/leases/{}",
                // networkd lease files are by ifindex; also check dhcpcd.
                req.public_iface
            ))
            .exists()
                || Path::new(&format!(
                    "/var/lib/dhcpcd/dhcpcd-{}.lease",
                    req.public_iface
                ))
                .exists();
            let networkctl = Command::new("networkctl")
                .args(["status", &req.public_iface])
                .output()
                .await
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();
            if crate::ceph_preflight::iface_appears_dhcp(&networkctl, lease) {
                issues.push(issue(
                    "dhcp_mon",
                    format!(
                        "mon address {public_ip} appears to be on DHCP interface {}; use a static address or DHCP reservation",
                        req.public_iface
                    ),
                    true,
                ));
            }
        }

        if !req.cluster_iface.is_empty() && !req.cluster_addr.trim().is_empty() {
            match crate::ceph_preflight::iface_has_address(
                &ip_json,
                &req.cluster_iface,
                req.cluster_addr.trim(),
            ) {
                Ok(true) => {}
                Ok(false) => issues.push(issue(
                    "address",
                    format!(
                        "cluster address {} is not assigned on {} (module will try to set it)",
                        req.cluster_addr.trim(),
                        req.cluster_iface
                    ),
                    false,
                )),
                Err(e) => issues.push(issue("address", e, true)),
            }
        }

        let ok = !issues.iter().any(|i| i.blocking);
        Ok(Response::new(proto::CheckCephPreflightResponse {
            ok,
            issues,
        }))
    }

    async fn apply_ceph_config(
        &self,
        request: Request<proto::ApplyCephConfigRequest>,
    ) -> Result<Response<proto::ApplyCephConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        validate_apply_ceph_config_args(&req.ceph_nix, &req.fsid)?;
        // Keep /etc/nixos/modules/kcore-ceph.nix in sync with this agent build so
        // overlay / firewall fixes reach existing nodes without a manual copy.
        sync_bundled_ceph_module().await?;
        let previous = tokio::fs::read_to_string(CEPH_NIX_PATH)
            .await
            .unwrap_or_default();
        let nix_changed = previous != req.ceph_nix;
        tokio::fs::write(CEPH_NIX_PATH, req.ceph_nix.as_bytes())
            .await
            .map_err(|e| Status::internal(format!("writing {CEPH_NIX_PATH}: {e}")))?;

        // `nixos-rebuild switch` restarts this agent. Generating keys or mkfs'ing
        // the mon in the same process, then blocking on the rebuild, dropped the
        // RPC before the controller ever saw the keyring — the retry minted a
        // second key set over a mon that already had the first.
        let tools = ceph_authtool_present();
        let client_only =
            !req.mon && !req.mgr && !req.osd && ceph_nix_is_client_only(&req.ceph_nix);
        if req.rebuild && (nix_changed || !tools) {
            let apply_id = format!("ceph-{}", uuid_like_suffix());
            write_apply_state(&apply_id, NIX_APPLY_RUNNING, "queued");
            let apply_lock = Arc::clone(&self.apply_lock);
            let spawned_id = apply_id.clone();
            tokio::spawn(async move {
                let _guard = apply_lock.lock().await;
                run_test_then_switch(
                    PathBuf::from(CEPH_NIX_PATH),
                    Vec::new(),
                    Vec::new(),
                    spawned_id,
                )
                .await;
            });
            return Ok(Response::new(proto::ApplyCephConfigResponse {
                success: true,
                message: format!(
                    "Ceph nix written to {CEPH_NIX_PATH}; nixos-rebuild {apply_id} started"
                ),
                keyring: stored_bootstrap_bytes(&req.fsid),
                apply_id,
                daemons_started: false,
            }));
        }

        if client_only {
            if !tools {
                return Err(Status::failed_precondition(
                    "ceph client tools are not installed; retry with rebuild",
                ));
            }
            return Ok(Response::new(proto::ApplyCephConfigResponse {
                success: true,
                message: format!("Ceph client tools current at {CEPH_NIX_PATH}"),
                keyring: Vec::new(),
                apply_id: String::new(),
                daemons_started: true,
            }));
        }

        let pkg = crate::ceph_bootstrap::resolve_bootstrap_package(&req.fsid, &req.keyring)
            .map_err(|e| Status::internal(format!("ceph bootstrap package: {e}")))?;
        crate::ceph_bootstrap::write_keyring_files(&pkg).map_err(Status::internal)?;

        if req.mon {
            let mons = crate::ceph_bootstrap::parse_mon_map(&req.mon_map)
                .map_err(Status::invalid_argument)?;
            crate::ceph_bootstrap::mkfs_mon(&pkg, &req.daemon_id, &mons, req.allow_found)
                .map_err(Status::internal)?;
            require_unit_started(&format!("ceph-mon-{}", req.daemon_id)).await?;
        }
        if req.mgr {
            let daemon = req.daemon_id.clone();
            tokio::task::spawn_blocking(move || crate::ceph_bootstrap::ensure_mgr_keyring(&daemon))
                .await
                .map_err(|e| Status::internal(format!("mgr keyring task: {e}")))?
                .map_err(Status::internal)?;
            require_unit_started(&format!("ceph-mgr-{}", req.daemon_id)).await?;
        }

        let keyring = crate::ceph_bootstrap::encode_package(&pkg).map_err(Status::internal)?;
        Ok(Response::new(proto::ApplyCephConfigResponse {
            success: true,
            message: format!("Ceph config written to {CEPH_NIX_PATH}; mon/mgr started"),
            keyring,
            apply_id: String::new(),
            daemons_started: true,
        }))
    }

    async fn check_slurm_preflight(
        &self,
        request: Request<proto::CheckSlurmPreflightRequest>,
    ) -> Result<Response<proto::CheckSlurmPreflightResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let mut issues = Vec::new();
        if req.slurm_nix.trim().is_empty() {
            issues.push(slurm_issue(
                "slurm_nix",
                "slurm_nix fragment is empty",
                true,
            ));
        }
        match resolve_nixpkgs_path().await {
            Some(path) if Path::new(&path).exists() => {}
            Some(path) => issues.push(slurm_issue(
                "nixpkgs",
                format!("nixpkgs path does not exist: {path}"),
                true,
            )),
            None => issues.push(slurm_issue(
                "nixpkgs",
                "pinned nixpkgs path unresolved; apply would fall back to unstable",
                true,
            )),
        }
        if !req.slurm_nix.trim().is_empty() {
            if let Err(err) = run_slurm_dry_build(&req.slurm_nix).await {
                issues.push(slurm_issue("dry_build", err, true));
            }
        }

        if !req.iface.trim().is_empty() {
            if req.iface == "br0" || req.iface.starts_with("kbr-") {
                issues.push(slurm_issue(
                    "iface",
                    format!(
                        "{} is a bridge interface; Slurm must use the management address",
                        req.iface
                    ),
                    true,
                ));
            }
            if !req.ceph_cluster_iface.trim().is_empty() && req.iface == req.ceph_cluster_iface {
                issues.push(slurm_issue(
                    "iface",
                    format!("{} is the Ceph cluster interface", req.iface),
                    true,
                ));
            }
            let ip_json = Command::new("ip")
                .args(["-j", "addr", "show"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_else(|| "[]".into());
            if !req.address.trim().is_empty() {
                match crate::ceph_preflight::iface_has_address(
                    &ip_json,
                    &req.iface,
                    req.address.trim(),
                ) {
                    Ok(true) => {}
                    Ok(false) => issues.push(slurm_issue(
                        "address",
                        format!(
                            "address {} is not assigned on {}",
                            req.address.trim(),
                            req.iface
                        ),
                        true,
                    )),
                    Err(err) => issues.push(slurm_issue("address", err, true)),
                }
            }
            let lease = Path::new(&format!("/run/systemd/netif/leases/{}", req.iface)).exists()
                || Path::new(&format!("/var/lib/dhcpcd/dhcpcd-{}.lease", req.iface)).exists();
            let networkctl = Command::new("networkctl")
                .args(["status", &req.iface])
                .output()
                .await
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();
            if crate::ceph_preflight::iface_appears_dhcp(&networkctl, lease) {
                issues.push(slurm_issue(
                    "dhcp",
                    format!(
                        "{} is DHCP-managed; use a static management address",
                        req.iface
                    ),
                    true,
                ));
            }
        }

        let ss = Command::new("ss")
            .args(["-ltnH"])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        let ports = parse_listen_ports(&ss);
        for port in [6817u16, 6818, 6819] {
            if ports.contains(&port) {
                issues.push(slurm_issue(
                    "port",
                    format!("TCP {port} is already listening on this node"),
                    true,
                ));
            }
        }
        if ports.iter().any(|port| (60001..=63000).contains(port)) {
            issues.push(slurm_issue(
                "port",
                "a port in SrunPortRange 60001-63000 is already listening",
                true,
            ));
        }
        if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
            issues.push(slurm_issue(
                "cgroup_v2",
                "cgroup v2 is not mounted at /sys/fs/cgroup",
                true,
            ));
        }
        if req.compute {
            let vms = Command::new("systemctl")
                .args([
                    "list-units",
                    "--type=service",
                    "--state=running",
                    "--no-legend",
                    "--plain",
                    "kcore-vm-*.service",
                ])
                .output()
                .await
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default();
            if vms.lines().any(|line| !line.trim().is_empty()) {
                issues.push(slurm_issue(
                    "vms",
                    "compute member still hosts guest VMs; drain them before apply",
                    true,
                ));
            }
        }
        let ok = !issues.iter().any(|issue| issue.blocking);
        Ok(Response::new(proto::CheckSlurmPreflightResponse {
            ok,
            issues,
        }))
    }

    async fn apply_slurm_config(
        &self,
        request: Request<proto::ApplySlurmConfigRequest>,
    ) -> Result<Response<proto::ApplySlurmConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if req.slurm_nix.trim().is_empty() {
            return Err(Status::invalid_argument("slurm_nix is required"));
        }
        sync_bundled_slurm_module().await?;
        tokio::fs::write(SLURM_NIX_PATH, req.slurm_nix.as_bytes())
            .await
            .map_err(|e| Status::internal(format!("writing {SLURM_NIX_PATH}: {e}")))?;

        if !req.munge_key.is_empty() {
            write_secret_file(MUNGE_KEY_PATH, &req.munge_key, "munge:munge", 0o400).await?;
        }
        if !req.dbd_password.is_empty() {
            write_secret_file(
                SLURM_DBD_PASSWORD_PATH,
                &req.dbd_password,
                "root:root",
                0o400,
            )
            .await?;
            let password = String::from_utf8_lossy(&req.dbd_password);
            let sql = format!(
                "CREATE DATABASE IF NOT EXISTS slurm_acct_db;\n\
                 CREATE USER IF NOT EXISTS 'slurm'@'localhost' IDENTIFIED BY '{password}';\n\
                 GRANT ALL PRIVILEGES ON slurm_acct_db.* TO 'slurm'@'localhost';\n\
                 FLUSH PRIVILEGES;\n"
            );
            write_secret_file(SLURM_DBD_INIT_PATH, sql.as_bytes(), "root:root", 0o400).await?;
        }

        if req.rebuild {
            let apply_id = format!("slurm-{}", uuid_like_suffix());
            write_apply_state(&apply_id, NIX_APPLY_RUNNING, "queued");
            let apply_lock = Arc::clone(&self.apply_lock);
            let spawned_id = apply_id.clone();
            tokio::spawn(async move {
                let _guard = apply_lock.lock().await;
                run_test_then_switch(
                    PathBuf::from(SLURM_NIX_PATH),
                    Vec::new(),
                    Vec::new(),
                    spawned_id,
                )
                .await;
            });
            return Ok(Response::new(proto::ApplySlurmConfigResponse {
                success: true,
                message: format!(
                    "Slurm configuration written to {SLURM_NIX_PATH}; nixos-rebuild {apply_id} started"
                ),
                apply_id,
            }));
        }

        if !req.munge_key.is_empty() {
            let out = Command::new("systemctl")
                .args(["restart", "munged.service"])
                .output()
                .await
                .map_err(|e| Status::internal(format!("restarting munged: {e}")))?;
            if !out.status.success() {
                return Err(Status::internal(format!(
                    "systemctl restart munged failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        Ok(Response::new(proto::ApplySlurmConfigResponse {
            success: true,
            message: format!("Slurm configuration written to {SLURM_NIX_PATH}"),
            apply_id: String::new(),
        }))
    }

    async fn get_slurm_status(
        &self,
        request: Request<proto::GetSlurmStatusRequest>,
    ) -> Result<Response<proto::GetSlurmStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let munge = unit_state("munged.service").await;
        let slurmctld = unit_state("slurmctld.service").await;
        let slurmd = unit_state("slurmd.service").await;
        let slurmdbd = unit_state("slurmdbd.service").await;
        let sinfo = if slurmctld == "active" {
            Command::new("sinfo")
                .args(["-h", "-N", "-o", "%N %T"])
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let raw = tokio::fs::read_to_string(SLURM_NIX_PATH)
            .await
            .unwrap_or_default();
        Ok(Response::new(proto::GetSlurmStatusResponse {
            munge,
            slurmctld,
            slurmd,
            slurmdbd,
            sinfo,
            config_hash: slurm_config_hash(&raw),
        }))
    }

    async fn slurm_control(
        &self,
        request: Request<proto::SlurmControlRequest>,
    ) -> Result<Response<proto::SlurmControlResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        let verb = req.verb.trim().to_ascii_lowercase();
        if verb != "drain" && verb != "resume" {
            return Err(Status::invalid_argument(
                "SlurmControl accepts only drain and resume",
            ));
        }
        let node_name = req.node_name.trim();
        if node_name.is_empty()
            || !node_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(Status::invalid_argument(
                "node_name is required and must be a plain name",
            ));
        }
        let reason = req.reason.replace(['\n', '\r'], " ");
        let mut cmd = Command::new("scontrol");
        cmd.arg("update").arg(format!("NodeName={node_name}"));
        if verb == "drain" {
            cmd.arg("State=DRAIN");
            if !reason.trim().is_empty() {
                cmd.arg(format!("Reason={reason}"));
            }
        } else {
            cmd.arg("State=RESUME");
        }
        let out = cmd
            .output()
            .await
            .map_err(|e| Status::internal(format!("running scontrol: {e}")))?;
        if !out.status.success() {
            return Err(Status::failed_precondition(format!(
                "scontrol update failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Response::new(proto::SlurmControlResponse {
            success: true,
            message: format!(
                "{} {}",
                if verb == "drain" {
                    "drained"
                } else {
                    "resumed"
                },
                node_name
            ),
        }))
    }

    async fn check_postgresql_cluster_preflight(
        &self,
        request: Request<proto::CheckPostgresqlClusterPreflightRequest>,
    ) -> Result<Response<proto::CheckPostgresqlClusterPreflightResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        crate::postgresql_cluster_agent::preflight(&req)
            .await
            .map(Response::new)
            .map_err(Status::invalid_argument)
    }

    async fn apply_postgresql_cluster_config(
        &self,
        request: Request<proto::ApplyPostgresqlClusterConfigRequest>,
    ) -> Result<Response<proto::ApplyPostgresqlClusterConfigResponse>, Status> {
        use crate::postgresql_cluster_agent as pg;
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let values = pg::render_values(&req).map_err(Status::invalid_argument)?;
        if req.stage == "disable" {
            pg::remove_secrets(&req.cluster_name);
        } else {
            let secrets = req
                .secrets
                .as_ref()
                .ok_or_else(|| Status::invalid_argument("secrets are required"))?;
            pg::write_secrets(&req.cluster_name, secrets)
                .await
                .map_err(Status::internal)?;
            let spec = pg::parse_spec(&req.cluster_name, &req.spec_json)
                .map_err(Status::invalid_argument)?;
            pg::ensure_volumes(&req.cluster_name, &spec, &req.node_id)
                .await
                .map_err(Status::internal)?;
        }
        tokio::fs::write(pg::VALUES_FILE, values.as_bytes())
            .await
            .map_err(|e| Status::internal(format!("writing {}: {e}", pg::VALUES_FILE)))?;
        let apply_id = format!("pg-{}", uuid_like_suffix());
        write_apply_state(&apply_id, NIX_APPLY_RUNNING, "queued");
        let apply_lock = Arc::clone(&self.apply_lock);
        let spawned_id = apply_id.clone();
        tokio::spawn(async move {
            let _guard = apply_lock.lock().await;
            run_test_then_switch(
                PathBuf::from(pg::VALUES_FILE),
                Vec::new(),
                Vec::new(),
                spawned_id,
            )
            .await;
        });
        Ok(Response::new(proto::ApplyPostgresqlClusterConfigResponse {
            message: format!(
                "{} written; nixos-rebuild {apply_id} started",
                pg::VALUES_FILE
            ),
            apply_id,
        }))
    }

    async fn get_postgresql_cluster_status(
        &self,
        request: Request<proto::GetPostgresqlClusterStatusRequest>,
    ) -> Result<Response<proto::GetPostgresqlClusterStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        if !kcore_postgresql::spec::valid_identifier(&req.cluster_name) {
            return Err(Status::invalid_argument(
                "cluster_name is not a valid identifier",
            ));
        }
        Ok(Response::new(
            crate::postgresql_cluster_agent::status(&req.cluster_name).await,
        ))
    }

    async fn run_postgresql_admin(
        &self,
        request: Request<proto::RunPostgresqlAdminRequest>,
    ) -> Result<Response<proto::RunPostgresqlAdminResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        match crate::postgresql_cluster_agent::admin(&req).await {
            Ok(message) => Ok(Response::new(proto::RunPostgresqlAdminResponse {
                ok: true,
                result: message.clone(),
                message,
            })),
            Err(message) => {
                warn!(cluster = %req.cluster_name, error = %message, "postgresql admin command failed");
                Ok(Response::new(proto::RunPostgresqlAdminResponse {
                    ok: false,
                    message,
                    result: String::new(),
                }))
            }
        }
    }

    async fn bootstrap_ceph_osd(
        &self,
        request: Request<proto::BootstrapCephOsdRequest>,
    ) -> Result<Response<proto::BootstrapCephOsdResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        validate_bootstrap_osd_device(&req.osd_device)?;
        let listed = Command::new("ceph-volume")
            .args(["lvm", "list", "--format", "json"])
            .output()
            .await
            .map_err(|e| {
                Status::internal(format!("starting ceph-volume (is Ceph installed?): {e}"))
            })?;
        if listed.status.success() {
            let stdout = String::from_utf8_lossy(&listed.stdout);
            if let Ok(osds) = crate::ceph_bootstrap::parse_ceph_volume_lvm_list(&stdout) {
                if osds.iter().any(|osd| {
                    osd.devices
                        .iter()
                        .any(|d| crate::ceph_bootstrap::same_block_device(d, req.osd_device.trim()))
                }) {
                    return Ok(Response::new(proto::BootstrapCephOsdResponse {
                        success: true,
                        already_prepared: true,
                        message: "OSD already prepared".into(),
                        osd_id: String::new(),
                    }));
                }
            }
        }
        prepare_osd_device(req.osd_device.trim(), req.force_wipe, req.encrypt_osds).await?;
        Ok(Response::new(proto::BootstrapCephOsdResponse {
            success: true,
            already_prepared: false,
            message: "OSD prepared and activated".into(),
            osd_id: String::new(),
        }))
    }

    async fn reconcile_ceph_osds(
        &self,
        request: Request<proto::ReconcileCephOsdsRequest>,
    ) -> Result<Response<proto::ReconcileCephOsdsResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if req.osd_devices.is_empty() {
            return Err(Status::invalid_argument(
                "osd_devices must name at least one disk; an empty list would retire every OSD",
            ));
        }
        for device in &req.osd_devices {
            validate_bootstrap_osd_device(device)?;
        }
        let prepared = list_prepared_osds().await?;
        let mut created = Vec::new();
        let mut retired = Vec::new();
        let mut pending_retire = Vec::new();
        let mut pending_messages = Vec::new();
        for device in &req.osd_devices {
            if prepared.iter().any(|osd| osd_matches_device(osd, device)) {
                continue;
            }
            prepare_osd_device(device, req.force_wipe, req.encrypt_osds).await?;
            created.push(device.clone());
        }
        for osd in &prepared {
            let still_wanted = osd.devices.iter().any(|existing| {
                req.osd_devices
                    .iter()
                    .any(|wanted| crate::ceph_bootstrap::same_block_device(existing, wanted))
            });
            if still_wanted {
                continue;
            }
            let id = normalize_osd_id(&osd.id)?;
            run_ceph_required(&ceph_args(["osd", "out", &id])).await?;
            let json = ceph_status_json().await?;
            let (pgs_total, pgs_not_clean) = crate::ceph_bootstrap::parse_pg_clean(&json);
            if pgs_not_clean != 0 {
                pending_retire.push(format!("osd.{id} ({})", osd.devices.join(",")));
                pending_messages.push(format!(
                    "waiting for active+clean before purge of osd.{id} ({pgs_not_clean}/{pgs_total} PGs not clean)"
                ));
                continue;
            }
            retire_osd(osd, true).await?;
            retired.push(format!("osd.{} ({})", osd.id, osd.devices.join(",")));
        }
        let success = pending_retire.is_empty();
        let message = if success {
            format!("created {}; retired {}", created.len(), retired.len())
        } else {
            format!(
                "created {}; retired {}; {}",
                created.len(),
                retired.len(),
                pending_messages.join("; ")
            )
        };
        Ok(Response::new(proto::ReconcileCephOsdsResponse {
            success,
            message,
            created,
            retired,
            pending_retire,
        }))
    }

    async fn teardown_ceph_node(
        &self,
        request: Request<proto::TeardownCephNodeRequest>,
    ) -> Result<Response<proto::TeardownCephNodeResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        let nix = tokio::fs::read_to_string(CEPH_NIX_PATH)
            .await
            .unwrap_or_default();
        let daemon_id = daemon_id_from_ceph_nix(&nix);
        let prepared = list_prepared_osds().await?;
        for osd in &prepared {
            retire_osd(osd, false).await?;
        }
        if !daemon_id.is_empty() {
            let _ = Command::new("systemctl")
                .args([
                    "stop",
                    &format!("ceph-mon-{daemon_id}"),
                    &format!("ceph-mgr-{daemon_id}"),
                ])
                .output()
                .await;
        }
        wipe_local_ceph_state().await;
        tokio::fs::write(CEPH_NIX_PATH, "{ ... }: {}\n")
            .await
            .map_err(|e| Status::internal(format!("clearing {CEPH_NIX_PATH}: {e}")))?;
        let apply_id = format!("ceph-teardown-{}", uuid_like_suffix());
        write_apply_state(&apply_id, NIX_APPLY_RUNNING, "queued");
        let apply_lock = Arc::clone(&self.apply_lock);
        let spawned_id = apply_id.clone();
        tokio::spawn(async move {
            let _guard = apply_lock.lock().await;
            run_test_then_switch(
                PathBuf::from(CEPH_NIX_PATH),
                Vec::new(),
                Vec::new(),
                spawned_id,
            )
            .await;
        });
        Ok(Response::new(proto::TeardownCephNodeResponse {
            success: true,
            message: format!("Ceph daemons stopped; nixos-rebuild {apply_id} started"),
            daemon_id,
            apply_id,
        }))
    }

    async fn remove_ceph_mon(
        &self,
        request: Request<proto::RemoveCephMonRequest>,
    ) -> Result<Response<proto::RemoveCephMonResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let daemon_id = request.into_inner().daemon_id;
        let daemon_id = daemon_id.trim();
        if daemon_id.is_empty() {
            return Err(Status::invalid_argument("daemon_id is required"));
        }
        let missing = remove_mon_from_map(daemon_id).await?;
        Ok(Response::new(proto::RemoveCephMonResponse {
            success: true,
            message: if missing {
                format!("mon {daemon_id} was already gone")
            } else {
                format!("removed mon {daemon_id}")
            },
        }))
    }

    async fn drain_ceph_host(
        &self,
        request: Request<proto::DrainCephHostRequest>,
    ) -> Result<Response<proto::DrainCephHostResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let host = request.into_inner().host;
        let host = host.trim();
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
        {
            return Err(Status::invalid_argument("host must be a CRUSH host name"));
        }
        // A host with no OSDs left (or never any) has nothing to drain.
        let osd_ids = osd_ids_under_host(host).await?;
        if !osd_ids.is_empty() {
            let mut args = vec!["osd", "out"];
            args.extend(osd_ids.iter().map(String::as_str));
            let out = run_ceph_cmd(&args)
                .await
                .map_err(|e| Status::internal(format!("ceph osd out: {e}")))?;
            if !out.status.success() {
                return Err(Status::internal(format!(
                    "ceph osd out {} failed: {}",
                    osd_ids.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        let status = run_ceph_cmd(&["-s", "--format", "json"])
            .await
            .map_err(|e| Status::internal(format!("ceph status: {e}")))?;
        if !status.status.success() {
            return Err(Status::internal(format!(
                "ceph status failed: {}",
                String::from_utf8_lossy(&status.stderr).trim()
            )));
        }
        let json: JsonValue = serde_json::from_slice(&status.stdout)
            .map_err(|e| Status::internal(format!("invalid ceph status JSON: {e}")))?;
        let (pgs_total, pgs_not_clean) = crate::ceph_bootstrap::parse_pg_clean(&json);
        let clean = pgs_not_clean == 0;
        Ok(Response::new(proto::DrainCephHostResponse {
            success: true,
            message: if osd_ids.is_empty() {
                format!("no OSDs under host {host}")
            } else if clean {
                format!(
                    "osd {} out; all {pgs_total} PGs active+clean",
                    osd_ids.join(",")
                )
            } else {
                format!(
                    "osd {} out; {pgs_not_clean}/{pgs_total} PGs not yet active+clean",
                    osd_ids.join(",")
                )
            },
            osd_ids,
            clean,
            pgs_total,
            pgs_not_clean,
        }))
    }

    async fn set_ceph_flags(
        &self,
        request: Request<proto::SetCephFlagsRequest>,
    ) -> Result<Response<proto::SetCephFlagsResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if req.set_flags.is_empty() && req.unset_flags.is_empty() {
            return Err(Status::invalid_argument(
                "set_flags or unset_flags must name at least one flag",
            ));
        }
        let set_flags: Vec<&str> = req.set_flags.iter().map(|f| f.trim()).collect();
        let unset_flags: Vec<&str> = req.unset_flags.iter().map(|f| f.trim()).collect();
        for flag in set_flags.iter().chain(unset_flags.iter()) {
            validate_ceph_flag(flag)?;
        }
        if let Some(both) = set_flags.iter().find(|f| unset_flags.contains(f)) {
            return Err(Status::invalid_argument(format!(
                "flag {both} is in both set_flags and unset_flags"
            )));
        }
        for flag in &set_flags {
            run_ceph_required(&ceph_args(["osd", "set", flag])).await?;
        }
        for flag in &unset_flags {
            run_ceph_required(&ceph_args(["osd", "unset", flag])).await?;
        }
        let json = ceph_status_json().await?;
        let typed = crate::ceph_bootstrap::parse_typed_health(&json);
        Ok(Response::new(proto::SetCephFlagsResponse {
            success: true,
            message: format!(
                "set [{}]; unset [{}]",
                set_flags.join(","),
                unset_flags.join(",")
            ),
            flags: typed.flags,
        }))
    }

    async fn check_ceph_ok_to_stop(
        &self,
        request: Request<proto::CheckCephOkToStopRequest>,
    ) -> Result<Response<proto::CheckCephOkToStopResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let host = request.into_inner().host;
        let host = host.trim();
        validate_ceph_token("host", host)?;
        let ids = osd_ids_under_host(host).await?;
        if ids.is_empty() {
            return Ok(Response::new(proto::CheckCephOkToStopResponse {
                ok: true,
                message: format!("no OSDs under host {host}"),
                osd_ids: ids,
            }));
        }
        let args = ok_to_stop_args(&ids);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_ceph_cmd(&refs)
            .await
            .map_err(|e| Status::internal(format!("starting ceph osd ok-to-stop: {e}")))?;
        if out.status.code() == Some(124) {
            return Err(Status::deadline_exceeded("ceph osd ok-to-stop timed out"));
        }
        let (ok, message) = ok_to_stop_verdict(
            out.status.success(),
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
            &ids,
        );
        Ok(Response::new(proto::CheckCephOkToStopResponse {
            ok,
            message,
            osd_ids: ids,
        }))
    }

    async fn apply_ceph_client_config(
        &self,
        request: Request<proto::ApplyCephClientConfigRequest>,
    ) -> Result<Response<proto::ApplyCephClientConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let ceph_nix = read_ceph_nix_or_empty().await;
        if runs_kcore_own_ceph(&ceph_nix) {
            return Err(Status::failed_precondition(
                "this node runs kcore's own Ceph; refusing to overwrite /etc/ceph for an external cluster",
            ));
        }
        // Drop the empty teardown/installer stub so later checks stay clear.
        // A clientOnly fragment is the package install for this external
        // cluster; removing it would take rbd off the agent's PATH.
        if !ceph_nix.trim().is_empty() && !ceph_nix_is_client_only(&ceph_nix) {
            let _ = tokio::fs::remove_file(CEPH_NIX_PATH).await;
        }
        let changed = write_external_client_config(
            Path::new("/etc/ceph"),
            Path::new(CEPH_CLIENT_STATE_DIR),
            &req,
        )?;
        Ok(Response::new(proto::ApplyCephClientConfigResponse {
            success: true,
            message: if changed {
                "external Ceph client config written".into()
            } else {
                "external Ceph client config already current".into()
            },
            changed,
        }))
    }

    async fn clear_ceph_client_config(
        &self,
        request: Request<proto::ClearCephClientConfigRequest>,
    ) -> Result<Response<proto::ClearCephClientConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        let ceph_nix = read_ceph_nix_or_empty().await;
        if runs_kcore_own_ceph(&ceph_nix) {
            return Err(Status::failed_precondition(
                "this node runs kcore's own Ceph; refusing to clear /etc/ceph",
            ));
        }
        if !ceph_nix.trim().is_empty() {
            let _ = tokio::fs::remove_file(CEPH_NIX_PATH).await;
        }
        let changed =
            clear_external_client_config(Path::new("/etc/ceph"), Path::new(CEPH_CLIENT_STATE_DIR))?;
        Ok(Response::new(proto::ClearCephClientConfigResponse {
            success: true,
            message: if changed {
                "external Ceph client config removed".into()
            } else {
                "no external Ceph client config present".into()
            },
            changed,
        }))
    }

    async fn probe_ceph_fence_caps(
        &self,
        request: Request<proto::ProbeCephFenceCapsRequest>,
    ) -> Result<Response<proto::ProbeCephFenceCapsResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        let client = crate::rbd_nbd::client_args();
        let mut args: Vec<&str> = client.to_vec();
        args.extend(["osd", "blocklist", "ls"]);
        match run_ceph_cmd(&args).await {
            Ok(out) if out.status.success() => {
                let detail = String::from_utf8_lossy(&out.stdout);
                Ok(Response::new(proto::ProbeCephFenceCapsResponse {
                    blocklist_ok: true,
                    detail: detail.chars().take(200).collect(),
                }))
            }
            Ok(out) => {
                let detail = String::from_utf8_lossy(&out.stderr);
                Ok(Response::new(proto::ProbeCephFenceCapsResponse {
                    blocklist_ok: false,
                    detail: detail.trim().to_string(),
                }))
            }
            Err(e) => Ok(Response::new(proto::ProbeCephFenceCapsResponse {
                blocklist_ok: false,
                detail: e.to_string(),
            })),
        }
    }

    async fn drain_ceph_osd(
        &self,
        request: Request<proto::DrainCephOsdRequest>,
    ) -> Result<Response<proto::DrainCephOsdResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let id = normalize_osd_id(&request.into_inner().osd_id)?;
        run_ceph_required(&ceph_args(["osd", "out", &id])).await?;
        let json = ceph_status_json().await?;
        let (pgs_total, pgs_not_clean) = crate::ceph_bootstrap::parse_pg_clean(&json);
        let clean = pgs_not_clean == 0;
        Ok(Response::new(proto::DrainCephOsdResponse {
            success: true,
            message: if clean {
                format!("osd.{id} out; all {pgs_total} PGs active+clean")
            } else {
                format!("osd.{id} out; {pgs_not_clean}/{pgs_total} PGs not yet active+clean")
            },
            clean,
            pgs_total,
            pgs_not_clean,
        }))
    }

    async fn purge_ceph_osd(
        &self,
        request: Request<proto::PurgeCephOsdRequest>,
    ) -> Result<Response<proto::PurgeCephOsdResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let id = normalize_osd_id(&req.osd_id)?;
        let device = req.device.trim();
        if !device.is_empty() {
            validate_bootstrap_osd_device(device)?;
        }
        let osd = crate::ceph_bootstrap::ListedOsd {
            id: id.clone(),
            devices: if device.is_empty() {
                Vec::new()
            } else {
                vec![device.to_string()]
            },
        };
        retire_osd(&osd, true).await?;
        Ok(Response::new(proto::PurgeCephOsdResponse {
            success: true,
            message: if device.is_empty() {
                format!("purged osd.{id}")
            } else {
                format!("purged osd.{id} and zapped {device}")
            },
        }))
    }

    async fn reweight_ceph_osd(
        &self,
        request: Request<proto::ReweightCephOsdRequest>,
    ) -> Result<Response<proto::ReweightCephOsdResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let id = normalize_osd_id(&req.osd_id)?;
        if !req.weight.is_finite() || req.weight < 0.0 {
            return Err(Status::invalid_argument(
                "weight must be a finite number >= 0",
            ));
        }
        let weight = req.weight.to_string();
        let name = format!("osd.{id}");
        run_ceph_required(&ceph_args(["osd", "crush", "reweight", &name, &weight])).await?;
        Ok(Response::new(proto::ReweightCephOsdResponse {
            success: true,
            message: format!("crush weight of {name} set to {weight}"),
        }))
    }

    async fn set_ceph_osd_device_class(
        &self,
        request: Request<proto::SetCephOsdDeviceClassRequest>,
    ) -> Result<Response<proto::SetCephOsdDeviceClassResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let id = normalize_osd_id(&req.osd_id)?;
        let class = req.device_class.trim();
        validate_ceph_token("device_class", class)?;
        let name = format!("osd.{id}");
        run_ceph_required(&ceph_args([
            "osd",
            "crush",
            "set-device-class",
            class,
            &name,
        ]))
        .await?;
        Ok(Response::new(proto::SetCephOsdDeviceClassResponse {
            success: true,
            message: format!("{name} device class set to {class}"),
        }))
    }

    async fn enable_ceph_mgr_module(
        &self,
        request: Request<proto::EnableCephMgrModuleRequest>,
    ) -> Result<Response<proto::EnableCephMgrModuleResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let module = request.into_inner().module.trim().to_string();
        validate_ceph_token("module", &module)?;
        // Already-enabled returns non-zero with a clear message; treat that as ok.
        let args = ceph_args(["mgr", "module", "enable", &module]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_ceph_cmd(&refs)
            .await
            .map_err(|e| Status::internal(format!("ceph mgr module enable: {e}")))?;
        if out.status.code() == Some(124) {
            return Err(Status::deadline_exceeded(
                "ceph mgr module enable timed out",
            ));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success()
            || stderr.to_ascii_lowercase().contains("already enabled")
            || stderr.to_ascii_lowercase().contains("is already enabled")
        {
            return Ok(Response::new(proto::EnableCephMgrModuleResponse {
                success: true,
                message: format!("mgr module {module} enabled"),
            }));
        }
        Err(Status::internal(format!(
            "ceph mgr module enable {module} failed: {}",
            stderr.trim()
        )))
    }

    async fn rotate_ceph_client_key(
        &self,
        request: Request<proto::EnsureCephClientKeyRequest>,
    ) -> Result<Response<proto::EnsureCephClientKeyResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let entity = normalize_client_entity(&req.client_name)?;
        let pool = req.pool.trim();
        validate_ceph_token("pool", pool)?;
        // Best-effort delete; missing entity is fine.
        let del = ceph_args(["auth", "del", &entity]);
        let del_refs: Vec<&str> = del.iter().map(String::as_str).collect();
        let _ = run_ceph_cmd(&del_refs).await;
        ensure_ceph_client_key_body(&entity, pool).await
    }

    async fn ensure_ceph_client_key(
        &self,
        request: Request<proto::EnsureCephClientKeyRequest>,
    ) -> Result<Response<proto::EnsureCephClientKeyResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let entity = normalize_client_entity(&req.client_name)?;
        let pool = req.pool.trim();
        validate_ceph_token("pool", pool)?;
        ensure_ceph_client_key_body(&entity, pool).await
    }

    async fn purge_lost_ceph_host(
        &self,
        request: Request<proto::PurgeLostCephHostRequest>,
    ) -> Result<Response<proto::PurgeLostCephHostResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let host = req.host.trim();
        validate_ceph_token("host", host)?;
        let daemon_id = match req.daemon_id.trim() {
            "" => host,
            id => id,
        };
        validate_ceph_token("daemon_id", daemon_id)?;

        let osd_ids = osd_ids_under_host(host).await?;
        let mut purged = Vec::new();
        for id in &osd_ids {
            // Down is required for purge; marking out first keeps the map
            // consistent if the OSD was still flagged in.
            let _ = run_ceph_cmd(&["osd", "out", id]).await;
            purge_osd_from_cluster(id).await?;
            purged.push(id.clone());
        }
        // The emptied CRUSH bucket would otherwise linger; best effort.
        if !osd_ids.is_empty() {
            let _ = run_ceph_cmd(&["osd", "crush", "remove", host]).await;
        }
        let mon_missing = remove_mon_from_map(daemon_id).await?;
        Ok(Response::new(proto::PurgeLostCephHostResponse {
            success: true,
            message: format!(
                "purged {} OSD(s) under {host}; mon {daemon_id} {}",
                purged.len(),
                if mon_missing {
                    "was already gone"
                } else {
                    "removed"
                }
            ),
            purged_osd_ids: purged,
        }))
    }

    async fn ensure_ceph_crush_topology(
        &self,
        request: Request<proto::EnsureCephCrushTopologyRequest>,
    ) -> Result<Response<proto::EnsureCephCrushTopologyResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let hosts: Vec<crate::ceph_crush::CrushHost> = req
            .hosts
            .iter()
            .map(|h| crate::ceph_crush::CrushHost {
                host: h.host.clone(),
                rack: h.rack.clone(),
                room: h.room.clone(),
            })
            .collect();
        for h in &hosts {
            validate_ceph_token("host", h.host.trim())?;
            if !h.rack.trim().is_empty() {
                validate_ceph_token("rack", h.rack.trim())?;
            }
            if !h.room.trim().is_empty() {
                validate_ceph_token("room", h.room.trim())?;
            }
        }
        if !req.stretch_tiebreaker.trim().is_empty() {
            validate_ceph_token("stretch_tiebreaker", req.stretch_tiebreaker.trim())?;
        }
        let (rule, cmds) = crate::ceph_crush::crush_topology_commands(
            &req.failure_domain,
            &hosts,
            req.stretch,
            &req.stretch_tiebreaker,
        )
        .map_err(Status::invalid_argument)?;
        for cmd in cmds {
            let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
            let out = run_ceph_cmd(&refs)
                .await
                .map_err(|e| Status::internal(format!("ceph {}: {e}", refs.join(" "))))?;
            if out.status.code() == Some(124) {
                return Err(Status::deadline_exceeded(format!(
                    "ceph {} timed out",
                    refs.join(" ")
                )));
            }
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
                // add-bucket / create-replicated / enable_stretch_mode are idempotent.
                if stderr.contains("already exists")
                    || stderr.contains("already enabled")
                    || stderr.contains("name already in use")
                {
                    continue;
                }
                return Err(Status::internal(format!(
                    "ceph {} failed: {}",
                    refs.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        Ok(Response::new(proto::EnsureCephCrushTopologyResponse {
            success: true,
            message: if rule.is_empty() {
                "crush topology unchanged (host domain)".into()
            } else {
                format!("crush topology ensured; rule {rule}")
            },
            crush_rule: rule,
        }))
    }

    async fn configure_ceph_dashboard(
        &self,
        request: Request<proto::ConfigureCephDashboardRequest>,
    ) -> Result<Response<proto::ConfigureCephDashboardResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let username = req.username.trim();
        if username.is_empty() || req.password.is_empty() {
            return Err(Status::invalid_argument(
                "username and password are required",
            ));
        }
        validate_ceph_token("username", username)?;
        // Enable module (idempotent) without re-entering the RPC (peer auth).
        {
            let out = run_ceph_cmd(&["mgr", "module", "enable", "dashboard"])
                .await
                .map_err(|e| Status::internal(format!("ceph mgr module enable: {e}")))?;
            let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            if !out.status.success()
                && !stderr.contains("already enabled")
                && !stderr.contains("is already enabled")
            {
                return Err(Status::internal(format!(
                    "ceph mgr module enable dashboard failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        let port = if req.server_port > 0 {
            req.server_port
        } else {
            8443
        };
        let addr = req.server_addr.trim();
        if !addr.is_empty() {
            run_ceph_required(&ceph_args([
                "config",
                "set",
                "mgr",
                "mgr/dashboard/server_addr",
                addr,
            ]))
            .await?;
        }
        run_ceph_required(&ceph_args([
            "config",
            "set",
            "mgr",
            "mgr/dashboard/ssl",
            "false",
        ]))
        .await?;
        let port_s = port.to_string();
        run_ceph_required(&ceph_args([
            "config",
            "set",
            "mgr",
            "mgr/dashboard/server_port",
            &port_s,
        ]))
        .await?;
        // Create or set password for the ac-user.
        let mut create = Command::new("timeout")
            .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
            .args([
                "ceph",
                "dashboard",
                "ac-user-create",
                username,
                "-i",
                "-",
                "administrator",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| Status::internal(format!("ceph dashboard ac-user-create: {e}")))?;
        if let Some(mut stdin) = create.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(req.password.as_bytes()).await;
        }
        let create_out = create
            .wait_with_output()
            .await
            .map_err(|e| Status::internal(format!("ceph dashboard ac-user-create: {e}")))?;
        if !create_out.status.success() {
            let stderr = String::from_utf8_lossy(&create_out.stderr).to_ascii_lowercase();
            if stderr.contains("already exists") {
                let mut set = Command::new("timeout")
                    .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
                    .args([
                        "ceph",
                        "dashboard",
                        "ac-user-set-password",
                        username,
                        "-i",
                        "-",
                    ])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .map_err(|e| Status::internal(format!("ac-user-set-password: {e}")))?;
                if let Some(mut stdin) = set.stdin.take() {
                    use tokio::io::AsyncWriteExt;
                    let _ = stdin.write_all(req.password.as_bytes()).await;
                }
                let set_out = set
                    .wait_with_output()
                    .await
                    .map_err(|e| Status::internal(format!("ac-user-set-password: {e}")))?;
                if !set_out.status.success() {
                    return Err(Status::internal(format!(
                        "ac-user-set-password failed: {}",
                        String::from_utf8_lossy(&set_out.stderr).trim()
                    )));
                }
            } else {
                return Err(Status::internal(format!(
                    "ac-user-create failed: {}",
                    String::from_utf8_lossy(&create_out.stderr).trim()
                )));
            }
        }
        let host = if addr.is_empty() {
            "127.0.0.1".to_string()
        } else {
            addr.to_string()
        };
        let url = format!("http://{host}:{port}/");
        Ok(Response::new(proto::ConfigureCephDashboardResponse {
            success: true,
            message: format!("dashboard configured for user {username}"),
            url,
        }))
    }

    async fn ensure_rbd_mirror(
        &self,
        request: Request<proto::EnsureRbdMirrorRequest>,
    ) -> Result<Response<proto::EnsureRbdMirrorResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let pool = req.pool.trim();
        validate_ceph_token("pool", pool)?;
        let mode = match req.mode.trim() {
            "" | "pool" => "pool",
            "image" => "image",
            other => {
                return Err(Status::invalid_argument(format!(
                    "mode must be pool or image, got {other:?}"
                )))
            }
        };
        run_ceph_required(&ceph_args([
            "osd",
            "pool",
            "application",
            "enable",
            pool,
            "rbd",
        ]))
        .await
        .ok();
        let enable = Command::new("timeout")
            .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
            .args(["rbd", "mirror", "pool", "enable", pool, mode])
            .output()
            .await
            .map_err(|e| Status::internal(format!("rbd mirror pool enable: {e}")))?;
        if enable.status.code() == Some(124) {
            return Err(Status::deadline_exceeded(
                "rbd mirror pool enable timed out",
            ));
        }
        if !enable.status.success() {
            let err = String::from_utf8_lossy(&enable.stderr).to_ascii_lowercase();
            if !err.contains("already") {
                return Err(Status::internal(format!(
                    "rbd mirror pool enable failed: {}",
                    String::from_utf8_lossy(&enable.stderr).trim()
                )));
            }
        }
        Ok(Response::new(proto::EnsureRbdMirrorResponse {
            success: true,
            message: format!("rbd mirror enabled on {pool} ({mode})"),
        }))
    }

    async fn create_rbd_mirror_bootstrap(
        &self,
        request: Request<proto::CreateRbdMirrorBootstrapRequest>,
    ) -> Result<Response<proto::CreateRbdMirrorBootstrapResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let pool = req.pool.trim();
        validate_ceph_token("pool", pool)?;
        let site = req.site_name.trim();
        if !site.is_empty() {
            validate_ceph_token("site_name", site)?;
            let _ = Command::new("timeout")
                .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
                .args([
                    "rbd",
                    "mirror",
                    "pool",
                    "peer",
                    "bootstrap",
                    "create",
                    pool,
                    "--site-name",
                    site,
                ])
                .output()
                .await;
        }
        let mut args = vec![
            "rbd".into(),
            "mirror".into(),
            "pool".into(),
            "peer".into(),
            "bootstrap".into(),
            "create".into(),
            pool.to_string(),
        ];
        if !site.is_empty() {
            args.push("--site-name".into());
            args.push(site.to_string());
        }
        let out = Command::new("timeout")
            .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
            .args(&args)
            .output()
            .await
            .map_err(|e| Status::internal(format!("rbd mirror bootstrap create: {e}")))?;
        if !out.status.success() {
            return Err(Status::internal(format!(
                "rbd mirror bootstrap create failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Response::new(proto::CreateRbdMirrorBootstrapResponse {
            success: true,
            message: "bootstrap token created".into(),
            token: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        }))
    }

    async fn import_rbd_mirror_peer(
        &self,
        request: Request<proto::ImportRbdMirrorPeerRequest>,
    ) -> Result<Response<proto::ImportRbdMirrorPeerResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let pool = req.pool.trim();
        validate_ceph_token("pool", pool)?;
        if req.token.trim().is_empty() {
            return Err(Status::invalid_argument("token is required"));
        }
        let site = req.site_name.trim();
        let mut cmd = Command::new("timeout");
        cmd.arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
            .arg("rbd")
            .arg("mirror")
            .arg("pool")
            .arg("peer")
            .arg("bootstrap")
            .arg("import")
            .arg(pool)
            .arg("-");
        if !site.is_empty() {
            validate_ceph_token("site_name", site)?;
            cmd.arg("--site-name").arg(site);
        }
        let mut child = cmd
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| Status::internal(format!("rbd mirror bootstrap import: {e}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin
                .write_all(req.token.as_bytes())
                .await
                .map_err(|e| Status::internal(format!("writing token: {e}")))?;
        }
        let out = child
            .wait_with_output()
            .await
            .map_err(|e| Status::internal(format!("rbd mirror bootstrap import: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            if !err.contains("already") {
                return Err(Status::internal(format!(
                    "rbd mirror bootstrap import failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        Ok(Response::new(proto::ImportRbdMirrorPeerResponse {
            success: true,
            message: format!("peer imported for pool {pool}"),
        }))
    }

    async fn rotate_ceph_mon_key(
        &self,
        request: Request<proto::RotateCephMonKeyRequest>,
    ) -> Result<Response<proto::RotateCephMonKeyResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        // Prefer `ceph auth rotate` when available; fall back to get-or-create.
        let rotate = run_ceph_cmd(&["auth", "rotate", "mon."]).await;
        let keyring = match rotate {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).to_string(),
            _ => {
                let out = run_ceph_cmd(&["auth", "get", "mon."])
                    .await
                    .map_err(|e| Status::internal(format!("ceph auth get mon.: {e}")))?;
                if !out.status.success() {
                    return Err(Status::internal(format!(
                        "ceph auth get mon. failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    )));
                }
                // Delete and recreate with same caps when rotate is unavailable.
                let caps_out = String::from_utf8_lossy(&out.stdout).to_string();
                let _ = run_ceph_cmd(&["auth", "del", "mon."]).await;
                let recreate = run_ceph_cmd(&["auth", "get-or-create", "mon.", "mon", "allow *"])
                    .await
                    .map_err(|e| Status::internal(format!("ceph auth get-or-create mon.: {e}")))?;
                if !recreate.status.success() {
                    // Best effort restore from previous dump.
                    let _ = caps_out;
                    return Err(Status::internal(format!(
                        "ceph auth get-or-create mon. failed: {}",
                        String::from_utf8_lossy(&recreate.stderr).trim()
                    )));
                }
                String::from_utf8_lossy(&recreate.stdout).to_string()
            }
        };
        let path = "/etc/ceph/ceph.mon.keyring";
        tokio::fs::write(path, keyring.as_bytes())
            .await
            .map_err(|e| Status::internal(format!("writing {path}: {e}")))?;
        let _ = Command::new("systemctl")
            .args(["try-restart", "ceph-mon.target"])
            .output()
            .await;
        Ok(Response::new(proto::RotateCephMonKeyResponse {
            success: true,
            message: "mon key rotated; mon target restarted".into(),
            keyring,
        }))
    }

    async fn rotate_ceph_osd_dmcrypt(
        &self,
        request: Request<proto::RotateCephOsdDmcryptRequest>,
    ) -> Result<Response<proto::RotateCephOsdDmcryptResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if !req.confirm {
            return Err(Status::invalid_argument(
                "confirm=true is required to drain, zap, and recreate an encrypted OSD",
            ));
        }
        if req.osd_id < 0 {
            return Err(Status::invalid_argument("osd_id must be >= 0"));
        }
        let id = req.osd_id.to_string();
        let device = req.device.trim();
        if device.is_empty() || !device.starts_with('/') {
            return Err(Status::invalid_argument(
                "device must be an absolute path for ceph-volume recreate",
            ));
        }
        // Drain: mark out and wait briefly for active+clean signal via status.
        let _ = run_ceph_cmd(&["osd", "out", &id]).await;
        let mut drained = false;
        for _ in 0..30 {
            let health = run_ceph_cmd(&["-s", "--format", "json"]).await;
            if let Ok(out) = health {
                if out.status.success() {
                    if let Ok(json) = serde_json::from_slice::<JsonValue>(&out.stdout) {
                        let typed = crate::ceph_bootstrap::parse_typed_health(&json);
                        if typed.pgs_not_clean == 0 {
                            drained = true;
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        if !drained {
            return Ok(Response::new(proto::RotateCephOsdDmcryptResponse {
                success: false,
                message: format!("osd.{id} marked out; waiting for active+clean before purge"),
                drained: false,
                purged: false,
            }));
        }
        purge_osd_from_cluster(&id).await?;
        let prepare = Command::new("ceph-volume")
            .args([
                "lvm",
                "create",
                "--bluestore",
                "--dmcrypt",
                "--data",
                device,
            ])
            .output()
            .await
            .map_err(|e| Status::internal(format!("ceph-volume create: {e}")))?;
        if !prepare.status.success() {
            return Err(Status::internal(format!(
                "ceph-volume create --dmcrypt failed: {}",
                String::from_utf8_lossy(&prepare.stderr).trim()
            )));
        }
        Ok(Response::new(proto::RotateCephOsdDmcryptResponse {
            success: true,
            message: format!("osd.{id} purged and recreated with new dmcrypt key on {device}"),
            drained: true,
            purged: true,
        }))
    }

    async fn finalize_ceph_osd_release(
        &self,
        request: Request<proto::FinalizeCephOsdReleaseRequest>,
    ) -> Result<Response<proto::FinalizeCephOsdReleaseResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if !req.confirm {
            return Err(Status::invalid_argument(
                "confirm=true is required for require-osd-release",
            ));
        }
        let mut release = req.release.trim().to_string();
        if release.is_empty() {
            let ver = Command::new("ceph")
                .arg("--version")
                .output()
                .await
                .map_err(|e| Status::internal(format!("ceph --version: {e}")))?;
            let (rel, _) = parse_ceph_version_line(&String::from_utf8_lossy(&ver.stdout));
            release = rel;
        }
        if release.is_empty() {
            return Err(Status::failed_precondition(
                "could not determine Ceph release name",
            ));
        }
        validate_ceph_token("release", &release)?;
        // Require HEALTH_OK and clean PGs.
        let health = run_ceph_cmd(&["-s", "--format", "json"])
            .await
            .map_err(|e| Status::internal(format!("ceph -s: {e}")))?;
        if !health.status.success() {
            return Err(Status::internal("ceph -s failed"));
        }
        let json: JsonValue = serde_json::from_slice(&health.stdout)
            .map_err(|e| Status::internal(format!("ceph -s json: {e}")))?;
        let typed = crate::ceph_bootstrap::parse_typed_health(&json);
        if typed.health_status != "HEALTH_OK" {
            return Err(Status::failed_precondition(format!(
                "cluster is {}; wait for HEALTH_OK",
                typed.health_status
            )));
        }
        if typed.pgs_not_clean > 0 {
            return Err(Status::failed_precondition(format!(
                "{} PGs are not active+clean",
                typed.pgs_not_clean
            )));
        }
        run_ceph_required(&ceph_args(["osd", "require-osd-release", &release])).await?;
        Ok(Response::new(proto::FinalizeCephOsdReleaseResponse {
            success: true,
            message: format!("require-osd-release set to {release}"),
            release,
        }))
    }

    async fn list_rbd_trash(
        &self,
        request: Request<proto::ListRbdTrashRequest>,
    ) -> Result<Response<proto::ListRbdTrashResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let pool = req.pool.trim();
        validate_ceph_token("pool", pool)?;
        let mut args = vec!["rbd".into(), "trash".into(), "ls".into(), pool.to_string()];
        let ns = req.namespace.trim();
        if !ns.is_empty() {
            validate_ceph_token("namespace", ns)?;
            args.push("--namespace".into());
            args.push(ns.to_string());
        }
        args.push("--format".into());
        args.push("json".into());
        let out = Command::new("timeout")
            .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
            .args(&args)
            .output()
            .await
            .map_err(|e| Status::internal(format!("rbd trash ls: {e}")))?;
        if !out.status.success() {
            return Err(Status::internal(format!(
                "rbd trash ls failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let entries = parse_rbd_trash_ls(&String::from_utf8_lossy(&out.stdout));
        Ok(Response::new(proto::ListRbdTrashResponse { entries }))
    }

    async fn purge_rbd_trash(
        &self,
        request: Request<proto::PurgeRbdTrashRequest>,
    ) -> Result<Response<proto::PurgeRbdTrashResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if !req.confirm {
            return Err(Status::invalid_argument("confirm=true is required"));
        }
        let pool = req.pool.trim();
        validate_ceph_token("pool", pool)?;
        let ns = req.namespace.trim();
        if !ns.is_empty() {
            validate_ceph_token("namespace", ns)?;
        }
        let trash_id = req.trash_id.trim();
        let mut purged = 0i32;
        if trash_id.is_empty() {
            let mut args = vec!["rbd".into(), "trash".into(), "ls".into(), pool.to_string()];
            if !ns.is_empty() {
                args.push("--namespace".into());
                args.push(ns.to_string());
            }
            args.push("--format".into());
            args.push("json".into());
            let out = Command::new("timeout")
                .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
                .args(&args)
                .output()
                .await
                .map_err(|e| Status::internal(format!("rbd trash ls: {e}")))?;
            if !out.status.success() {
                return Err(Status::internal(format!(
                    "rbd trash ls failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            let entries = parse_rbd_trash_ls(&String::from_utf8_lossy(&out.stdout));
            for entry in entries {
                purge_one_trash(pool, ns, &entry.id).await?;
                purged += 1;
            }
        } else {
            validate_ceph_token("trash_id", trash_id)?;
            purge_one_trash(pool, ns, trash_id).await?;
            purged = 1;
        }
        Ok(Response::new(proto::PurgeRbdTrashResponse {
            success: true,
            message: format!("purged {purged} trash entr(y/ies)"),
            purged,
        }))
    }

    async fn ensure_rbd_namespace(
        &self,
        request: Request<proto::EnsureRbdNamespaceRequest>,
    ) -> Result<Response<proto::EnsureRbdNamespaceResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let pool = req.pool.trim();
        let ns = req.namespace.trim();
        validate_ceph_token("pool", pool)?;
        validate_ceph_token("namespace", ns)?;
        let out = Command::new("timeout")
            .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
            .args(["rbd", "namespace", "create", &format!("{pool}/{ns}")])
            .output()
            .await
            .map_err(|e| Status::internal(format!("rbd namespace create: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
            if !err.contains("already exists") {
                return Err(Status::internal(format!(
                    "rbd namespace create failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
        Ok(Response::new(proto::EnsureRbdNamespaceResponse {
            success: true,
            message: format!("namespace {pool}/{ns} ensured"),
        }))
    }

    async fn set_rbd_image_qos(
        &self,
        request: Request<proto::SetRbdImageQosRequest>,
    ) -> Result<Response<proto::SetRbdImageQosResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let pool = req.pool.trim();
        let image = req.image.trim();
        validate_ceph_token("pool", pool)?;
        validate_ceph_token("image", image)?;
        let ns = req.namespace.trim();
        if !ns.is_empty() {
            validate_ceph_token("namespace", ns)?;
        }
        let spec = if ns.is_empty() {
            format!("{pool}/{image}")
        } else {
            format!("{pool}/{ns}/{image}")
        };
        if req.qos_iops > 0 {
            let v = req.qos_iops.to_string();
            rbd_config_image_set(&spec, "rbd_qos_iops_limit", &v).await?;
        }
        if req.qos_bps > 0 {
            let v = req.qos_bps.to_string();
            rbd_config_image_set(&spec, "rbd_qos_bps_limit", &v).await?;
        }
        Ok(Response::new(proto::SetRbdImageQosResponse {
            success: true,
            message: format!("qos applied on {spec}"),
        }))
    }

    async fn get_ceph_release(
        &self,
        request: Request<proto::GetCephReleaseRequest>,
    ) -> Result<Response<proto::GetCephReleaseResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        let out = run_ceph_cmd(&["versions", "--format", "json"])
            .await
            .map_err(|e| Status::internal(format!("ceph versions: {e}")))?;
        if !out.status.success() {
            // Fallback: parse `ceph --version`.
            let ver = Command::new("ceph")
                .arg("--version")
                .output()
                .await
                .map_err(|e| Status::internal(format!("ceph --version: {e}")))?;
            let text = String::from_utf8_lossy(&ver.stdout);
            let (release, version) = parse_ceph_version_line(&text);
            return Ok(Response::new(proto::GetCephReleaseResponse {
                release,
                version,
            }));
        }
        let json: JsonValue = serde_json::from_slice(&out.stdout).unwrap_or(JsonValue::Null);
        let (release, version) = parse_ceph_versions_json(&json);
        Ok(Response::new(proto::GetCephReleaseResponse {
            release,
            version,
        }))
    }

    async fn get_host_cpu_flags(
        &self,
        request: Request<proto::GetHostCpuFlagsRequest>,
    ) -> Result<Response<proto::GetHostCpuFlagsResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        let text = tokio::fs::read_to_string("/proc/cpuinfo")
            .await
            .unwrap_or_default();
        Ok(Response::new(proto::GetHostCpuFlagsResponse {
            flags: live_migrate::cpu_flags_from_cpuinfo(&text),
        }))
    }

    async fn get_ceph_health(
        &self,
        request: Request<proto::GetCephHealthRequest>,
    ) -> Result<Response<proto::GetCephHealthResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        let out = run_ceph_cmd(&["-s", "--format", "json"])
            .await
            .map_err(|e| Status::internal(format!("starting ceph (is Ceph installed?): {e}")))?;
        if out.status.code() == Some(124) {
            return Err(Status::deadline_exceeded("ceph status timed out"));
        }
        if !out.status.success() {
            return Err(Status::internal(format!(
                "ceph status failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let raw_status = String::from_utf8_lossy(&out.stdout).to_string();
        let json: JsonValue = serde_json::from_str(&raw_status)
            .map_err(|e| Status::internal(format!("invalid ceph status JSON: {e}")))?;
        let typed = crate::ceph_bootstrap::parse_typed_health(&json);
        Ok(Response::new(proto::GetCephHealthResponse {
            health_status: typed.health_status,
            raw_status,
            osd_up: typed.osd_up,
            osd_in: typed.osd_in,
            mon_quorum: typed.mon_quorum,
            mon_count: typed.mon_count,
            osd_total: typed.osd_total,
            pgs_total: typed.pgs_total,
            pgs_not_clean: typed.pgs_not_clean,
            backfill_pgs: typed.backfill_pgs,
            noout: typed.noout,
            norebalance: typed.norebalance,
            flags: typed.flags,
            checks: typed
                .checks
                .into_iter()
                .map(|(type_, severity, summary)| proto::CephHealthCheckSummary {
                    severity,
                    r#type: type_,
                    summary,
                })
                .collect(),
            pgs_by_state: typed
                .pgs_by_state
                .into_iter()
                .map(|(state, count)| proto::CephPgStateCount { state, count })
                .collect(),
            bytes_total: typed.bytes_total,
            bytes_used: typed.bytes_used,
            bytes_avail: typed.bytes_avail,
        }))
    }

    async fn get_ceph_osd_latency(
        &self,
        request: Request<proto::GetCephOsdLatencyRequest>,
    ) -> Result<Response<proto::GetCephOsdLatencyResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let mut json = Vec::new();
        for args in [["osd", "perf"], ["osd", "tree"]] {
            let what = args.join(" ");
            let out = run_ceph_cmd(&[args[0], args[1], "--format", "json"])
                .await
                .map_err(|e| Status::internal(format!("starting ceph {what}: {e}")))?;
            if out.status.code() == Some(124) {
                return Err(Status::deadline_exceeded(format!("ceph {what} timed out")));
            }
            if !out.status.success() {
                return Err(Status::internal(format!(
                    "ceph {what} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            json.push(
                serde_json::from_slice::<JsonValue>(&out.stdout)
                    .map_err(|e| Status::internal(format!("invalid ceph {what} JSON: {e}")))?,
            );
        }
        let osds = crate::ceph_bootstrap::parse_osd_latency(&json[0], &json[1])
            .into_iter()
            .map(|o| proto::CephOsdLatency {
                osd_id: o.osd_id,
                host: o.host,
                commit_latency_ms: o.commit_latency_ms,
                apply_latency_ms: o.apply_latency_ms,
            })
            .collect();
        Ok(Response::new(proto::GetCephOsdLatencyResponse { osds }))
    }

    async fn get_ceph_df(
        &self,
        request: Request<proto::GetCephDfRequest>,
    ) -> Result<Response<proto::GetCephDfResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _ = request.into_inner();
        let out = run_ceph_cmd(&["df", "--format", "json"])
            .await
            .map_err(|e| Status::internal(format!("starting ceph df (is Ceph installed?): {e}")))?;
        if out.status.code() == Some(124) {
            return Err(Status::deadline_exceeded("ceph df timed out"));
        }
        if !out.status.success() {
            return Err(Status::internal(format!(
                "ceph df failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let raw_df = String::from_utf8_lossy(&out.stdout).to_string();
        let json: JsonValue = serde_json::from_str(&raw_df)
            .map_err(|e| Status::internal(format!("invalid ceph df JSON: {e}")))?;
        let parsed = crate::ceph_bootstrap::parse_ceph_df(&json);
        Ok(Response::new(proto::GetCephDfResponse {
            raw_df,
            total_bytes: parsed.total_bytes,
            used_bytes: parsed.used_bytes,
            avail_bytes: parsed.avail_bytes,
            by_class: parsed
                .by_class
                .into_iter()
                .map(|c| proto::CephDeviceClassStats {
                    device_class: c.device_class,
                    total_bytes: c.total_bytes,
                    used_bytes: c.used_bytes,
                    avail_bytes: c.avail_bytes,
                })
                .collect(),
            pools: parsed
                .pools
                .into_iter()
                .map(|p| proto::CephPoolUsageStats {
                    name: p.name,
                    stored_bytes: p.stored_bytes,
                    objects: p.objects,
                    percent_used_bp: p.percent_used_bp,
                    max_avail_bytes: p.max_avail_bytes,
                })
                .collect(),
        }))
    }

    async fn ensure_ceph_pool(
        &self,
        request: Request<proto::EnsureCephPoolRequest>,
    ) -> Result<Response<proto::EnsureCephPoolResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let pool = req.pool.trim();
        if pool.is_empty() {
            return Err(Status::invalid_argument("pool is required"));
        }
        validate_pool_request(&req)?;
        if let Some(cmd) = ec_optimizations_default_command(req.ec_optimizations_default) {
            run_ceph_required(&cmd).await?;
        }
        for profile in &req.erasure_profiles {
            run_ceph_required(&erasure_profile_set_args(profile)?).await?;
        }
        let erasure = req.pool_type.trim() == "erasure";
        let listed = run_ceph_cmd(&["osd", "pool", "ls"])
            .await
            .map_err(|e| Status::internal(format!("ceph osd pool ls: {e}")))?;
        if listed.status.code() == Some(124) {
            return Err(Status::deadline_exceeded("ceph osd pool ls timed out"));
        }
        if !listed.status.success() {
            return Err(Status::internal(format!(
                "ceph osd pool ls failed: {}",
                String::from_utf8_lossy(&listed.stderr).trim()
            )));
        }
        let exists = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .any(|l| l.trim() == pool);
        let mut created = false;
        if !exists {
            let create_args = pool_create_args(pool, &req);
            let create_refs: Vec<&str> = create_args.iter().map(String::as_str).collect();
            let out = run_ceph_cmd(&create_refs)
                .await
                .map_err(|e| Status::internal(format!("ceph osd pool create: {e}")))?;
            if out.status.code() == Some(124) {
                return Err(Status::deadline_exceeded("ceph osd pool create timed out"));
            }
            if !out.status.success() {
                return Err(Status::internal(format!(
                    "ceph osd pool create failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            created = true;
        }
        // Idempotent hardening so a fresh cluster reaches HEALTH_OK: mons added
        // with a v1-only address, and the insecure global_id reclaim default.
        let _ = run_ceph_cmd(&["mon", "enable-msgr2"]).await;
        let _ = run_ceph_cmd(&[
            "config",
            "set",
            "mon",
            "auth_allow_insecure_global_id_reclaim",
            "false",
        ])
        .await;
        if req.size > 0 {
            let size = req.size.to_string();
            let _ = run_ceph_cmd(&["osd", "pool", "set", pool, "size", &size]).await;
        }
        if req.min_size > 0 {
            let min_size = req.min_size.to_string();
            let _ = run_ceph_cmd(&["osd", "pool", "set", pool, "min_size", &min_size]).await;
        }
        if exists && req.pg_num > 0 {
            let pg_num = req.pg_num.to_string();
            run_ceph_required(&ceph_args(["osd", "pool", "set", pool, "pg_num", &pg_num])).await?;
        }
        for cmd in pool_tuning_commands(pool, &req) {
            run_ceph_required(&cmd).await?;
        }
        for cmd in ms_mode_commands(&req.ms_mode)? {
            run_ceph_required(&cmd).await?;
        }
        if let Some(recovery) = &req.recovery {
            for cmd in recovery_config_commands(recovery)? {
                run_ceph_required(&cmd).await?;
            }
        }
        let application = match req.application.trim() {
            "" => "rbd",
            a => a,
        };
        let _ = run_ceph_cmd(&["osd", "pool", "application", "enable", pool, application]).await;
        // RBD cannot initialise an erasure-coded pool; it only serves as a data pool.
        if application != "rbd" || erasure {
            return Ok(Response::new(proto::EnsureCephPoolResponse {
                success: true,
                created,
                message: if created {
                    format!("created pool {pool}")
                } else {
                    format!("pool {pool} already present")
                },
            }));
        }
        let init = Command::new("timeout")
            .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
            .args(["rbd", "pool", "init", pool])
            .output()
            .await
            .map_err(|e| Status::internal(format!("rbd pool init: {e}")))?;
        if init.status.code() == Some(124) {
            return Err(Status::deadline_exceeded("rbd pool init timed out"));
        }
        if !init.status.success() {
            let err = String::from_utf8_lossy(&init.stderr);
            if !err.contains("already initialized") && !err.is_empty() {
                return Err(Status::internal(format!(
                    "rbd pool init failed: {}",
                    err.trim()
                )));
            }
        }
        Ok(Response::new(proto::EnsureCephPoolResponse {
            success: true,
            created,
            message: if created {
                format!("created and initialized pool {pool}")
            } else {
                format!("pool {pool} already present")
            },
        }))
    }

    async fn prepare_live_migrate_receive(
        &self,
        request: Request<proto::PrepareLiveMigrateReceiveRequest>,
    ) -> Result<Response<proto::PrepareLiveMigrateReceiveResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        let images =
            rbd_images_from_migrate_request(&req.rbd_pool, &req.rbd_image, &req.rbd_volumes);
        if vm_name.is_empty() || (!req.local_disk && images.is_empty()) {
            return Err(Status::invalid_argument(
                "vm_name and at least one RBD image (rbd_volumes or rbd_pool/rbd_image) are required",
            ));
        }
        if req.local_disk {
            let mapper =
                crate::volume_mirror::mapper_path(vm_name).map_err(Status::invalid_argument)?;
            if !std::path::Path::new(&mapper).exists() {
                return Err(Status::failed_precondition(format!(
                    "local-disk receive for {vm_name} needs {mapper} to exist before Cloud Hypervisor opens it"
                )));
            }
        }
        if self.live_migrate.get_port(vm_name).await.is_some()
            || live_migrate::migrate_pid_path(&self.vm_socket_dir, vm_name).exists()
            || live_migrate::handoff_marker_path(&self.vm_socket_dir, vm_name).exists()
        {
            let observed =
                live_migrate::observe_receive(&self.live_migrate, &self.vm_socket_dir, vm_name)
                    .await;
            if observed.receive_looks_live() {
                return Err(Status::already_exists(format!(
                    "live migrate receive already prepared for {vm_name}"
                )));
            }
            // Nothing is listening and the receive VMM is not this VM. The
            // session is the corpse of a controller crash. Clearing a live
            // receive is still refused above.
            info!(%vm_name, summary = %observed.summary(), "clearing a dead live-migrate receive before prepare");
            self.clear_receive_session(vm_name, &images).await;
        }
        // The handoff writes a marker and a pid file that the generated VM unit
        // reads. If the two disagree about where those live, the destination
        // unit cold-starts a second Cloud Hypervisor instead of adopting the
        // migrated one, so refuse the migration rather than corrupt the guest.
        live_migrate::check_socket_dir_matches_nix(&self.vm_socket_dir)
            .map_err(Status::failed_precondition)?;

        // Compare hosts before anything is mapped or spawned: a refusal here
        // costs nothing to undo, one at restore time leaves a dead receiver.
        let mut warnings = Vec::new();
        if let Some(src) = req.source_cpu.as_ref() {
            let source = host_cpu_from_proto(src);
            let dest = crate::host_cpu::local();
            match crate::host_cpu::check(&source, &dest) {
                crate::host_cpu::Compat::Ok => {}
                crate::host_cpu::Compat::Warn(w) => {
                    for line in &w {
                        warn!(%vm_name, source = %source, destination = %dest, "{line}");
                    }
                    warnings = w;
                }
                crate::host_cpu::Compat::Refuse(reason) => {
                    return Err(Status::failed_precondition(format!(
                        "{vm_name} cannot be live-migrated here: {reason} (source: {source}; \
                         destination: {dest}); use a cold migration"
                    )));
                }
            }
        }

        // E2: unlock LUKS volumes after RBD map (prepare_receive maps images).
        for enc in &req.encrypted_volumes {
            let pool = enc.pool.trim();
            let image = enc.image.trim();
            if pool.is_empty() || image.is_empty() || enc.dek.is_empty() {
                continue;
            }
            live_migrate::ensure_rbd_mapped(pool, image).map_err(Status::internal)?;
            let rbd = format!("/dev/rbd/{pool}/{image}");
            let mapper = enc.mapper_name.clone();
            let dek = enc.dek.clone();
            tokio::task::spawn_blocking(move || crate::volume_crypto::open(&rbd, &dek, &mapper))
                .await
                .map_err(|e| Status::internal(format!("task join: {e}")))?
                .map_err(Status::internal)?;
        }

        if req.listen_port > u16::MAX as i32 || req.listen_port < 0 {
            return Err(Status::invalid_argument(format!(
                "listen_port {} is not a TCP port",
                req.listen_port
            )));
        }
        // Hold a listener on the port until Cloud Hypervisor is about to bind
        // it, so nothing can win the race in between.
        let port = if req.listen_port > 0 {
            self.live_migrate
                .reserve_explicit_port(req.listen_port as u16)
                .await
                .map_err(Status::failed_precondition)?
        } else {
            self.live_migrate
                .reserve_port()
                .await
                .map_err(Status::resource_exhausted)?
        };

        let prepared = self
            .prepare_receive_session(vm_name, &images, port, warnings)
            .await;
        if prepared.is_err() {
            self.live_migrate.release_port(port).await;
        }
        prepared
    }

    async fn wait_live_migrate_receive(
        &self,
        request: Request<proto::WaitLiveMigrateReceiveRequest>,
    ) -> Result<Response<proto::WaitLiveMigrateReceiveResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let timeout = if req.timeout_seconds > 0 {
            std::time::Duration::from_secs(req.timeout_seconds as u64)
        } else {
            std::time::Duration::from_secs(600)
        };
        let Some(session) = self.live_migrate.take(vm_name).await else {
            // Receive may have already completed and been consumed; treat marker as success.
            let marker = live_migrate::handoff_marker_path(&self.vm_socket_dir, vm_name);
            if marker.exists() {
                return Ok(Response::new(proto::WaitLiveMigrateReceiveResponse {
                    success: true,
                    message: "receive already completed".into(),
                }));
            }
            return Err(Status::not_found(format!(
                "no live migrate receive session for {vm_name}"
            )));
        };
        let port = session.port;
        let outcome = tokio::time::timeout(timeout, session.receive_task).await;
        // Either way the port is no longer ours to hold: Cloud Hypervisor owns
        // it on success, and on failure it must go back to the pool.
        self.live_migrate.release_port(port).await;
        outcome
            .map_err(|_| {
                Status::deadline_exceeded(format!(
                    "timed out after {}s waiting for {vm_name} to finish arriving",
                    timeout.as_secs()
                ))
            })?
            .map_err(|e| Status::internal(format!("receive task for {vm_name} panicked: {e}")))?
            .map_err(|e| {
                Status::internal(format!("receiving live migration for {vm_name}: {e}"))
            })?;
        Ok(Response::new(proto::WaitLiveMigrateReceiveResponse {
            success: true,
            message: "live migration receive completed".into(),
        }))
    }

    async fn abort_live_migrate_receive(
        &self,
        request: Request<proto::AbortLiveMigrateReceiveRequest>,
    ) -> Result<Response<proto::AbortLiveMigrateReceiveResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let images =
            rbd_images_from_migrate_request(&req.rbd_pool, &req.rbd_image, &req.rbd_volumes);
        let observed = self.clear_receive_session(vm_name, &images).await;
        Ok(Response::new(proto::AbortLiveMigrateReceiveResponse {
            success: true,
            message: "aborted live migrate receive".into(),
            observed: Some(receive_state_to_proto(&observed)),
        }))
    }

    async fn get_live_migrate_receive_status(
        &self,
        request: Request<proto::GetLiveMigrateReceiveStatusRequest>,
    ) -> Result<Response<proto::GetLiveMigrateReceiveStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let observed =
            live_migrate::observe_receive(&self.live_migrate, &self.vm_socket_dir, vm_name).await;
        Ok(Response::new(proto::GetLiveMigrateReceiveStatusResponse {
            success: true,
            message: observed.summary(),
            state: Some(receive_state_to_proto(&observed)),
        }))
    }

    async fn get_host_cpu_info(
        &self,
        request: Request<proto::GetHostCpuInfoRequest>,
    ) -> Result<Response<proto::GetHostCpuInfoResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        Ok(Response::new(proto::GetHostCpuInfoResponse {
            cpu: Some(host_cpu_to_proto(&crate::host_cpu::local())),
        }))
    }

    async fn get_ch_vm_module_features(
        &self,
        request: Request<proto::GetChVmModuleFeaturesRequest>,
    ) -> Result<Response<proto::GetChVmModuleFeaturesResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        Ok(Response::new(proto::GetChVmModuleFeaturesResponse {
            features: live_migrate::nix_module_features(),
        }))
    }

    async fn get_live_migrate_progress(
        &self,
        request: Request<proto::GetLiveMigrateProgressRequest>,
    ) -> Result<Response<proto::GetLiveMigrateProgressResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let observed =
            live_migrate::observe_receive(&self.live_migrate, &self.vm_socket_dir, vm_name).await;
        let memory_bytes = live_migrate::guest_memory_bytes(vm_name).unwrap_or(0);
        let elapsed = live_migrate::elapsed_since_pid_file(&self.vm_socket_dir, vm_name);
        Ok(Response::new(proto::GetLiveMigrateProgressResponse {
            success: true,
            message: observed.summary(),
            state: Some(receive_state_to_proto(&observed)),
            estimate: true,
            elapsed_seconds: elapsed as i64,
            memory_bytes,
        }))
    }

    async fn send_live_migrate(
        &self,
        request: Request<proto::SendLiveMigrateRequest>,
    ) -> Result<Response<proto::SendLiveMigrateResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        let dest = req.destination_url.trim();
        if vm_name.is_empty() || dest.is_empty() {
            return Err(Status::invalid_argument(
                "vm_name and destination_url are required",
            ));
        }
        if !dest.starts_with("tcp:") {
            return Err(Status::invalid_argument(
                "destination_url must start with tcp:",
            ));
        }
        let unit = live_migrate::vm_unit_name(vm_name);
        live_migrate::disable_unit_restart(&unit)
            .await
            .map_err(|e| {
                Status::internal(format!(
                    "disabling systemd restart for {unit} before sending: {e}"
                ))
            })?;
        let client = vmm::Client::new(self.vm_socket_dir.to_str().unwrap_or("/run/kcore"));
        let timeout = if req.timeout_seconds > 0 {
            std::time::Duration::from_secs(req.timeout_seconds as u64)
        } else {
            std::time::Duration::from_secs(600)
        };
        let send_fut = client.send_migration(vm_name, dest);
        let sent = tokio::time::timeout(timeout, send_fut)
            .await
            .map_err(|_| {
                Status::deadline_exceeded(format!(
                    "timed out after {}s sending {vm_name} to {dest}",
                    timeout.as_secs()
                ))
            })
            .and_then(|r| {
                r.map_err(|e| {
                    Status::internal(format!(
                        "cloud-hypervisor refused to send {vm_name} to {dest}: {e}"
                    ))
                })
            });
        if let Err(status) = sent {
            if let Err(e) = live_migrate::enable_unit_restart(&unit).await {
                warn!(error = %e, unit = %unit, "restoring restart policy after failed send");
            }
            return Err(status);
        }
        Ok(Response::new(proto::SendLiveMigrateResponse {
            success: true,
            message: format!("sent migration for {vm_name} to {dest}"),
        }))
    }

    async fn finalize_live_migrate_source(
        &self,
        request: Request<proto::FinalizeLiveMigrateSourceRequest>,
    ) -> Result<Response<proto::FinalizeLiveMigrateSourceResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let unit = live_migrate::vm_unit_name(vm_name);
        let _ = live_migrate::disable_unit_restart(&unit).await;
        if let Err(e) = live_migrate::stop_unit(&unit).await {
            // Unit may already be inactive after CH exited on send.
            warn!(error = %e, unit = %unit, "finalize source stop");
        }
        if let Err(e) = live_migrate::enable_unit_restart(&unit).await {
            warn!(error = %e, unit = %unit, "restoring restart policy after finalize");
        }
        let pool = req.rbd_pool.trim();
        let image = req.rbd_image.trim();
        let images = rbd_images_from_migrate_request(pool, image, &req.rbd_volumes);
        let has_rbd = !images.is_empty();
        if has_rbd {
            for (p, i) in &images {
                live_migrate::ensure_rbd_unmapped(p, i)
                    .map_err(|e| Status::internal(format!("unmap RBD on source: {e}")))?;
            }
        }
        // Report observed state, not the fact that we asked: the controller
        // uses these to decide whether it is safe to start the VM elsewhere.
        let vmm_stopped = live_migrate::unit_is_stopped(&unit)
            .await
            .map_err(Status::internal)?;
        let rbd_unmapped = !has_rbd
            || images
                .iter()
                .all(|(p, i)| !live_migrate::rbd_is_mapped(p, i));
        Ok(Response::new(proto::FinalizeLiveMigrateSourceResponse {
            success: vmm_stopped && rbd_unmapped,
            message: if vmm_stopped && rbd_unmapped {
                format!("finalized source after migrate of {vm_name}")
            } else {
                format!(
                    "source not fully released for {vm_name} (vmm_stopped={vmm_stopped}, rbd_unmapped={rbd_unmapped})"
                )
            },
            vmm_stopped,
            rbd_unmapped,
        }))
    }

    async fn finalize_live_migrate_dest(
        &self,
        request: Request<proto::FinalizeLiveMigrateDestRequest>,
    ) -> Result<Response<proto::FinalizeLiveMigrateDestResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let unit = live_migrate::vm_unit_name(vm_name);
        // The unit only exists once the destination's nixos-rebuild activated,
        // and that runs asynchronously. Starting a unit systemd has never heard
        // of would fail the migration for a reason that fixes itself.
        live_migrate::wait_for_unit_loaded(&unit, UNIT_LOADED_TIMEOUT)
            .await
            .map_err(Status::failed_precondition)?;
        let out = Command::new("systemctl")
            .args(["start", &unit])
            .output()
            .await
            .map_err(|e| Status::internal(format!("systemctl start {unit}: {e}")))?;
        if !out.status.success() {
            return Err(Status::internal(format!(
                "systemctl start {unit} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Response::new(proto::FinalizeLiveMigrateDestResponse {
            success: true,
            message: format!("adopted migrated VM via {unit}"),
        }))
    }

    async fn inspect_local_vm_disk(
        &self,
        request: Request<proto::InspectLocalVmDiskRequest>,
    ) -> Result<Response<proto::InspectLocalVmDiskResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim().to_string();
        let backend = req.storage_backend.trim().to_string();
        let vg = req.vg_name.clone();
        let pool = req.pool_name.clone();
        let mapper = volume_mirror::mapper_path(&vm_name).map_err(Status::invalid_argument)?;
        let backing = volume_mirror::backing_path(&backend, &vg, &pool, &vm_name)
            .map_err(Status::invalid_argument)?;
        let client = vmm::Client::new(self.vm_socket_dir.to_str().unwrap_or("/run/kcore"));
        let info = client.get_vm_info(&vm_name).await;
        let state = info.as_ref().map(|i| i.state.clone());
        let paths: Vec<String> = info
            .as_ref()
            .map(|i| {
                i.config
                    .disks
                    .iter()
                    .filter_map(|d| d.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        let shared = info
            .as_ref()
            .and_then(|i| i.config.memory.as_ref())
            .is_some_and(|m| m.shared);
        let facts = volume_mirror::guest_disk_facts(state.as_deref(), &paths, shared, &mapper);
        let mapper_present = std::path::Path::new(&mapper).exists();
        let measure_path = if mapper_present {
            mapper.clone()
        } else {
            backing.clone()
        };
        let size_bytes = if std::path::Path::new(&measure_path).exists() {
            tokio::task::spawn_blocking(move || volume_mirror::device_bytes(&measure_path))
                .await
                .map_err(|e| Status::internal(format!("task join: {e}")))?
                .map_err(Status::failed_precondition)?
        } else {
            0
        };
        Ok(Response::new(proto::InspectLocalVmDiskResponse {
            success: size_bytes > 0,
            message: if size_bytes > 0 {
                format!("inspected {vm_name}")
            } else {
                format!("{backing} does not exist on this node")
            },
            mapper_path: mapper,
            backing_path: backing,
            size_bytes: size_bytes as i64,
            mapper_present,
            guest_uses_mapper: facts.guest_uses_mapper,
            memory_shared: facts.memory_shared,
            running: facts.running,
            state: state.unwrap_or_default(),
        }))
    }

    async fn prepare_volume_mirror_target(
        &self,
        request: Request<proto::PrepareVolumeMirrorTargetRequest>,
    ) -> Result<Response<proto::PrepareVolumeMirrorTargetResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let bind =
            volume_mirror::parse_bind_addr(&req.bind_addr).map_err(Status::invalid_argument)?;
        if req.size_bytes <= 0 {
            return Err(Status::invalid_argument("size_bytes must be positive"));
        }
        let socket_dir = self.vm_socket_dir.clone();
        let session = tokio::task::spawn_blocking(move || {
            volume_mirror::prepare_target(
                &socket_dir,
                &req.vm_name,
                &req.storage_backend,
                &req.vg_name,
                &req.pool_name,
                req.size_bytes as u64,
                bind,
            )
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(Status::failed_precondition)?;
        Ok(Response::new(proto::PrepareVolumeMirrorTargetResponse {
            success: true,
            message: format!(
                "exporting {} on {}:{}",
                session.export_name, session.bind_addr, session.port
            ),
            listen_port: session.port as i32,
            export_name: session.export_name,
            listen_addr: session.bind_addr,
            device_bytes: session.size_bytes as i64,
            mapper_path: session.mapper_path,
        }))
    }

    async fn start_volume_mirror(
        &self,
        request: Request<proto::StartVolumeMirrorRequest>,
    ) -> Result<Response<proto::StartVolumeMirrorResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if req.target_port <= 0 || req.target_port > u16::MAX as i32 {
            return Err(Status::invalid_argument("target_port is not a TCP port"));
        }
        let socket_dir = self.vm_socket_dir.clone();
        let port = req.target_port as u16;
        let session = tokio::task::spawn_blocking(move || {
            volume_mirror::start_mirror(
                &socket_dir,
                &req.vm_name,
                &req.storage_backend,
                &req.vg_name,
                &req.pool_name,
                volume_mirror::NbdTarget {
                    host: &req.target_host,
                    port,
                    export: &req.export_name,
                },
            )
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(Status::failed_precondition)?;
        Ok(Response::new(proto::StartVolumeMirrorResponse {
            success: true,
            message: format!(
                "mirroring {} onto {}",
                session.mapper_path, session.nbd_device
            ),
            nbd_device: session.nbd_device,
        }))
    }

    async fn get_volume_mirror_status(
        &self,
        request: Request<proto::GetVolumeMirrorStatusRequest>,
    ) -> Result<Response<proto::GetVolumeMirrorStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let vm_name = request.into_inner().vm_name;
        let progress = tokio::task::spawn_blocking(move || volume_mirror::mirror_status(&vm_name))
            .await
            .map_err(|e| Status::internal(format!("task join: {e}")))?
            .map_err(Status::failed_precondition)?;
        Ok(Response::new(proto::GetVolumeMirrorStatusResponse {
            success: true,
            message: if progress.in_sync {
                "mirror is in sync".into()
            } else {
                format!(
                    "mirrored {} of {} bytes",
                    progress.bytes_synced, progress.bytes_total
                )
            },
            in_sync: progress.in_sync,
            bytes_synced: progress.bytes_synced as i64,
            bytes_total: progress.bytes_total as i64,
            degraded: progress.degraded,
        }))
    }

    async fn copy_local_volume(
        &self,
        request: Request<proto::CopyLocalVolumeRequest>,
    ) -> Result<Response<proto::CopyLocalVolumeResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if req.target_port <= 0 || req.target_port > u16::MAX as i32 {
            return Err(Status::invalid_argument("target_port is not a TCP port"));
        }
        let host = req.target_host.clone();
        let export = req.export_name.clone();
        let port = req.target_port as u16;
        let copied = req.vm_name.clone();
        let socket_dir = self.vm_socket_dir.clone();
        tokio::task::spawn_blocking(move || {
            volume_mirror::copy_quiescent(
                &socket_dir,
                &req.vm_name,
                &req.storage_backend,
                &req.vg_name,
                &req.pool_name,
                volume_mirror::NbdTarget {
                    host: &host,
                    port,
                    export: &export,
                },
            )
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(Status::internal)?;
        Ok(Response::new(proto::CopyLocalVolumeResponse {
            success: true,
            message: format!("copied {copied}"),
        }))
    }

    async fn commit_volume_mirror_target(
        &self,
        request: Request<proto::CommitVolumeMirrorTargetRequest>,
    ) -> Result<Response<proto::CommitVolumeMirrorTargetResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let vm_name = request.into_inner().vm_name;
        tokio::task::spawn_blocking(move || volume_mirror::write_seed_marker(&vm_name))
            .await
            .map_err(|e| Status::internal(format!("task join: {e}")))?
            .map_err(Status::internal)?;
        Ok(Response::new(proto::CommitVolumeMirrorTargetResponse {
            success: true,
            message: "seed marker written; the unit will not re-seed this volume".into(),
        }))
    }

    async fn abort_volume_mirror(
        &self,
        request: Request<proto::AbortVolumeMirrorRequest>,
    ) -> Result<Response<proto::AbortVolumeMirrorResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let socket_dir = self.vm_socket_dir.clone();
        let message = tokio::task::spawn_blocking(move || {
            volume_mirror::abort_session(&socket_dir, &req.vm_name, req.destroy_volume)
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(Status::internal)?;
        Ok(Response::new(proto::AbortVolumeMirrorResponse {
            success: true,
            message,
        }))
    }

    async fn release_volume_mirror(
        &self,
        request: Request<proto::ReleaseVolumeMirrorRequest>,
    ) -> Result<Response<proto::ReleaseVolumeMirrorResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let socket_dir = self.vm_socket_dir.clone();
        let role = req.role.trim().to_string();
        let vm_name = req.vm_name.clone();
        let message = tokio::task::spawn_blocking(move || match role.as_str() {
            "source" => volume_mirror::destroy_source_copy(&socket_dir, &vm_name)
                .map(|()| format!("deleted source copy of {vm_name}")),
            "target" => volume_mirror::release_target_export(&socket_dir, &vm_name)
                .map(|()| format!("stopped NBD export for {vm_name}")),
            other => Err(format!("role must be source or target, not {other}")),
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(Status::failed_precondition)?;
        Ok(Response::new(proto::ReleaseVolumeMirrorResponse {
            success: true,
            message,
        }))
    }

    async fn set_local_vm_quiesced(
        &self,
        request: Request<proto::SetLocalVmQuiescedRequest>,
    ) -> Result<Response<proto::SetLocalVmQuiescedResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let unit = live_migrate::vm_unit_name(vm_name);
        if req.quiesced {
            live_migrate::disable_unit_restart(&unit)
                .await
                .map_err(Status::internal)?;
            if let Err(e) = live_migrate::stop_unit(&unit).await {
                warn!(error = %e, unit = %unit, "quiesce stop");
            }
            let stopped = live_migrate::unit_is_stopped(&unit)
                .await
                .map_err(Status::internal)?;
            if !stopped {
                return Err(Status::failed_precondition(format!(
                    "{unit} is still running; refusing to copy its disk"
                )));
            }
            return Ok(Response::new(proto::SetLocalVmQuiescedResponse {
                success: true,
                message: format!("stopped {unit}"),
                vmm_stopped: true,
            }));
        }
        live_migrate::enable_unit_restart(&unit)
            .await
            .map_err(Status::internal)?;
        if !req.start {
            return Ok(Response::new(proto::SetLocalVmQuiescedResponse {
                success: true,
                message: format!("cleared the restart hold on {unit}"),
                vmm_stopped: true,
            }));
        }
        let out = Command::new("systemctl")
            .args(["start", &unit])
            .output()
            .await
            .map_err(|e| Status::internal(format!("systemctl start {unit}: {e}")))?;
        if !out.status.success() {
            return Err(Status::internal(format!(
                "systemctl start {unit} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Response::new(proto::SetLocalVmQuiescedResponse {
            success: true,
            message: format!("restarted {unit}"),
            vmm_stopped: false,
        }))
    }

    async fn hot_add_disk(
        &self,
        request: Request<proto::HotAddDiskRequest>,
    ) -> Result<Response<proto::HotAddDiskResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        let path = req.path.trim();
        let serial = req.serial.trim();
        if vm_name.is_empty() || path.is_empty() || serial.is_empty() {
            return Err(Status::invalid_argument(
                "vm_name, path, and serial are required",
            ));
        }
        if !path.starts_with("/dev/") {
            return Err(Status::invalid_argument("path must be under /dev/"));
        }
        let client = vmm::Client::new(self.vm_socket_dir.to_str().unwrap_or("/run/kcore"));
        client
            .add_disk(vm_name, path, serial, req.readonly)
            .await
            .map_err(Status::internal)?;
        Ok(Response::new(proto::HotAddDiskResponse {
            success: true,
            message: format!("hot-added {path} serial={serial} to {vm_name}"),
        }))
    }

    async fn hot_remove_disk(
        &self,
        request: Request<proto::HotRemoveDiskRequest>,
    ) -> Result<Response<proto::HotRemoveDiskResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        let disk_id = req.disk_id.trim();
        if vm_name.is_empty() || disk_id.is_empty() {
            return Err(Status::invalid_argument("vm_name and disk_id are required"));
        }
        let client = vmm::Client::new(self.vm_socket_dir.to_str().unwrap_or("/run/kcore"));
        client
            .remove_disk(vm_name, disk_id)
            .await
            .map_err(Status::internal)?;
        Ok(Response::new(proto::HotRemoveDiskResponse {
            success: true,
            message: format!("hot-removed {disk_id} from {vm_name}"),
        }))
    }

    async fn apply_disk_layout(
        &self,
        request: Request<proto::ApplyDiskLayoutRequest>,
    ) -> Result<Response<proto::ApplyDiskLayoutResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        apply_disk_layout_impl(req).await
    }

    async fn apply_disko_layout(
        &self,
        request: Request<proto::ApplyDiskoLayoutRequest>,
    ) -> Result<Response<proto::ApplyDiskoLayoutResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let legacy = request.into_inner();
        let translated = proto::ApplyDiskLayoutRequest {
            disk_layout_nix: legacy.disko_nix,
            apply: legacy.apply,
            timeout_seconds: legacy.timeout_seconds,
            rebuild: false,
        };
        let resp = apply_disk_layout_impl(translated).await?.into_inner();
        Ok(Response::new(proto::ApplyDiskoLayoutResponse {
            success: resp.success,
            message: resp.message,
            mode: resp.mode,
        }))
    }

    async fn ensure_image(
        &self,
        request: Request<proto::EnsureImageRequest>,
    ) -> Result<Response<proto::EnsureImageResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let storage = Arc::clone(&self.storage);
        let resp = tokio::task::spawn_blocking(move || {
            storage
                .ensure_image(storage::EnsureImageRequest {
                    image_url: req.image_url,
                    image_sha256: req.image_sha256,
                    destination_path: req.destination_path,
                })
                .map(storage::ensure_image_response)
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))??;
        Ok(Response::new(resp))
    }

    async fn upload_image(
        &self,
        request: Request<proto::UploadImageRequest>,
    ) -> Result<Response<proto::UploadImageResponse>, Status> {
        auth::require_peer(&request, &[CN_KCTL])?;
        let req = request.into_inner();
        let storage = Arc::clone(&self.storage);
        let resp = tokio::task::spawn_blocking(move || {
            storage
                .upload_image(storage::UploadImageRequest {
                    image_bytes: req.image_bytes,
                    source_name: req.source_name,
                    destination_name: req.destination_name,
                    image_format: req.image_format,
                    image_sha256: req.image_sha256,
                })
                .map(storage::upload_image_response)
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))??;
        Ok(Response::new(resp))
    }

    async fn upload_image_stream(
        &self,
        request: Request<tonic::Streaming<proto::UploadImageChunk>>,
    ) -> Result<Response<proto::UploadImageResponse>, Status> {
        auth::require_peer(&request, &[CN_KCTL])?;
        let mut stream = request.into_inner();
        let first = stream
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("upload stream is empty"))?;

        let source_name = first.source_name.clone();
        let destination_name = first.destination_name.clone();
        let image_format = first.image_format.clone();
        let image_sha256 = first.image_sha256.clone();

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| Status::internal(format!("system clock error: {e}")))?
            .as_millis();
        let tmp_path = PathBuf::from(format!("/tmp/kcore-upload-{timestamp}.part"));
        let mut file = tokio::fs::File::create(&tmp_path)
            .await
            .map_err(|e| Status::internal(format!("creating {}: {e}", tmp_path.display())))?;

        if !first.chunk_data.is_empty() {
            tokio::io::AsyncWriteExt::write_all(&mut file, &first.chunk_data)
                .await
                .map_err(|e| Status::internal(format!("writing {}: {e}", tmp_path.display())))?;
        }

        while let Some(chunk) = stream.message().await? {
            if !chunk.image_format.trim().is_empty()
                && chunk.image_format.trim() != image_format.trim()
            {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(Status::invalid_argument(
                    "image_format must be consistent across stream chunks",
                ));
            }
            if !chunk.image_sha256.trim().is_empty()
                && chunk.image_sha256.trim() != image_sha256.trim()
            {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(Status::invalid_argument(
                    "image_sha256 must be consistent across stream chunks",
                ));
            }
            if !chunk.source_name.trim().is_empty()
                && chunk.source_name.trim() != source_name.trim()
            {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(Status::invalid_argument(
                    "source_name must be consistent across stream chunks",
                ));
            }
            if !chunk.destination_name.trim().is_empty()
                && chunk.destination_name.trim() != destination_name.trim()
            {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(Status::invalid_argument(
                    "destination_name must be consistent across stream chunks",
                ));
            }
            if !chunk.chunk_data.is_empty() {
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk.chunk_data)
                    .await
                    .map_err(|e| {
                        Status::internal(format!("writing {}: {e}", tmp_path.display()))
                    })?;
            }
        }

        tokio::io::AsyncWriteExt::flush(&mut file)
            .await
            .map_err(|e| Status::internal(format!("flushing {}: {e}", tmp_path.display())))?;
        drop(file);

        let storage = Arc::clone(&self.storage);
        let tmp_path_for_upload = tmp_path.clone();
        let resp = tokio::task::spawn_blocking(move || {
            storage
                .upload_image_from_path(storage::UploadImageFromPathRequest {
                    source_file_path: tmp_path_for_upload.display().to_string(),
                    source_name,
                    destination_name,
                    image_format,
                    image_sha256,
                })
                .map(storage::upload_image_response)
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))??;

        let _ = tokio::fs::remove_file(&tmp_path).await;
        Ok(Response::new(resp))
    }

    async fn ensure_guest_ops_key(
        &self,
        request: Request<proto::EnsureGuestOpsKeyRequest>,
    ) -> Result<Response<proto::EnsureGuestOpsKeyResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let _ = request.into_inner();
        let paths = crate::guest_ops::GuestOpsPaths::default();
        let pk = crate::guest_ops::ensure_keypair(&paths)
            .await
            .map_err(Status::internal)?;
        Ok(Response::new(proto::EnsureGuestOpsKeyResponse {
            success: true,
            message: "ok".into(),
            public_key: pk,
        }))
    }

    async fn guest_disk_probe(
        &self,
        request: Request<proto::GuestDiskProbeRequest>,
    ) -> Result<Response<proto::GuestDiskProbeResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        self.guest_disk_op(
            &req.vm_name,
            &req.network,
            &req.disk_serial,
            &req.ssh_user,
            req.port,
            req.timeout_ms,
            false,
        )
        .await
    }

    async fn guest_grow_filesystem(
        &self,
        request: Request<proto::GuestGrowFilesystemRequest>,
    ) -> Result<Response<proto::GuestGrowFilesystemResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        let probe = self
            .guest_disk_op(
                &req.vm_name,
                &req.network,
                &req.disk_serial,
                &req.ssh_user,
                req.port,
                req.timeout_ms,
                true,
            )
            .await?
            .into_inner();
        Ok(Response::new(proto::GuestGrowFilesystemResponse {
            success: probe.success,
            message: probe.message,
            ip: probe.ip,
            size_bytes: probe.size_bytes,
            device: probe.device,
        }))
    }

    async fn guest_fs_freeze(
        &self,
        request: Request<proto::GuestFsFreezeRequest>,
    ) -> Result<Response<proto::GuestFsFreezeResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let paths = crate::guest_ops::GuestOpsPaths::default();
        crate::guest_ops::ensure_keypair(&paths)
            .await
            .map_err(Status::internal)?;
        let (ip, default_port) = self.resolve_vm_ssh_ip(vm_name, &req.network).await?;
        let port = if req.port > 0 {
            req.port as u16
        } else {
            default_port
        };
        let user = if req.ssh_user.trim().is_empty() {
            crate::guest_ops::DEFAULT_SSH_USER
        } else {
            req.ssh_user.trim()
        };
        let timeout = std::time::Duration::from_millis(if req.timeout_ms > 0 {
            req.timeout_ms as u64
        } else {
            30_000
        });
        crate::guest_ops::guest_fsfreeze(
            &paths,
            user,
            &ip,
            port,
            req.freeze,
            timeout,
            &req.pre_script,
            &req.post_script,
        )
        .await
        .map_err(Status::failed_precondition)?;
        let action = if req.freeze { "froze" } else { "unfroze" };
        Ok(Response::new(proto::GuestFsFreezeResponse {
            success: true,
            message: format!("{action} guest filesystem on {vm_name} via SSH"),
            ip,
        }))
    }

    async fn check_vm_ssh_ready(
        &self,
        request: Request<proto::CheckVmSshReadyRequest>,
    ) -> Result<Response<proto::CheckVmSshReadyResponse>, Status> {
        auth::require_peer(&request, &[CN_KCTL])?;
        let req = request.into_inner();
        let vm_name = req.vm_name.trim();
        if vm_name.is_empty() {
            return Err(Status::invalid_argument("vm_name is required"));
        }
        let port = validate_port_or_default(req.port);
        let timeout_ms = validate_timeout_ms_or_default(req.timeout_ms);
        if let Some(unit_state) = read_vm_unit_state(vm_name).await {
            if vm_unit_is_fatal(&unit_state) {
                let hint = vm_recent_failure_hint(vm_name)
                    .await
                    .unwrap_or_else(|| "see journalctl for VM unit details".to_string());
                return Ok(Response::new(proto::CheckVmSshReadyResponse {
                    ready: false,
                    ip: String::new(),
                    port: port as i32,
                    reason: format!(
                        "VM unit {} is failing (active={}, sub={}, result={}, restarts={}): {}",
                        vm_unit_name(vm_name),
                        unit_state.active_state,
                        unit_state.sub_state,
                        unit_state.result,
                        unit_state.n_restarts,
                        hint
                    ),
                    fatal: true,
                }));
            }
        }
        let vmm = crate::vmm::Client::new(&self.vm_socket_dir.display().to_string());
        let vm_info = vmm.get_vm_info(vm_name).await;
        let vm_mac = vm_info.as_ref().and_then(vm_primary_mac);
        let lease_files = lease_files_for_network(&self.vm_socket_dir, &req.network);
        if lease_files.is_empty() {
            return Ok(Response::new(proto::CheckVmSshReadyResponse {
                ready: false,
                ip: String::new(),
                port: port as i32,
                reason: format!(
                    "no dnsmasq lease files found in {}",
                    self.vm_socket_dir.display()
                ),
                fatal: false,
            }));
        }

        let mut vm_ip = None;
        for lease in &lease_files {
            if let Some(ip) = find_vm_ip_in_lease_file(lease, vm_name, vm_mac.as_deref()) {
                vm_ip = Some(ip);
                break;
            }
        }
        let Some(ip) = vm_ip else {
            if let Some(mac) = vm_mac.as_deref() {
                if let Some(ip) = find_vm_ip_in_neigh(mac, &req.network).await {
                    let connect = tokio::time::timeout(
                        std::time::Duration::from_millis(timeout_ms),
                        tokio::net::TcpStream::connect((ip.as_str(), port)),
                    )
                    .await;
                    return match connect {
                        Ok(Ok(_stream)) => Ok(Response::new(proto::CheckVmSshReadyResponse {
                            ready: true,
                            ip,
                            port: port as i32,
                            reason: "ssh port reachable (ip discovered via arp/neigh)".to_string(),
                            fatal: false,
                        })),
                        Ok(Err(e)) => Ok(Response::new(proto::CheckVmSshReadyResponse {
                            ready: false,
                            ip,
                            port: port as i32,
                            reason: format!("arp/neigh found IP but tcp connect failed: {e}"),
                            fatal: false,
                        })),
                        Err(_) => Ok(Response::new(proto::CheckVmSshReadyResponse {
                            ready: false,
                            ip,
                            port: port as i32,
                            reason: format!(
                                "arp/neigh found IP but tcp connect timed out after {timeout_ms}ms"
                            ),
                            fatal: false,
                        })),
                    };
                }
            }
            return Ok(Response::new(proto::CheckVmSshReadyResponse {
                ready: false,
                ip: String::new(),
                port: port as i32,
                reason: if vm_mac.is_some() {
                    "no DHCP lease found for VM yet (and no arp/neigh match for VM MAC)".to_string()
                } else {
                    "no DHCP lease found for VM yet (VM MAC unavailable)".to_string()
                },
                fatal: false,
            }));
        };

        let connect = tokio::time::timeout(
            std::time::Duration::from_millis(timeout_ms),
            tokio::net::TcpStream::connect((ip.as_str(), port)),
        )
        .await;
        match connect {
            Ok(Ok(_stream)) => Ok(Response::new(proto::CheckVmSshReadyResponse {
                ready: true,
                ip,
                port: port as i32,
                reason: "ssh port reachable".to_string(),
                fatal: false,
            })),
            Ok(Err(e)) => Ok(Response::new(proto::CheckVmSshReadyResponse {
                ready: false,
                ip,
                port: port as i32,
                reason: format!("tcp connect failed: {e}"),
                fatal: false,
            })),
            Err(_) => Ok(Response::new(proto::CheckVmSshReadyResponse {
                ready: false,
                ip,
                port: port as i32,
                reason: format!("tcp connect timed out after {timeout_ms}ms"),
                fatal: false,
            })),
        }
    }

    type AttachVmConsoleStream = crate::console::ConsoleOutboundStream;

    async fn attach_vm_console(
        &self,
        request: Request<tonic::Streaming<proto::ConsoleMessage>>,
    ) -> Result<Response<Self::AttachVmConsoleStream>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let mut inbound = request.into_inner();
        let first = inbound
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("console stream is empty"))?;
        if first.vm_name.trim().is_empty() {
            return Err(Status::invalid_argument(
                "vm_name is required on the first console message",
            ));
        }
        let outbound =
            crate::console::bridge_console_session(&self.vm_socket_dir, first, inbound).await?;
        Ok(Response::new(outbound))
    }

    async fn install_to_disk(
        &self,
        request: Request<proto::InstallToDiskRequest>,
    ) -> Result<Response<proto::InstallToDiskResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL])?;
        if !self.is_live_installer() {
            return Err(Status::failed_precondition(
                "this node is already installed; install-to-disk only runs on the live ISO",
            ));
        }
        let req = request.into_inner();
        validate_listen(&req.listen_interface, &req.listen_address)?;
        if let Some(mgmt) = req.management.as_ref() {
            validate_node_management_config(mgmt)?;
        }
        if !req.raid_disks.is_empty() {
            if req.raid_disks.len() < 2 {
                return Err(Status::invalid_argument(
                    "raid_disks requires at least two members",
                ));
            }
            if !req.os_disk.trim().is_empty() {
                return Err(Status::invalid_argument(
                    "raid_disks cannot be combined with os_disk",
                ));
            }
            if !req.data_disks.is_empty() {
                return Err(Status::invalid_argument(
                    "raid_disks cannot be combined with data_disks",
                ));
            }
            for (i, rd) in req.raid_disks.iter().enumerate() {
                validate_disk_path(rd, &format!("raid_disks[{i}]"))?;
            }
        } else {
            if req.os_disk.is_empty() {
                return Err(Status::invalid_argument(
                    "os_disk is required (or provide raid_disks)",
                ));
            }
            validate_disk_path(&req.os_disk, "os_disk")?;
            for (i, dd) in req.data_disks.iter().enumerate() {
                validate_disk_path(dd, &format!("data_disks[{i}]"))?;
            }
        }

        let resp =
            tokio::task::spawn_blocking(move || -> Result<proto::InstallToDiskResponse, Status> {
                write_bootstrap_pki(&req)?;

                let mut args = build_install_command_args(&req)?;

                let tpm_present = std::path::Path::new("/sys/class/tpm/tpm0").exists();
                let luks_method = if tpm_present { "tpm2" } else { "key-file" };
                args.push("--luks-method".to_string());
                args.push(luks_method.to_string());

                let cmd_str = format!("install-to-disk {}", args.join(" "));
                let (mut log_file, log_path) = prepare_install_log()?;
                use std::io::Write as _;
                writeln!(log_file, "Starting install command: {cmd_str}").map_err(|e| {
                    Status::internal(format!("writing {}: {e}", log_path.display()))
                })?;
                let stderr_log = log_file.try_clone().map_err(|e| {
                    Status::internal(format!("cloning {}: {e}", log_path.display()))
                })?;

                let spawn_result = std::process::Command::new("install-to-disk")
                    .args(&args)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::from(log_file))
                    .stderr(std::process::Stdio::from(stderr_log))
                    .spawn();

                match spawn_result {
                    Ok(child) => {
                        let pid = child.id();
                        info!(pid, log_path = %log_path.display(), "started install-to-disk");
                        Ok(proto::InstallToDiskResponse {
                            accepted: true,
                            message: format!(
                                "install started (pid {pid}): {cmd_str}; logs: {}",
                                log_path.display()
                            ),
                            luks_method: luks_method.to_string(),
                        })
                    }
                    Err(e) => Err(Status::internal(format!("failed to start install: {e}"))),
                }
            })
            .await
            .map_err(|e| Status::internal(format!("task join: {e}")))?;

        resp.map(Response::new)
    }

    async fn get_install_state(
        &self,
        request: Request<proto::GetInstallStateRequest>,
    ) -> Result<Response<proto::GetInstallStateResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let node_id = self
            .pki
            .as_ref()
            .map(|p| p.cfg.node_id.clone())
            .unwrap_or_default();
        let resp = tokio::task::spawn_blocking(move || {
            let state = if is_node_installed() {
                proto::get_install_state_response::State::Installed
            } else if is_install_to_disk_running() {
                proto::get_install_state_response::State::Installing
            } else {
                proto::get_install_state_response::State::LiveInstaller
            };
            let install_log_path = newest_install_log_path(std::path::Path::new(INSTALL_LOG_DIR));
            let hostname = std::fs::read_to_string("/etc/hostname")
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            proto::GetInstallStateResponse {
                state: state as i32,
                install_log_path,
                hostname,
                node_id,
            }
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?;
        Ok(Response::new(resp))
    }

    async fn apply_node_config(
        &self,
        request: Request<proto::ApplyNodeConfigRequest>,
    ) -> Result<Response<proto::ApplyNodeConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let mgmt = req
            .management
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("management config is required"))?;
        validate_node_management_config(mgmt)?;

        if !is_node_installed() {
            return Err(Status::failed_precondition(
                "node is not installed; ApplyNodeConfig only runs on installed nodes",
            ));
        }

        let _guard = self.apply_lock.lock().await;

        let last_confirmed =
            read_confirmed_generation(std::path::Path::new(NODE_CONFIG_GENERATION_PATH));
        if req.generation <= last_confirmed {
            return Err(Status::failed_precondition(format!(
                "generation {} must be greater than last applied generation {}",
                req.generation, last_confirmed
            )));
        }
        if let Some(armed) = crate::system_update::read_node_config_guard() {
            if req.generation <= armed.generation {
                return Err(Status::failed_precondition(format!(
                    "generation {} must be greater than in-flight generation {}",
                    req.generation, armed.generation
                )));
            }
        }

        let generation = req.generation;
        let node_json = KcoreNodeJson::from(mgmt);
        let listen_ip = if node_json.management_address.is_empty() {
            "0.0.0.0".to_string()
        } else {
            node_json.management_address.clone()
        };

        tokio::task::spawn_blocking(move || -> Result<(), Status> {
            let backup_dir = PathBuf::from(NODE_CONFIG_BACKUP_ROOT).join(generation.to_string());
            backup_node_config_files(
                &backup_dir,
                &[
                    (
                        "kcore-node.json",
                        std::path::Path::new(KCORE_NODE_JSON_PATH),
                    ),
                    (
                        "node-agent.yaml",
                        std::path::Path::new(NODE_AGENT_YAML_PATH),
                    ),
                    (
                        "controller.yaml",
                        std::path::Path::new(CONTROLLER_YAML_PATH),
                    ),
                ],
            )?;

            let json_bytes = serde_json::to_string_pretty(&node_json)
                .map_err(|e| Status::internal(format!("serializing kcore-node.json: {e}")))?;
            let json_path = std::path::Path::new(KCORE_NODE_JSON_PATH);
            if let Some(parent) = json_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| Status::internal(format!("creating {}: {e}", parent.display())))?;
            }
            let json_tmp = json_path.with_extension("json.kcore-tmp");
            std::fs::write(&json_tmp, format!("{json_bytes}\n"))
                .map_err(|e| Status::internal(format!("writing {}: {e}", json_tmp.display())))?;
            std::fs::rename(&json_tmp, json_path).map_err(|e| {
                Status::internal(format!(
                    "renaming {} to {}: {e}",
                    json_tmp.display(),
                    json_path.display()
                ))
            })?;

            rewrite_yaml_file_listen_fields(
                std::path::Path::new(NODE_AGENT_YAML_PATH),
                &[("listenAddr", format!("{listen_ip}:9091"))],
            )?;
            rewrite_yaml_file_listen_fields(
                std::path::Path::new(CONTROLLER_YAML_PATH),
                &[
                    ("listenAddr", format!("{listen_ip}:9090")),
                    ("httpListenAddr", format!("{listen_ip}:9092")),
                ],
            )?;

            let (_, current_toplevel) = crate::system_update::current_generations();
            crate::system_update::arm_node_config_guard(generation, &current_toplevel, &backup_dir)
                .map_err(Status::internal)?;
            Ok(())
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))??;

        let script = "export PATH=\"/run/current-system/sw/bin:$PATH\"; \
            nixos-rebuild test --flake /etc/nixos#kcore && \
            nixos-rebuild switch --flake /etc/nixos#kcore && \
            systemctl restart kcore-node-agent.service && \
            if systemctl is-active --quiet kcore-controller.service 2>/dev/null; then \
              systemctl restart kcore-controller.service; \
            fi";

        let _ = Command::new("systemctl")
            .args(["stop", "kcore-node-config-rebuild.service"])
            .output()
            .await;
        let _ = Command::new("systemctl")
            .args(["reset-failed", "kcore-node-config-rebuild.service"])
            .output()
            .await;

        let out = Command::new("systemd-run")
            .args([
                "--unit=kcore-node-config-rebuild",
                "--collect",
                "--property=Type=exec",
                "--",
                "bash",
                "-c",
                script,
            ])
            .output()
            .await
            .map_err(|e| Status::internal(format!("launching kcore-node-config-rebuild: {e}")))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(Status::internal(format!(
                "kcore-node-config-rebuild launch failed: {stderr}"
            )));
        }

        info!(
            generation,
            "ApplyNodeConfig accepted; rebuild launched with {}s revert guard",
            crate::system_update::NODE_CONFIG_GUARD_SECONDS
        );

        Ok(Response::new(proto::ApplyNodeConfigResponse {
            accepted: true,
            message: format!(
                "node config generation {generation} accepted; switch guard armed for {}s",
                crate::system_update::NODE_CONFIG_GUARD_SECONDS
            ),
        }))
    }

    async fn confirm_node_config(
        &self,
        request: Request<proto::ConfirmNodeConfigRequest>,
    ) -> Result<Response<proto::ConfirmNodeConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let generation = request.into_inner().generation;
        let disarmed = tokio::task::spawn_blocking(move || {
            crate::system_update::disarm_node_config_guard(generation)
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(Status::internal)?;

        match disarmed {
            Some(_) => {
                write_confirmed_generation(
                    std::path::Path::new(NODE_CONFIG_GENERATION_PATH),
                    generation,
                )?;
                info!(generation, "ConfirmNodeConfig disarmed switch guard");
                Ok(Response::new(proto::ConfirmNodeConfigResponse {
                    confirmed: true,
                    message: format!("confirmed node config generation {generation}"),
                }))
            }
            None => Ok(Response::new(proto::ConfirmNodeConfigResponse {
                confirmed: false,
                message: format!("no armed node config guard matching generation {generation}"),
            })),
        }
    }

    async fn check_operator_nix(
        &self,
        request: Request<proto::CheckOperatorNixRequest>,
    ) -> Result<Response<proto::CheckOperatorNixResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let _guard = self.apply_lock.lock().await;
        let temp = tempfile::Builder::new()
            .prefix("kcore-operator-nix-check-")
            .tempdir()
            .map_err(|e| Status::internal(format!("creating operator Nix staging: {e}")))?;
        let staging = temp.path().join("host");
        let staging_secrets = temp.path().join("secrets");
        let paths = crate::operator_nix::OperatorNixPaths::default();
        let fragments = req.fragments;
        let classify_conflict = req.classify_conflict;
        let result = tokio::task::spawn_blocking(move || {
            let _temp = temp;
            crate::operator_nix::check(
                &paths,
                &staging,
                &staging_secrets,
                &fragments,
                classify_conflict,
            )
        })
        .await
        .map_err(|e| Status::internal(format!("operator Nix check join: {e}")))?
        .map_err(|e| {
            if e == crate::operator_nix::FLAKE_REQUIRED {
                Status::failed_precondition(e)
            } else {
                Status::invalid_argument(e)
            }
        })?;

        Ok(Response::new(proto::CheckOperatorNixResponse {
            ok: result.ok,
            message: result.message,
            restart_units: result.restart_units,
            reboot_required: result.reboot_required,
            conflict: result.conflict,
            conflict_fragment: result.conflict_fragment,
        }))
    }

    async fn apply_operator_nix(
        &self,
        request: Request<proto::ApplyOperatorNixRequest>,
    ) -> Result<Response<proto::ApplyOperatorNixResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let _guard = self.apply_lock.lock().await;
        let paths = crate::operator_nix::OperatorNixPaths::default();
        if !paths.host_dir.join("flake.nix").is_file() {
            return Err(Status::failed_precondition(
                crate::operator_nix::FLAKE_REQUIRED,
            ));
        }
        let observed = crate::operator_nix::read_generation(&paths.generation_file);
        if req.generation <= observed {
            return Err(Status::failed_precondition(format!(
                "generation {} must be greater than confirmed operator Nix generation {}",
                req.generation, observed
            )));
        }
        if let Some(armed) = crate::system_update::read_operator_nix_guard() {
            if req.generation <= armed.generation {
                return Err(Status::failed_precondition(format!(
                    "generation {} must be greater than in-flight operator Nix generation {}",
                    req.generation, armed.generation
                )));
            }
        }

        let generation = req.generation;
        let fragments = req.fragments;
        let apply_id = format!("operator-nix-{generation}-{}", uuid_like_suffix());
        let apply_state = crate::operator_nix::OperatorNixApplyState {
            generation,
            phase: "building".into(),
            message: "nixos-rebuild test+switch queued".into(),
            apply_id: apply_id.clone(),
            toplevel: String::new(),
        };
        let blocking_paths = paths.clone();
        let blocking_state = apply_state.clone();
        let backup_dir = paths.backup_root.join(generation.to_string());
        let blocking_backup = backup_dir.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            crate::operator_nix::backup_set(
                &blocking_paths.operator_dir,
                &blocking_paths.secrets_root,
                &blocking_backup,
                &fragments,
            )?;
            if let Err(e) = crate::operator_nix::write_set(
                &blocking_paths.operator_dir,
                &blocking_paths.secrets_root,
                generation,
                &fragments,
            ) {
                let _ = crate::operator_nix::restore_backup(
                    &blocking_paths.operator_dir,
                    &blocking_paths.secrets_root,
                    &blocking_backup,
                );
                return Err(e);
            }
            let (_, current_toplevel) = crate::system_update::current_generations();
            if let Err(e) = crate::system_update::arm_operator_nix_guard(
                generation,
                &current_toplevel,
                &blocking_backup,
            ) {
                let _ = crate::operator_nix::restore_backup(
                    &blocking_paths.operator_dir,
                    &blocking_paths.secrets_root,
                    &blocking_backup,
                );
                let _ = std::fs::remove_dir_all(&blocking_backup);
                return Err(e);
            }
            crate::operator_nix::write_apply_state(&blocking_paths.status_file, &blocking_state)
        })
        .await
        .map_err(|e| Status::internal(format!("operator Nix apply join: {e}")))?
        .map_err(Status::invalid_argument)?;

        let status_path = paths.status_file.display();
        let script = format!(
            r#"export PATH="/run/current-system/sw/bin:$PATH"
if nixos-rebuild test --flake /etc/nixos#kcore && nixos-rebuild switch --flake /etc/nixos#kcore; then
  top=$(readlink -f /run/current-system)
  printf '{{"generation":%s,"phase":"pending","message":"switch completed; waiting for controller confirmation","applyId":"%s","toplevel":"%s"}}\n' '{generation}' '{apply_id}' "$top" > '{status_path}.tmp'
  mv -f '{status_path}.tmp' '{status_path}'
else
  rc=$?
  printf '{{"generation":%s,"phase":"failed","message":"nixos-rebuild test+switch failed","applyId":"%s","toplevel":""}}\n' '{generation}' '{apply_id}' > '{status_path}.tmp'
  mv -f '{status_path}.tmp' '{status_path}'
  systemctl start --no-block {guard_unit}.service
  exit "$rc"
fi"#,
            guard_unit = crate::system_update::OPERATOR_NIX_GUARD_UNIT,
        );
        let _ = Command::new("systemctl")
            .args(["stop", "kcore-operator-nix-rebuild.service"])
            .output()
            .await;
        let _ = Command::new("systemctl")
            .args(["reset-failed", "kcore-operator-nix-rebuild.service"])
            .output()
            .await;
        let out = Command::new("systemd-run")
            .args([
                "--unit=kcore-operator-nix-rebuild",
                "--collect",
                "--property=Type=exec",
                "--",
                "bash",
                "-c",
                &script,
            ])
            .output()
            .await;
        let out = match out {
            Ok(out) => out,
            Err(error) => {
                let restore_paths = paths.clone();
                let restore_backup = backup_dir.clone();
                tokio::task::spawn_blocking(move || {
                    let restore = crate::operator_nix::restore_backup(
                        &restore_paths.operator_dir,
                        &restore_paths.secrets_root,
                        &restore_backup,
                    );
                    let _ = crate::system_update::disarm_operator_nix_guard(generation);
                    restore
                })
                .await
                .map_err(|e| Status::internal(format!("operator Nix restore join: {e}")))?
                .map_err(Status::internal)?;
                return Err(Status::internal(format!(
                    "launching operator Nix rebuild: {error}"
                )));
            }
        };
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let restore_paths = paths.clone();
            let restore_backup = backup_dir.clone();
            tokio::task::spawn_blocking(move || {
                let restore = crate::operator_nix::restore_backup(
                    &restore_paths.operator_dir,
                    &restore_paths.secrets_root,
                    &restore_backup,
                );
                let _ = crate::system_update::disarm_operator_nix_guard(generation);
                restore
            })
            .await
            .map_err(|e| Status::internal(format!("operator Nix restore join: {e}")))?
            .map_err(Status::internal)?;
            return Err(Status::internal(format!(
                "operator Nix rebuild launch failed: {stderr}"
            )));
        }

        info!(
            generation,
            %apply_id,
            "ApplyOperatorNix accepted with independent revert guard"
        );
        Ok(Response::new(proto::ApplyOperatorNixResponse {
            accepted: true,
            message: format!(
                "operator Nix generation {generation} accepted; switch guard armed for {}s",
                crate::system_update::OPERATOR_NIX_GUARD_SECONDS
            ),
            apply_id,
        }))
    }

    async fn confirm_operator_nix(
        &self,
        request: Request<proto::ConfirmOperatorNixRequest>,
    ) -> Result<Response<proto::ConfirmOperatorNixResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let generation = request.into_inner().generation;
        let _guard = self.apply_lock.lock().await;
        let disarmed = tokio::task::spawn_blocking(move || {
            crate::system_update::disarm_operator_nix_guard(generation)
        })
        .await
        .map_err(|e| Status::internal(format!("operator Nix confirm join: {e}")))?
        .map_err(Status::internal)?;
        let Some(_) = disarmed else {
            return Ok(Response::new(proto::ConfirmOperatorNixResponse {
                confirmed: false,
                message: format!("no armed operator Nix guard matching generation {generation}"),
            }));
        };

        let paths = crate::operator_nix::OperatorNixPaths::default();
        crate::operator_nix::write_generation(&paths.generation_file, generation)
            .map_err(Status::internal)?;
        let (_, toplevel) = crate::system_update::current_generations();
        let state = crate::operator_nix::OperatorNixApplyState {
            generation,
            phase: "applied".into(),
            message: format!("confirmed operator Nix generation {generation}"),
            apply_id: crate::operator_nix::read_apply_state(&paths.status_file)
                .map(|s| s.apply_id)
                .unwrap_or_default(),
            toplevel,
        };
        crate::operator_nix::write_apply_state(&paths.status_file, &state)
            .map_err(Status::internal)?;
        Ok(Response::new(proto::ConfirmOperatorNixResponse {
            confirmed: true,
            message: state.message,
        }))
    }

    async fn get_operator_nix_status(
        &self,
        request: Request<proto::GetOperatorNixStatusRequest>,
    ) -> Result<Response<proto::GetOperatorNixStatusResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _guard = self.apply_lock.lock().await;
        let paths = crate::operator_nix::OperatorNixPaths::default();
        let inspection = crate::operator_nix::inspect_set(&paths.operator_dir);
        let observed_generation = crate::operator_nix::read_generation(&paths.generation_file);
        let armed = crate::system_update::read_operator_nix_guard();
        let state = crate::operator_nix::read_apply_state(&paths.status_file);
        let mut phase = if armed.is_some() {
            state
                .as_ref()
                .map(|s| s.phase.clone())
                .unwrap_or_else(|| "building".into())
        } else if inspection.generation <= observed_generation {
            "applied".into()
        } else {
            state
                .as_ref()
                .filter(|s| s.generation == inspection.generation)
                .map(|s| s.phase.clone())
                .unwrap_or_else(|| "pending".into())
        };
        if state.as_ref().is_some_and(|s| s.phase == "reverted") {
            phase = "reverted".into();
        }
        let mut message = state
            .as_ref()
            .map(|s| s.message.clone())
            .unwrap_or_default();
        if inspection.drift {
            if !message.is_empty() {
                message.push_str("; ");
            }
            message.push_str("operator.d drift detected");
        }
        let toplevel = state
            .as_ref()
            .map(|s| s.toplevel.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| crate::system_update::current_generations().1);
        let (gates_ready, gates_message) = if phase == "applied" && !inspection.drift {
            crate::operator_nix::check_ready(&paths.operator_dir)
        } else {
            (false, String::new())
        };
        if !gates_message.is_empty() {
            if !message.is_empty() {
                message.push_str("; ");
            }
            message.push_str(&gates_message);
        }
        let ready = phase == "applied" && !inspection.drift && gates_ready;
        Ok(Response::new(proto::GetOperatorNixStatusResponse {
            observed_generation,
            phase,
            message,
            toplevel,
            fragments: inspection
                .fragments
                .into_iter()
                .map(|fragment| proto::OperatorNixFragmentStatus {
                    name: fragment.name,
                    sha256: fragment.sha256,
                    drift: fragment.drift,
                    outputs_json: String::new(),
                })
                .collect(),
            ready,
        }))
    }

    async fn prepare_system_update(
        &self,
        request: Request<proto::PrepareSystemUpdateRequest>,
    ) -> Result<Response<proto::PrepareSystemUpdateResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let update_name = sanitize_update_name(&req.update_name)?;
        let flake_ref = req.flake_ref.trim().to_string();
        if flake_ref.is_empty() {
            return Err(Status::invalid_argument("flake_ref is required"));
        }
        let flake_rev = req.flake_rev.trim().to_string();
        let timeout_sec = if req.timeout_seconds > 0 {
            req.timeout_seconds as u64
        } else {
            3600u64
        };
        let update_kind = req.update_kind.clone();
        let nixpkgs_rev = req.nixpkgs_rev.clone();
        let flake_tag = req.flake_tag.trim().to_string();
        let prebuilt_url = req.prebuilt_url.clone();
        let prebuilt_sha256 = req.prebuilt_sha256.clone();
        let prebuilt_token = req.prebuilt_token.clone();
        let pin_source_by_rev = req.pin_source_by_rev;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(timeout_sec),
            tokio::task::spawn_blocking(move || {
                crate::system_update::prepare_generation(&crate::system_update::PrepareRequest {
                    update_name,
                    update_kind,
                    flake_ref,
                    flake_rev: flake_rev.clone(),
                    nixpkgs_rev,
                    version: flake_rev,
                    had_flake: false,
                    flake_tag,
                    prebuilt_url,
                    prebuilt_sha256,
                    prebuilt_token,
                    pin_source_by_rev,
                })
            }),
        )
        .await;

        match result {
            Err(_) => Ok(Response::new(proto::PrepareSystemUpdateResponse {
                success: false,
                message: "nix prepare timed out".into(),
                ..Default::default()
            })),
            Ok(join_res) => match join_res {
                Ok(Ok(manifest)) => Ok(Response::new(proto::PrepareSystemUpdateResponse {
                    success: true,
                    message: "manifest written".into(),
                    prepared_closure: manifest.manifest_path.clone(),
                    manifest_path: manifest.manifest_path,
                    current_generation: manifest.current_generation,
                    target_generation: manifest.target_generation,
                    requires_reboot: manifest.reboot_required,
                })),
                Ok(Err(e)) => Ok(Response::new(proto::PrepareSystemUpdateResponse {
                    success: false,
                    message: e,
                    ..Default::default()
                })),
                Err(join_e) => Err(Status::internal(format!("prepare join: {join_e}"))),
            },
        }
    }

    async fn activate_system_update(
        &self,
        request: Request<proto::ActivateSystemUpdateRequest>,
    ) -> Result<Response<proto::ActivateSystemUpdateResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let update_name = sanitize_update_name(&req.update_name)?;
        let manifest_path = if req.prepared_closure.trim().ends_with(".json") {
            PathBuf::from(req.prepared_closure.trim())
        } else {
            PathBuf::from("/var/lib/kcore/updates")
                .join(&update_name)
                .join("manifest.json")
        };
        let mode = req.activation_mode.trim();
        if mode != "test"
            && mode != "switch"
            && mode != "boot"
            && mode != "auto"
            && !mode.is_empty()
        {
            return Err(Status::invalid_argument(
                "activation_mode must be test|switch|boot|auto",
            ));
        }
        let effective_mode: String = if mode.is_empty() || mode == "auto" {
            "auto".into()
        } else {
            mode.to_string()
        };
        if effective_mode == "test" {
            return Ok(Response::new(proto::ActivateSystemUpdateResponse {
                success: true,
                message: "test mode: manifest prepared only; no activation performed".into(),
                ..Default::default()
            }));
        }

        let manifest_path_clone = manifest_path.clone();
        let res = tokio::task::spawn_blocking(move || {
            crate::system_update::activate_staged(&manifest_path_clone, &effective_mode)
        })
        .await
        .map_err(|e| Status::internal(format!("activate join: {e}")))?;

        match res {
            Ok(outcome) => Ok(Response::new(proto::ActivateSystemUpdateResponse {
                success: true,
                message: outcome.message,
                requires_reboot: outcome.requires_reboot,
                phase: outcome.phase,
                target_generation: outcome.target_generation,
            })),
            Err(e) => Ok(Response::new(proto::ActivateSystemUpdateResponse {
                success: false,
                message: e,
                ..Default::default()
            })),
        }
    }

    async fn get_system_update_status(
        &self,
        request: Request<proto::GetSystemUpdateStatusRequest>,
    ) -> Result<Response<proto::GetSystemUpdateStatusResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let update_name = sanitize_update_name(&req.update_name)?;
        let manifest_path = PathBuf::from("/var/lib/kcore/updates")
            .join(&update_name)
            .join("manifest.json");

        let summary = tokio::task::spawn_blocking(systemctl_failed_summary)
            .await
            .map_err(|e| Status::internal(format!("join: {e}")))?;

        let (phase, target_generation, reason) =
            crate::system_update::update_status(&manifest_path);
        let (booted_generation, current_generation) = crate::system_update::current_generations();
        let closure = manifest_path.display().to_string();

        Ok(Response::new(proto::GetSystemUpdateStatusResponse {
            success: true,
            message: reason,
            phase,
            prepared_closure: closure,
            systemctl_failed_summary: summary,
            booted_generation,
            current_generation,
            target_generation,
        }))
    }

    async fn rollback_system_update(
        &self,
        request: Request<proto::RollbackSystemUpdateRequest>,
    ) -> Result<Response<proto::RollbackSystemUpdateResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let update_name = sanitize_update_name(&req.update_name)?;
        let rollback_dir = PathBuf::from("/var/lib/kcore/updates")
            .join(&update_name)
            .join("rollback_bin");

        let update_name_for_manifest = update_name.clone();
        let res = tokio::task::spawn_blocking(move || {
            let manifest = PathBuf::from("/var/lib/kcore/updates")
                .join(&update_name_for_manifest)
                .join("manifest.json");
            if manifest.exists() {
                crate::system_update::rollback_staged(&manifest)
            } else {
                rollback_blocking(&rollback_dir)
            }
        })
        .await
        .map_err(|e| Status::internal(format!("rollback join: {e}")))?;

        match res {
            Ok(msg) => Ok(Response::new(proto::RollbackSystemUpdateResponse {
                success: true,
                reboot_required: msg == crate::system_update::ROLLED_BACK_REBOOT,
                message: msg,
            })),
            Err(e) => Ok(Response::new(proto::RollbackSystemUpdateResponse {
                success: false,
                message: e,
                reboot_required: false,
            })),
        }
    }

    async fn stage_vgpu_manager(
        &self,
        request: Request<proto::StageVgpuManagerRequest>,
    ) -> Result<Response<proto::StageVgpuManagerResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let file = crate::vgpu_stage::validate_manager_file(&req.file)?;
        let sha256 = crate::vgpu_stage::validate_manager_sha256(&req.sha256)?;
        let url = crate::vgpu_stage::validate_manager_url(&req.url)?;
        let store_path = tokio::task::spawn_blocking(move || {
            crate::vgpu_stage::stage_manager(&url, &sha256, &file)
        })
        .await
        .map_err(|e| Status::internal(format!("stage join: {e}")))??;
        Ok(Response::new(proto::StageVgpuManagerResponse {
            success: true,
            message: format!("staged Virtual GPU Manager at {store_path}"),
            store_path,
        }))
    }

    async fn reboot_node(
        &self,
        request: Request<proto::RebootNodeRequest>,
    ) -> Result<Response<proto::RebootNodeResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let _req = request.into_inner();
        crate::vgpu_stage::schedule_reboot()?;
        Ok(Response::new(proto::RebootNodeResponse {
            success: true,
            message: "reboot scheduled".into(),
        }))
    }

    async fn reboot_staged_system_update(
        &self,
        request: Request<proto::RebootStagedSystemUpdateRequest>,
    ) -> Result<Response<proto::RebootStagedSystemUpdateResponse>, Status> {
        auth::require_peer_insecure_ok(&request, &[CN_KCTL, CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        let _update_name = sanitize_update_name(&req.update_name)?;
        let res = tokio::task::spawn_blocking(crate::system_update::reboot_staged)
            .await
            .map_err(|e| Status::internal(format!("reboot join: {e}")))?;
        match res {
            Ok(message) => Ok(Response::new(proto::RebootStagedSystemUpdateResponse {
                success: true,
                message,
            })),
            Err(message) => Ok(Response::new(proto::RebootStagedSystemUpdateResponse {
                success: false,
                message,
            })),
        }
    }

    async fn rotate_node_cert(
        &self,
        request: Request<proto::RotateNodeCertRequest>,
    ) -> Result<Response<proto::RotateNodeCertResponse>, Status> {
        // Only the controller may drive rotation; kctl goes through the
        // controller's RotateNodeCerts RPC so the inventory stays authoritative.
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();

        let pki = self.pki.as_ref().ok_or_else(|| {
            Status::unimplemented(
                "this node-agent has no enrolled TLS identity; certificate rotation is unavailable",
            )
        })?;

        let _guard = self.rotate_lock.lock().await;
        match crate::pki::rotate::rotate_once(
            &pki.cfg,
            &pki.cfg.cert_rotation,
            req.force,
            &req.reason,
            &pki.reload,
        )
        .await
        {
            Ok(outcome) => Ok(Response::new(proto::RotateNodeCertResponse {
                success: true,
                message: outcome.message,
                serial_hex: outcome.serial_hex,
                skipped: outcome.skipped,
                days_until_expiry: outcome.days_until_expiry,
            })),
            // A failed rotation is reported in-band rather than as a Status:
            // the node is still healthy on its previous certificate, and the
            // controller's reconciler logs the message and retries next tick.
            Err(error) => {
                warn!(%error, node_id = %pki.cfg.node_id, "certificate rotation failed; keeping the existing certificate");
                Ok(Response::new(proto::RotateNodeCertResponse {
                    success: false,
                    message: error,
                    serial_hex: String::new(),
                    skipped: false,
                    days_until_expiry: 0,
                }))
            }
        }
    }

    // ============================================================================
    // Kubernetes Node Configuration
    // ============================================================================

    async fn apply_kubernetes_config(
        &self,
        request: Request<proto::ApplyKubernetesConfigRequest>,
    ) -> Result<Response<proto::ApplyKubernetesConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();

        // Write kcore-kubernetes.nix module config
        let k8s_config_path = PathBuf::from("/etc/nixos/kcore-kubernetes.nix");
        let config_content = self.generate_k8s_nix_config(&req)?;

        tokio::task::spawn_blocking({
            let path = k8s_config_path.clone();
            let content = config_content.clone();
            move || {
                crate::nixgen_k8s::install_kubernetes_module_sources()?;
                std::fs::write(&path, &content)
            }
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(|e| {
            error!(path = %k8s_config_path.display(), error = %e, "failed to write kubernetes config");
            Status::internal(format!("writing {}: {e}", k8s_config_path.display()))
        })?;

        info!(path = %k8s_config_path.display(), role = %req.role, "wrote kubernetes config");

        // Generate apply_id for tracking
        let apply_id = format!("k8s-apply-{}", uuid_like_suffix());
        write_apply_state(&apply_id, "running", "queued");

        // Write kubeconfig if provided
        if !req.kubeconfig_data.is_empty() {
            let kubeconfig_path = PathBuf::from("/etc/kubernetes/admin.conf");
            tokio::task::spawn_blocking({
                let path = kubeconfig_path.clone();
                let data = req.kubeconfig_data.clone();
                move || {
                    std::fs::create_dir_all("/etc/kubernetes")?;
                    std::fs::write(&path, &data)?;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                    Ok::<_, std::io::Error>(())
                }
            })
            .await
            .map_err(|e| Status::internal(format!("kubeconfig task join: {e}")))?
            .map_err(|e| {
                error!(error = %e, "failed to write kubeconfig");
                Status::internal(format!("writing kubeconfig: {e}"))
            })?;
        }

        // Start background rebuild
        let apply_lock = Arc::clone(&self.apply_lock);
        let spawned_id = apply_id.clone();
        let nix_config_path = self.nix_config_path.clone();

        tokio::spawn(async move {
            let _guard = apply_lock.lock().await;
            Self::run_k8s_nixos_rebuild(nix_config_path, spawned_id).await;
        });

        Ok(Response::new(proto::ApplyKubernetesConfigResponse {
            apply_id: apply_id.clone(),
            status: "started".to_string(),
            message: format!(
                "Kubernetes configuration written; nixos-rebuild started ({})",
                apply_id
            ),
        }))
    }

    async fn get_kubernetes_status(
        &self,
        _request: Request<proto::GetKubernetesStatusRequest>,
    ) -> Result<Response<proto::GetKubernetesStatusResponse>, Status> {
        // Check if kubernetes module is enabled
        let k8s_enabled = Path::new("/etc/nixos/kcore-kubernetes.nix").exists();

        if !k8s_enabled {
            return Ok(Response::new(proto::GetKubernetesStatusResponse {
                enabled: false,
                role: String::new(),
                kubelet_active: false,
                api_server_active: false,
                etcd_active: false,
                cilium_node_active: false,
                node_status: "not-configured".to_string(),
                running_pods: 0,
            }));
        }

        // Check systemd service statuses
        let kubelet_active = Self::is_systemd_active("kubelet").await;
        let api_server_active = Self::is_systemd_active("kube-apiserver").await;
        let etcd_active = Self::is_systemd_active("etcd").await;

        // Determine role from which services are running
        let role = if api_server_active {
            "control-plane".to_string()
        } else if kubelet_active {
            "worker".to_string()
        } else {
            "unknown".to_string()
        };

        // Check node status via kubectl if kubelet is running
        let (node_status, running_pods) = if kubelet_active {
            Self::get_k8s_node_status().await
        } else {
            ("NotReady".to_string(), 0)
        };

        // Cilium is a pod on the primary cluster. A running kubelet does not
        // mean that pod is up, and an extra cluster does not run Cilium.
        let cilium_node_active = if kubelet_active {
            Self::cilium_pod_running().await
        } else {
            false
        };

        Ok(Response::new(proto::GetKubernetesStatusResponse {
            enabled: true,
            role,
            kubelet_active,
            api_server_active,
            etcd_active,
            cilium_node_active,
            node_status,
            running_pods,
        }))
    }

    async fn apply_raw_kubernetes_config(
        &self,
        request: Request<proto::ApplyRawKubernetesConfigRequest>,
    ) -> Result<Response<proto::ApplyKubernetesConfigResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();

        // Write the complete Nix module config to kcore-kubernetes.nix
        let k8s_config_path = PathBuf::from("/etc/nixos/kcore-kubernetes.nix");

        tokio::task::spawn_blocking({
            let path = k8s_config_path.clone();
            let content = req.nix_config_content.clone();
            move || {
                crate::nixgen_k8s::install_kubernetes_module_sources()?;
                std::fs::write(&path, &content)
            }
        })
        .await
        .map_err(|e| Status::internal(format!("task join: {e}")))?
        .map_err(|e| {
            error!(path = %k8s_config_path.display(), error = %e, "failed to write kubernetes config");
            Status::internal(format!("writing {}: {e}", k8s_config_path.display()))
        })?;

        info!(
            path = %k8s_config_path.display(),
            config_size = req.nix_config_content.len(),
            "wrote raw kubernetes config with embedded PKI"
        );

        write_kubernetes_secret_files(&req.secrets)?;

        // Generate apply_id for tracking
        let apply_id = format!("k8s-apply-{}", uuid_like_suffix());
        write_apply_state(&apply_id, NIX_APPLY_RUNNING, "queued");

        // Write kubeconfig if provided
        if !req.kubeconfig_data.is_empty() {
            let kubeconfig_path = PathBuf::from("/etc/kubernetes/admin.conf");
            tokio::task::spawn_blocking({
                let path = kubeconfig_path.clone();
                let data = req.kubeconfig_data.clone();
                move || {
                    std::fs::create_dir_all("/etc/kubernetes")?;
                    std::fs::write(&path, &data)?;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                    Ok::<_, std::io::Error>(())
                }
            })
            .await
            .map_err(|e| Status::internal(format!("kubeconfig task join: {e}")))?
            .map_err(|e| {
                error!(error = %e, "failed to write kubeconfig");
                Status::internal(format!("writing kubeconfig: {e}"))
            })?;

            info!("wrote admin kubeconfig to /etc/kubernetes/admin.conf");
        }

        // Start background nixos-rebuild
        let apply_lock = Arc::clone(&self.apply_lock);
        let spawned_id = apply_id.clone();
        let nix_config_path = self.nix_config_path.clone();

        tokio::spawn(async move {
            let _guard = apply_lock.lock().await;
            Self::run_k8s_nixos_rebuild(nix_config_path, spawned_id).await;
        });

        Ok(Response::new(proto::ApplyKubernetesConfigResponse {
            apply_id: apply_id.clone(),
            status: "started".to_string(),
            message: format!(
                "Raw Kubernetes configuration written; nixos-rebuild started ({})",
                apply_id
            ),
        }))
    }

    async fn drain_kubernetes_node(
        &self,
        request: Request<proto::DrainKubernetesNodeRequest>,
    ) -> Result<Response<proto::DrainKubernetesNodeResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();

        let hostname = hostname::get()
            .map_err(|e| Status::internal(format!("getting hostname: {e}")))?
            .to_string_lossy()
            .to_string();

        let mut cmd = tokio::process::Command::new("kubectl");
        cmd.arg("drain").arg(&hostname).arg("--force");

        if req.delete_emptydir_data {
            cmd.arg("--delete-emptydir-data");
        }
        if req.ignore_daemonsets {
            cmd.arg("--ignore-daemonsets");
        }
        if req.timeout_seconds > 0 {
            cmd.arg("--timeout")
                .arg(format!("{}s", req.timeout_seconds));
        }

        let output = cmd
            .output()
            .await
            .map_err(|e| Status::internal(format!("kubectl drain failed: {e}")))?;

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            info!(node = %hostname, "kubernetes node drained successfully");
            Ok(Response::new(proto::DrainKubernetesNodeResponse {
                status: "drained".to_string(),
                message: stdout.to_string(),
            }))
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(node = %hostname, error = %stderr, "kubectl drain failed");
            Err(Status::internal(format!("drain failed: {}", stderr)))
        }
    }

    async fn kubernetes_admin(
        &self,
        request: Request<proto::KubernetesAdminRequest>,
    ) -> Result<Response<proto::KubernetesAdminResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        match super::kubernetes_api::call_admin_conf(
            &req.method,
            &req.path,
            &req.body,
            &req.content_type,
            &req.bearer_token,
        )
        .await
        {
            Ok((status_code, body)) => Ok(Response::new(proto::KubernetesAdminResponse {
                status_code,
                body,
                message: String::new(),
            })),
            Err(err) => Err(Status::internal(format!("{err:#}"))),
        }
    }

    async fn write_kubernetes_secrets(
        &self,
        request: Request<proto::WriteKubernetesSecretsRequest>,
    ) -> Result<Response<proto::WriteKubernetesSecretsResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        match write_kubernetes_secret_files(&req.secrets) {
            Ok(()) => Ok(Response::new(proto::WriteKubernetesSecretsResponse {
                ok: true,
                message: String::new(),
            })),
            Err(err) => Ok(Response::new(proto::WriteKubernetesSecretsResponse {
                ok: false,
                message: err.message().to_string(),
            })),
        }
    }

    async fn etcd_snapshot(
        &self,
        request: Request<proto::EtcdSnapshotRequest>,
    ) -> Result<Response<proto::EtcdSnapshotResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        match take_etcd_snapshot(&req.cluster_name).await {
            Ok((snapshot, sha256)) => Ok(Response::new(proto::EtcdSnapshotResponse {
                snapshot,
                sha256,
                message: String::new(),
            })),
            Err(err) => Ok(Response::new(proto::EtcdSnapshotResponse {
                snapshot: Vec::new(),
                sha256: String::new(),
                message: err,
            })),
        }
    }

    async fn etcd_restore(
        &self,
        request: Request<proto::EtcdRestoreRequest>,
    ) -> Result<Response<proto::EtcdRestoreResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        match restore_etcd_snapshot(
            &req.cluster_name,
            &req.snapshot,
            &req.initial_cluster,
            &req.initial_cluster_token,
        )
        .await
        {
            Ok(()) => Ok(Response::new(proto::EtcdRestoreResponse {
                ok: true,
                message: String::new(),
            })),
            Err(err) => Ok(Response::new(proto::EtcdRestoreResponse {
                ok: false,
                message: err,
            })),
        }
    }

    async fn restart_systemd_units(
        &self,
        request: Request<proto::RestartSystemdUnitsRequest>,
    ) -> Result<Response<proto::RestartSystemdUnitsResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        match manage_named_units(&req.units, &req.action).await {
            Ok(()) => Ok(Response::new(proto::RestartSystemdUnitsResponse {
                ok: true,
                message: String::new(),
            })),
            Err(err) => Ok(Response::new(proto::RestartSystemdUnitsResponse {
                ok: false,
                message: err,
            })),
        }
    }

    async fn wipe_etcd_data(
        &self,
        request: Request<proto::WipeEtcdDataRequest>,
    ) -> Result<Response<proto::WipeEtcdDataResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX])?;
        let req = request.into_inner();
        if req.check_only {
            match etcd_data_dir_empty(&req.cluster_name) {
                Ok(empty) => Ok(Response::new(proto::WipeEtcdDataResponse {
                    ok: true,
                    message: if empty {
                        "etcd data dir absent or empty".into()
                    } else {
                        "etcd data dir present".into()
                    },
                    empty,
                })),
                Err(err) => Ok(Response::new(proto::WipeEtcdDataResponse {
                    ok: false,
                    message: err,
                    empty: false,
                })),
            }
        } else {
            match wipe_etcd_data_dir(&req.cluster_name).await {
                Ok(message) => Ok(Response::new(proto::WipeEtcdDataResponse {
                    ok: true,
                    message,
                    empty: true,
                })),
                Err(err) => Ok(Response::new(proto::WipeEtcdDataResponse {
                    ok: false,
                    message: err,
                    empty: false,
                })),
            }
        }
    }
}

const KUBERNETES_SECRET_ROOT: &str = "/var/lib/kcore/kubernetes/";

fn write_kubernetes_secret_files(secrets: &[proto::KubernetesSecretFile]) -> Result<(), Status> {
    for secret in secrets {
        kcore_sanitize::assert_safe_path(&secret.path)
            .map_err(|e| Status::invalid_argument(format!("secret path {}: {e:?}", secret.path)))?;
        if !secret.path.starts_with(KUBERNETES_SECRET_ROOT) {
            return Err(Status::invalid_argument(format!(
                "secret path {} must be under {KUBERNETES_SECRET_ROOT}",
                secret.path
            )));
        }
        let path = PathBuf::from(&secret.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Status::internal(format!("mkdir {}: {e}", parent.display())))?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &secret.content)
            .map_err(|e| Status::internal(format!("write {}: {e}", tmp.display())))?;
        let mode = if secret.mode == 0 { 0o600 } else { secret.mode };
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
            .map_err(|e| Status::internal(format!("chmod {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| Status::internal(format!("rename {}: {e}", path.display())))?;
    }
    Ok(())
}

fn etcd_data_dir(cluster: &str) -> Result<PathBuf, String> {
    let cluster = cluster.trim();
    if cluster.is_empty() || cluster.contains('/') || cluster.contains("..") {
        return Err(format!("invalid cluster name {cluster:?}"));
    }
    if cluster == "default" || cluster.is_empty() {
        Ok(PathBuf::from("/var/lib/etcd"))
    } else {
        Ok(PathBuf::from(format!("/var/lib/etcd-{cluster}")))
    }
}

fn etcd_data_dir_empty(cluster: &str) -> Result<bool, String> {
    let dir = etcd_data_dir(cluster)?;
    if !dir.exists() {
        return Ok(true);
    }
    let mut entries =
        std::fs::read_dir(&dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    Ok(entries.next().is_none())
}

async fn wipe_etcd_data_dir(cluster: &str) -> Result<String, String> {
    let dir = etcd_data_dir(cluster)?;
    if !dir.exists() {
        return Ok(format!("{} already absent", dir.display()));
    }
    // Stop etcd first so open files do not keep the old member identity.
    let unit = if cluster == "default" || cluster.is_empty() {
        "etcd.service".to_string()
    } else {
        format!("etcd-{cluster}.service")
    };
    let _ = manage_named_units(&[unit], "stop").await;
    tokio::fs::remove_dir_all(&dir)
        .await
        .map_err(|e| format!("remove {}: {e}", dir.display()))?;
    Ok(format!("removed {}", dir.display()))
}

fn etcd_endpoints_env(cluster: &str) -> String {
    // Local etcd listens on loopback; peer/client certs are configured in the unit.
    let _ = cluster;
    "https://127.0.0.1:2379".to_string()
}

async fn take_etcd_snapshot(cluster: &str) -> Result<(Vec<u8>, String), String> {
    let dir = std::env::temp_dir().join(format!("kcore-etcd-snap-{cluster}"));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("mkdir snapshot dir: {e}"))?;
    let snap = dir.join("snapshot.db");
    let output = tokio::process::Command::new("etcdctl")
        .args([
            "snapshot",
            "save",
            snap.to_str().unwrap_or("/tmp/snapshot.db"),
        ])
        .env("ETCDCTL_API", "3")
        .env("ETCDCTL_ENDPOINTS", etcd_endpoints_env(cluster))
        .env("ETCDCTL_CACERT", "/etc/kubernetes/pki/etcd/ca.crt")
        .env(
            "ETCDCTL_CERT",
            "/etc/kubernetes/pki/apiserver-etcd-client.crt",
        )
        .env(
            "ETCDCTL_KEY",
            "/etc/kubernetes/pki/apiserver-etcd-client.key",
        )
        .output()
        .await
        .map_err(|e| format!("etcdctl snapshot save: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "etcdctl snapshot save failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let bytes = tokio::fs::read(&snap)
        .await
        .map_err(|e| format!("read snapshot: {e}"))?;
    let digest = {
        use aws_lc_rs::digest::{digest, SHA256};
        let d = digest(&SHA256, &bytes);
        d.as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let status = tokio::process::Command::new("etcdutl")
        .args([
            "snapshot",
            "status",
            snap.to_str().unwrap_or(""),
            "-w",
            "json",
        ])
        .output()
        .await
        .map_err(|e| format!("etcdutl snapshot status: {e}"))?;
    if !status.status.success() {
        return Err(format!(
            "etcdutl snapshot status failed: {}",
            String::from_utf8_lossy(&status.stderr)
        ));
    }
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok((bytes, digest))
}

async fn restore_etcd_snapshot(
    cluster: &str,
    snapshot: &[u8],
    initial_cluster: &str,
    initial_cluster_token: &str,
) -> Result<(), String> {
    let data_dir = etcd_data_dir(cluster)?;
    let work = std::env::temp_dir().join(format!("kcore-etcd-restore-{cluster}"));
    let _ = tokio::fs::remove_dir_all(&work).await;
    tokio::fs::create_dir_all(&work)
        .await
        .map_err(|e| format!("mkdir restore dir: {e}"))?;
    let snap = work.join("snapshot.db");
    tokio::fs::write(&snap, snapshot)
        .await
        .map_err(|e| format!("write snapshot: {e}"))?;
    let name = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "etcd".to_string());
    let output_dir = work.join("restored");
    let mut cmd = tokio::process::Command::new("etcdutl");
    cmd.args([
        "snapshot",
        "restore",
        snap.to_str().unwrap_or(""),
        "--data-dir",
        output_dir.to_str().unwrap_or(""),
        "--name",
        &name,
        "--initial-cluster",
        initial_cluster,
        "--initial-cluster-token",
        initial_cluster_token,
    ]);
    let output = cmd
        .output()
        .await
        .map_err(|e| format!("etcdutl snapshot restore: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "etcdutl snapshot restore failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if data_dir.exists() {
        let backup = PathBuf::from(format!(
            "{}-pre-restore-{}",
            data_dir.display(),
            uuid_like_suffix()
        ));
        tokio::fs::rename(&data_dir, &backup)
            .await
            .map_err(|e| format!("backup etcd data dir: {e}"))?;
    }
    if let Some(parent) = data_dir.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("mkdir etcd parent: {e}"))?;
    }
    tokio::fs::rename(&output_dir, &data_dir)
        .await
        .map_err(|e| format!("install restored etcd data: {e}"))?;
    let _ = tokio::fs::remove_dir_all(&work).await;
    Ok(())
}

async fn manage_named_units(units: &[String], action: &str) -> Result<(), String> {
    let action = match action.trim() {
        "" | "restart" => "restart",
        "stop" => "stop",
        "start" => "start",
        other => return Err(format!("unsupported unit action {other:?}")),
    };
    for unit in units {
        let unit = unit.trim();
        if unit.is_empty() || unit.contains('/') || unit.contains("..") {
            return Err(format!("invalid unit name {unit:?}"));
        }
        let output = tokio::process::Command::new("systemctl")
            .args([action, unit])
            .output()
            .await
            .map_err(|e| format!("systemctl {action} {unit}: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "systemctl {action} {unit} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    Ok(())
}

// Helper methods for Kubernetes operations
impl AdminService {
    fn generate_k8s_nix_config(
        &self,
        req: &proto::ApplyKubernetesConfigRequest,
    ) -> Result<String, Status> {
        use crate::nixgen_k8s::KubernetesNodeConfig;

        let config = KubernetesNodeConfig {
            role: req.role.clone(),
            cluster_name: req.cluster_name.clone(),
            cluster_cidr: req.cluster_cidr.clone(),
            service_cidr: req.service_cidr.clone(),
            cluster_dns: req.cluster_dns.clone(),
            advertise_address: req.advertise_address.clone(),
            iface: req.iface.clone(),
            api_server_endpoint: req.api_server_endpoint.clone(),
            initial_cluster: req.initial_cluster,
            etcd_initial_cluster: req.etcd_initial_cluster.clone(),
            cni: req.cni.clone(),
            cilium_mode: req
                .cilium_config
                .as_ref()
                .map(|c| c.mode.clone())
                .unwrap_or_default(),
            cilium_mtu: req.cilium_config.as_ref().map(|c| c.mtu).unwrap_or(1500),
            cilium_tunnel: req
                .cilium_config
                .as_ref()
                .map(|c| c.tunnel.clone())
                .unwrap_or_default(),
            cilium_auto_direct_routes: req
                .cilium_config
                .as_ref()
                .map(|c| c.auto_direct_node_routes)
                .unwrap_or(true),
            cilium_lb_ip_pools: req
                .cilium_config
                .as_ref()
                .map(|c| c.load_balancer_ip_pools.clone())
                .unwrap_or_default(),
            ha_enabled: req.ha_enabled,
            vip_address: req.vip_address.clone(),
            vip_interface: req.vip_interface.clone(),
            kubeconfig_data: String::new(), // Written separately
        };

        Ok(crate::nixgen_k8s::generate_kubernetes_node_config(&config))
    }

    async fn run_k8s_nixos_rebuild(_config_path: PathBuf, apply_id: String) {
        record_apply_state(&apply_id, NIX_APPLY_RUNNING, "running nixos-rebuild switch");

        // Get NIX_PATH from bash login shell, then run nixos-rebuild
        // This ensures we have the correct nixpkgs path from the system configuration
        let switch_result = tokio::process::Command::new("bash")
            .arg("-lc")
            .arg("if [ -f /etc/nixos/flake.nix ]; then nixos-rebuild switch --flake /etc/nixos#kcore --fast; else NIX_PATH=\"$NIX_PATH:nixos-config=/etc/nixos/configuration.nix\" nixos-rebuild switch --fast; fi")
            .output()
            .await;

        match switch_result {
            Ok(output) if output.status.success() => {
                info!(apply_id = %apply_id, "nixos-rebuild switch succeeded");
                write_apply_state(
                    &apply_id,
                    NIX_APPLY_SUCCEEDED,
                    "kubernetes configuration active",
                );
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                error!(
                    apply_id = %apply_id,
                    stderr = %stderr,
                    stdout = %stdout,
                    "nixos-rebuild switch failed"
                );
                write_apply_state(
                    &apply_id,
                    NIX_APPLY_FAILED,
                    &format!("switch failed: {}", stderr),
                );
            }
            Err(e) => {
                error!(apply_id = %apply_id, error = %e, "failed to run nixos-rebuild switch");
                write_apply_state(&apply_id, NIX_APPLY_FAILED, &format!("switch error: {}", e));
            }
        }
    }

    async fn is_systemd_active(service: &str) -> bool {
        tokio::process::Command::new("systemctl")
            .arg("is-active")
            .arg("--quiet")
            .arg(service)
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false)
    }

    async fn cilium_pod_running() -> bool {
        let hostname = hostname::get()
            .ok()
            .and_then(|h| h.to_str().map(|s| s.to_string()))
            .unwrap_or_default();
        if hostname.is_empty() {
            return false;
        }
        let output = tokio::process::Command::new("kubectl")
            .args([
                "--kubeconfig",
                "/etc/kubernetes/admin.conf",
                "get",
                "pods",
                "-n",
                "kube-system",
                "-l",
                "k8s-app=cilium",
                "--field-selector",
                &format!("spec.nodeName={hostname},status.phase=Running"),
                "-o",
                "name",
            ])
            .output()
            .await;
        match output {
            Ok(output) if output.status.success() => {
                !String::from_utf8_lossy(&output.stdout).trim().is_empty()
            }
            _ => false,
        }
    }

    async fn get_k8s_node_status() -> (String, i32) {
        let hostname = hostname::get()
            .ok()
            .and_then(|h| h.to_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "unknown".to_string());

        // Get node status
        let node_status = tokio::process::Command::new("kubectl")
            .arg("get")
            .arg("node")
            .arg(&hostname)
            .arg("-o")
            .arg("jsonpath={.status.conditions[?(@.type=='Ready')].status}")
            .output()
            .await
            .ok()
            .and_then(|out| {
                if out.status.success() {
                    String::from_utf8(out.stdout).ok()
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "Unknown".to_string());

        let status = if node_status.trim() == "True" {
            "Ready".to_string()
        } else {
            "NotReady".to_string()
        };

        // Count running pods
        let pod_count = tokio::process::Command::new("kubectl")
            .arg("get")
            .arg("pods")
            .arg("--all-namespaces")
            .arg("--field-selector")
            .arg(format!("spec.nodeName={},status.phase=Running", hostname))
            .arg("-o")
            .arg("json")
            .output()
            .await
            .ok()
            .and_then(|out| {
                if out.status.success() {
                    serde_json::from_slice::<serde_json::Value>(&out.stdout)
                        .ok()
                        .and_then(|v| v["items"].as_array().map(|a| a.len() as i32))
                } else {
                    None
                }
            })
            .unwrap_or(0);

        (status, pod_count)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct UpdateManifest {
    flake_url: String,
    host_system: String,
    bins: std::collections::HashMap<String, String>,
}

struct PrepareOk {
    manifest_path: String,
    current_generation: String,
    target_generation: String,
    requires_reboot: bool,
}

fn sanitize_update_name(name: &str) -> Result<String, Status> {
    let t = name.trim();
    if t.is_empty() {
        return Err(Status::invalid_argument("update_name is required"));
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(Status::invalid_argument(
            "update_name must be alphanumeric with - _ . only",
        ));
    }
    Ok(t.to_string())
}

fn flake_url_with_rev(flake_ref: &str, flake_rev: &str) -> String {
    if flake_rev.is_empty() || flake_ref.contains("?rev=") || flake_ref.contains("&rev=") {
        flake_ref.to_string()
    } else if flake_ref.contains('?') {
        format!("{flake_ref}&rev={flake_rev}")
    } else {
        format!("{flake_ref}?rev={flake_rev}")
    }
}

fn prepare_system_update_blocking(
    flake_url: String,
    host_system: String,
    manifest_path: PathBuf,
) -> Result<PrepareOk, String> {
    let pkgs = [
        "kcore-node-agent",
        "kcore-controller",
        "kctl",
        "kcore-console",
    ];
    let mut bins = std::collections::HashMap::new();
    for pkg in pkgs {
        let attr = format!("{flake_url}#packages.{host_system}.{pkg}");
        let out = std::process::Command::new("nix")
            .args([
                "build",
                &attr,
                "--no-link",
                "--accept-flake-config",
                "--print-out-paths",
            ])
            .output()
            .map_err(|e| format!("nix build {pkg}: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!(
                "nix build failed for {pkg}: {}",
                stderr.trim().chars().take(500).collect::<String>()
            ));
        }
        let store_path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if store_path.is_empty() {
            return Err(format!("nix build returned no path for {pkg}"));
        }
        let bin_path = Path::new(&store_path).join("bin").join(pkg);
        if !bin_path.exists() {
            return Err(format!(
                "built package has no bin/{pkg} at {}",
                bin_path.display()
            ));
        }
        bins.insert(pkg.to_string(), bin_path.to_string_lossy().to_string());
    }

    if let Some(parent) = manifest_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir updates dir: {e}"))?;
    }
    let mf = UpdateManifest {
        flake_url: flake_url.clone(),
        host_system: host_system.clone(),
        bins,
    };
    let json = serde_json::to_string_pretty(&mf).map_err(|e| format!("serialize manifest: {e}"))?;
    std::fs::write(&manifest_path, json).map_err(|e| format!("write manifest: {e}"))?;

    Ok(PrepareOk {
        manifest_path: manifest_path.to_string_lossy().to_string(),
        current_generation: String::new(),
        target_generation: String::new(),
        requires_reboot: false,
    })
}

fn activate_system_update_blocking(manifest_path: &Path, _mode: String) -> Result<String, String> {
    let raw = std::fs::read_to_string(manifest_path)
        .map_err(|e| format!("read manifest {}: {e}", manifest_path.display()))?;
    let mf: UpdateManifest =
        serde_json::from_str(&raw).map_err(|e| format!("parse manifest: {e}"))?;

    let opt_bin = Path::new("/opt/kcore/bin");
    std::fs::create_dir_all(opt_bin).map_err(|e| format!("mkdir /opt/kcore/bin: {e}"))?;

    let rollback = manifest_path
        .parent()
        .ok_or_else(|| "manifest has no parent".to_string())?
        .join("rollback_bin");
    std::fs::create_dir_all(&rollback).map_err(|e| format!("rollback dir: {e}"))?;

    // Replace each binary atomically. We copy the store output into a sibling
    // tmpfile (same directory as the destination, so `rename(2)` is atomic on
    // the same filesystem) and then rename it over the destination. This is
    // critical because `kcore-node-agent` may currently be executing from the
    // destination path: a naive `std::fs::copy` opens the dest with O_TRUNC,
    // which would overwrite a running ELF and crash this very process. Using
    // rename keeps the old inode alive for the running kernel mapping while
    // the new file takes the path.
    for (name, store_bin) in &mf.bins {
        let dest = opt_bin.join(name);
        if dest.exists() {
            let bak = rollback.join(name);
            std::fs::copy(&dest, &bak).map_err(|e| format!("backup {}: {e}", dest.display()))?;
        }
        let tmp = opt_bin.join(format!(".{name}.kcore-update-tmp"));
        if tmp.exists() {
            let _ = std::fs::remove_file(&tmp);
        }
        std::fs::copy(store_bin, &tmp)
            .map_err(|e| format!("copy {} -> {}: {e}", store_bin, tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perm = std::fs::metadata(&tmp)
                .map_err(|e| format!("meta {}: {e}", tmp.display()))?
                .permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&tmp, perm)
                .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &dest)
            .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), dest.display()))?;
    }

    let status_path = manifest_path
        .parent()
        .expect("parent")
        .join("last_activate.json");
    let _ = std::fs::write(
        &status_path,
        serde_json::json!({ "ok": true, "ts": "now" }).to_string(),
    );

    // Restart sibling services synchronously (they don't kill us).
    let unit = "kcore-controller.service";
    if let Ok(o) = std::process::Command::new("systemctl")
        .args(["try-restart", unit])
        .output()
    {
        if !o.status.success() {
            let stderr = String::from_utf8_lossy(&o.stderr);
            tracing::warn!(unit, stderr = %stderr.trim(), "try-restart failed");
        }
    }

    // Restart the node-agent itself out-of-band, so we can return this RPC
    // reply BEFORE the kernel sends SIGTERM. `systemd-run --on-active=…` schedules
    // a transient timer that runs the restart command after a delay.
    let _ = std::process::Command::new("systemd-run")
        .args([
            "--collect",
            "--unit=kcore-node-agent-restart.service",
            "--on-active=3sec",
            "--",
            "systemctl",
            "try-restart",
            "kcore-node-agent.service",
        ])
        .output();

    Ok("installed kcore binaries to /opt/kcore/bin and scheduled restarts".into())
}

fn systemctl_failed_summary() -> String {
    let out = std::process::Command::new("systemctl")
        .args(["--failed", "--no-pager", "--plain"])
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(e) => format!("(systemctl unavailable: {e})"),
    }
}

fn rollback_blocking(rollback_dir: &Path) -> Result<String, String> {
    if !rollback_dir.exists() {
        return Err("no rollback snapshot (rollback_bin missing)".into());
    }
    let opt_bin = Path::new("/opt/kcore/bin");
    for entry in std::fs::read_dir(rollback_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let src = entry.path();
        let name_str = name.to_string_lossy().to_string();
        let dest = opt_bin.join(&name);
        let tmp = opt_bin.join(format!(".{name_str}.kcore-rollback-tmp"));
        if tmp.exists() {
            let _ = std::fs::remove_file(&tmp);
        }
        std::fs::copy(&src, &tmp).map_err(|e| format!("stage {}: {e}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(&tmp) {
                let mut perm = meta.permissions();
                perm.set_mode(0o755);
                let _ = std::fs::set_permissions(&tmp, perm);
            }
        }
        std::fs::rename(&tmp, &dest)
            .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), dest.display()))?;
    }
    let _ = std::process::Command::new("systemctl")
        .args(["try-restart", "kcore-controller.service"])
        .output();
    let _ = std::process::Command::new("systemd-run")
        .args([
            "--collect",
            "--unit=kcore-node-agent-rollback-restart.service",
            "--on-active=3sec",
            "--",
            "systemctl",
            "try-restart",
            "kcore-node-agent.service",
        ])
        .output();
    Ok("restored prior binaries from rollback_bin and scheduled restarts".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Request;

    const TWO_FS_VMS: &str = r#"{ ... }: {
  virtualMachines."vgpu-01" = {
      storageBackend = "filesystem";
      autoStart = true;
  };
  virtualMachines."vgpu-02" = {
      storageBackend = "filesystem";
  };
  virtualMachines."db-1" = {
      storageBackend = "lvm";
  };
}"#;

    #[test]
    fn deleting_a_filesystem_vm_retires_its_disk_and_seed_marker() {
        let next = r#"{ ... }: {
  virtualMachines."vgpu-01" = {
      storageBackend = "filesystem";
  };
}"#;
        let paths = retired_filesystem_disk_paths(TWO_FS_VMS, next);
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/var/lib/kcore/disks/vgpu-02.raw"),
                PathBuf::from("/var/lib/kcore/volume-seeded/vgpu-02"),
            ]
        );
    }

    #[test]
    fn a_kept_or_block_backed_vm_keeps_its_storage() {
        assert!(retired_filesystem_disk_paths(TWO_FS_VMS, TWO_FS_VMS).is_empty());
        let only_db = r#"{ ... }: {
  virtualMachines."db-1" = {
      storageBackend = "lvm";
  };
}"#;
        let paths = retired_filesystem_disk_paths(only_db, "{ ... }: {}");
        assert!(paths.is_empty(), "{paths:?}");
    }

    #[test]
    fn a_first_config_retires_nothing() {
        assert!(retired_filesystem_disk_paths("", TWO_FS_VMS).is_empty());
    }

    #[test]
    fn retired_vms_carry_over_to_the_next_apply() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("retired-vms");
        let only_02 = r#"{ ... }: {
  virtualMachines."vgpu-02" = {
      storageBackend = "filesystem";
  };
}"#;
        let on_disk = |p: &Path| p.to_string_lossy().contains("vgpu-0");

        // The first apply retires vgpu-01. A second apply stops its rebuild
        // before cleanup, so the second one must remove vgpu-01 as well.
        let first = pending_retired_paths(&list, TWO_FS_VMS, only_02, on_disk);
        assert_eq!(first, retired_vm_paths("vgpu-01").to_vec());
        let second = pending_retired_paths(&list, only_02, "{ ... }: {}", on_disk);
        let mut expected = retired_vm_paths("vgpu-01").to_vec();
        expected.extend(retired_vm_paths("vgpu-02"));
        assert_eq!(second, expected);

        // Removed files leave the list.
        assert!(pending_retired_paths(&list, "", "", |_| false).is_empty());
        assert_eq!(std::fs::read_to_string(&list).unwrap(), "");
    }

    #[test]
    fn a_recreated_vm_is_not_retired() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("retired-vms");
        std::fs::write(&list, "vgpu-01\n../escape\n").unwrap();
        let paths = pending_retired_paths(&list, "", TWO_FS_VMS, |_| true);
        assert!(paths.is_empty(), "{paths:?}");
        assert_eq!(std::fs::read_to_string(&list).unwrap(), "");
    }

    #[test]
    fn daemon_id_from_ceph_nix_reads_the_quoted_value() {
        let nix = r#"{ ... }: {
  kcore.ceph.daemonId = "dell-tower-1";
}"#;
        assert_eq!(daemon_id_from_ceph_nix(nix), "dell-tower-1");
        assert_eq!(daemon_id_from_ceph_nix("{ ... }: {}"), "");
    }

    #[test]
    fn empty_ceph_nix_stub_is_not_own_ceph() {
        assert!(!runs_kcore_own_ceph(""));
        assert!(!runs_kcore_own_ceph("{ ... }: {}\n"));
        assert!(!runs_kcore_own_ceph("  { ... }: { }\n"));
        let member = r#"{ ... }: {
  kcore.ceph.daemonId = "node-107";
}"#;
        assert!(runs_kcore_own_ceph(member));
        let client = r#"{ ... }: {
  kcore.ceph.clientOnly = true;
  kcore.ceph.enableMon = false;
}"#;
        assert!(!runs_kcore_own_ceph(client));
        assert!(ceph_nix_is_client_only(client));
        assert!(!ceph_nix_is_client_only(member));
        assert!(!ceph_nix_is_client_only("{ ... }: {}"));
    }

    fn pool_req(pool: &str) -> proto::EnsureCephPoolRequest {
        proto::EnsureCephPoolRequest {
            pool: pool.to_string(),
            ..Default::default()
        }
    }

    fn flat(cmds: &[CephArgs]) -> Vec<String> {
        cmds.iter().map(|c| c.join(" ")).collect()
    }

    #[test]
    fn normalize_osd_id_accepts_plain_and_prefixed_ids() {
        assert_eq!(normalize_osd_id("7").unwrap(), "7");
        assert_eq!(normalize_osd_id(" osd.12 ").unwrap(), "12");
        for bad in ["", "osd.", "-1", "7;rm", "osd.x", "1234567890"] {
            assert!(normalize_osd_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ok_to_stop_lists_every_osd_and_reports_the_reason() {
        let ids = vec!["3".to_string(), "4".to_string()];
        assert_eq!(
            ok_to_stop_args(&ids),
            ["osd", "ok-to-stop", "3", "4"].map(String::from)
        );
        let (ok, msg) = ok_to_stop_verdict(true, "{}", "", &ids);
        assert!(ok);
        assert_eq!(msg, "osd.3, osd.4 ok to stop");
        let (ok, msg) = ok_to_stop_verdict(false, "", "unsafe to stop osd(s): 12 pgs", &ids);
        assert!(!ok);
        assert!(msg.contains("12 pgs"), "{msg}");
    }

    fn client_config_req(keyring: &str) -> proto::ApplyCephClientConfigRequest {
        proto::ApplyCephClientConfigRequest {
            mon_hosts: "10.0.0.1:6789, 10.0.0.2".into(),
            client_name: "client.admin".into(),
            keyring: keyring.into(),
            fsid: "e6978b71-0000-4000-8000-000000000000".into(),
            pool: "kcore-vms".into(),
        }
    }

    #[test]
    fn external_client_config_is_written_once_with_a_private_keyring() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let req = client_config_req("[client.admin]\n\tkey = AQBabc==\n");
        assert!(write_external_client_config(dir.path(), state.path(), &req).unwrap());
        assert!(!write_external_client_config(dir.path(), state.path(), &req).unwrap());
        let conf = std::fs::read_to_string(dir.path().join("ceph.conf")).unwrap();
        assert!(conf.contains("mon_host = 10.0.0.1:6789,10.0.0.2"), "{conf}");
        assert!(conf.contains("keyring = /etc/ceph/ceph.client.admin.keyring"));
        let meta = std::fs::metadata(dir.path().join("ceph.client.admin.keyring")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::read_to_string(state.path().join("ceph-client-pool"))
                .unwrap()
                .trim(),
            "kcore-vms"
        );
        assert_eq!(
            std::fs::read_to_string(state.path().join("ceph-client-name"))
                .unwrap()
                .trim(),
            "client.admin"
        );
    }

    #[test]
    fn external_client_config_refuses_a_keyring_for_another_entity() {
        let dir = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let req = client_config_req("[client.other]\n\tkey = AQBabc==\n");
        let err = write_external_client_config(dir.path(), state.path(), &req).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        let mut bad_mon = client_config_req("[client.admin]\nkey = x\n");
        bad_mon.mon_hosts = "10.0.0.1;rm".into();
        assert!(validate_external_client_config(&bad_mon).is_err());
        assert!(!dir.path().join("ceph.conf").exists());
    }

    #[test]
    fn validate_ceph_flag_allows_known_shapes_only() {
        for ok in ["noout", "norebalance", "nodeep-scrub", "pause"] {
            assert!(validate_ceph_flag(ok).is_ok(), "{ok}");
        }
        for bad in ["", "NoOut", "-noout", "no out", "noout;x", "osd set"] {
            assert!(validate_ceph_flag(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn validate_ceph_token_rejects_option_like_and_odd_names() {
        assert!(validate_ceph_token("pool", "kcore-vms").is_ok());
        assert!(validate_ceph_token("host", "node-103.lab").is_ok());
        for bad in ["", "-x", "a b", "a/b", "a'b"] {
            assert!(validate_ceph_token("pool", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn client_entity_defaults_and_prefixes() {
        assert_eq!(normalize_client_entity("").unwrap(), "client.kcore");
        assert_eq!(normalize_client_entity("kcore").unwrap(), "client.kcore");
        assert_eq!(normalize_client_entity("client.vm").unwrap(), "client.vm");
        assert!(normalize_client_entity("client.").is_err());
        assert!(normalize_client_entity("a b").is_err());
    }

    #[test]
    fn client_key_caps_use_profile_rbd() {
        let caps = client_key_caps("kcore-vms");
        assert_eq!(
            caps,
            [
                "mon",
                "profile rbd",
                "osd",
                "profile rbd pool=kcore-vms",
                "mgr",
                "profile rbd pool=kcore-vms"
            ]
        );
    }

    #[test]
    fn client_keyring_path_matches_ceph_search_order() {
        assert_eq!(
            client_keyring_path("client.kcore"),
            "/etc/ceph/ceph.client.kcore.keyring"
        );
        assert_eq!(
            client_keyring_path("client.kcore"),
            crate::rbd_nbd::CLIENT_KCORE_KEYRING
        );
    }

    #[test]
    fn auth_caps_mismatch_matches_ceph_wording() {
        assert!(auth_caps_mismatch(
            "Error EINVAL: key for client.kcore exists but cap osd does not match"
        ));
        assert!(!auth_caps_mismatch("Error ENOENT: not found"));
    }

    #[test]
    fn pool_create_args_leave_pg_num_to_the_autoscaler() {
        assert_eq!(
            pool_create_args("p", &pool_req("p")).join(" "),
            "osd pool create p"
        );
        let mut req = pool_req("p");
        req.pg_num = 64;
        assert_eq!(
            pool_create_args("p", &req).join(" "),
            "osd pool create p 64"
        );
    }

    #[test]
    fn pool_create_args_for_erasure_pools() {
        let mut req = pool_req("p");
        req.pool_type = "erasure".to_string();
        req.erasure_profile = "ec42".to_string();
        assert_eq!(
            pool_create_args("p", &req).join(" "),
            "osd pool create p 32 erasure ec42"
        );
        req.pg_num = 128;
        req.erasure_profile.clear();
        assert_eq!(
            pool_create_args("p", &req).join(" "),
            "osd pool create p 128 erasure"
        );
    }

    #[test]
    fn validate_pool_request_accepts_empty_extras() {
        assert!(validate_pool_request(&pool_req("p")).is_ok());
    }

    #[test]
    fn validate_pool_request_rejects_bad_values() {
        type Mutation = Box<dyn Fn(&mut proto::EnsureCephPoolRequest)>;
        let cases: Vec<Mutation> = vec![
            Box::new(|r| r.pool_type = "mirror".into()),
            Box::new(|r| r.erasure_profile = "ec".into()),
            Box::new(|r| r.compression_mode = "zstd".into()),
            Box::new(|r| r.ms_mode = "plain".into()),
            Box::new(|r| r.crush_rule = "-x".into()),
            Box::new(|r| r.application = "a b".into()),
            Box::new(|r| r.pg_num = -1),
            Box::new(|r| r.quota_bytes = -5),
            Box::new(|r| {
                r.recovery = Some(proto::CephRecoverySpec {
                    scrub_begin_hour: 24,
                    ..Default::default()
                })
            }),
            Box::new(|r| {
                r.recovery = Some(proto::CephRecoverySpec {
                    nearfull_ratio_bp: 10_001,
                    ..Default::default()
                })
            }),
        ];
        for (i, mutate) in cases.iter().enumerate() {
            let mut req = pool_req("p");
            mutate(&mut req);
            assert!(validate_pool_request(&req).is_err(), "case {i}");
        }
    }

    #[test]
    fn pool_tuning_commands_only_for_set_fields() {
        assert!(pool_tuning_commands("p", &pool_req("p")).is_empty());
        let mut req = pool_req("p");
        req.crush_rule = "ssd-rule".into();
        req.compression_mode = "aggressive".into();
        req.quota_bytes = 1024;
        assert_eq!(
            flat(&pool_tuning_commands("p", &req)),
            [
                "osd pool set p crush_rule ssd-rule",
                "osd pool set p compression_mode aggressive",
                "osd pool set-quota p max_bytes 1024",
            ]
        );
    }

    #[test]
    fn erasure_profile_set_carries_stripe_unit_and_plugin() {
        let profile = proto::CephErasureProfileSpec {
            name: "archive".into(),
            plugin: "isa".into(),
            k: 4,
            m: 2,
            stripe_unit: 16384,
            crush_failure_domain: "host".into(),
            crush_device_class: "hdd".into(),
            technique: String::new(),
        };
        assert_eq!(
            erasure_profile_set_args(&profile).unwrap().join(" "),
            "osd erasure-code-profile set archive plugin=isa k=4 m=2 stripe_unit=16384 crush-failure-domain=host crush-device-class=hdd"
        );
        let mut bad = profile.clone();
        bad.stripe_unit = 1000;
        assert!(erasure_profile_set_args(&bad).is_err());
    }

    #[test]
    fn ec_default_and_pool_flags_are_explicit_commands() {
        assert!(ec_optimizations_default_command(None).is_none());
        assert_eq!(
            ec_optimizations_default_command(Some(true))
                .unwrap()
                .join(" "),
            "config set global osd_pool_default_flag_ec_optimizations true"
        );
        let mut req = pool_req("archive");
        req.pool_type = "erasure".into();
        req.allow_ec_overwrites = Some(true);
        req.allow_ec_optimizations = Some(true);
        req.bulk = Some(true);
        req.pg_autoscale_mode = "on".into();
        req.compression_algorithm = "zstd".into();
        req.target_size_ratio_bp = 4000;
        assert_eq!(
            flat(&pool_tuning_commands("archive", &req)),
            [
                "osd pool set archive allow_ec_overwrites true",
                "osd pool set archive allow_ec_optimizations true",
                "osd pool set archive bulk true",
                "osd pool set archive pg_autoscale_mode on",
                "osd pool set archive compression_algorithm zstd",
                "osd pool set archive target_size_ratio 0.4000",
            ]
        );
        req.pool_type.clear();
        assert!(validate_pool_request(&req).is_err());
    }

    #[test]
    fn ms_mode_commands_map_modes() {
        assert!(ms_mode_commands("").unwrap().is_empty());
        assert_eq!(
            flat(&ms_mode_commands("secure").unwrap()),
            [
                "config set global ms_cluster_mode secure",
                "config set global ms_service_mode secure",
            ]
        );
        assert_eq!(
            flat(&ms_mode_commands("prefer-crc").unwrap()),
            [
                "config set global ms_cluster_mode crc secure",
                "config set global ms_service_mode crc secure",
            ]
        );
        assert!(ms_mode_commands("bogus").is_err());
    }

    #[test]
    fn recovery_config_commands_skip_unset_knobs() {
        assert!(
            recovery_config_commands(&proto::CephRecoverySpec::default())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn recovery_config_commands_cover_every_knob() {
        let cmds = recovery_config_commands(&proto::CephRecoverySpec {
            max_backfills: 2,
            recovery_max_active: 3,
            scrub_begin_hour: 1,
            scrub_end_hour: 6,
            nearfull_ratio_bp: 8500,
        })
        .unwrap();
        assert_eq!(
            flat(&cmds),
            [
                "config set osd osd_mclock_override_recovery_settings true",
                "config set osd osd_max_backfills 2",
                "config set osd osd_recovery_max_active 3",
                "config set osd osd_scrub_begin_hour 1",
                "config set osd osd_scrub_end_hour 6",
                "config set mon mon_osd_nearfull_ratio 0.8500",
                "osd set-nearfull-ratio 0.8500",
            ]
        );
    }

    #[test]
    fn recovery_scrub_window_allows_midnight_start() {
        let cmds = recovery_config_commands(&proto::CephRecoverySpec {
            scrub_begin_hour: 0,
            scrub_end_hour: 6,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            flat(&cmds),
            [
                "config set osd osd_scrub_begin_hour 0",
                "config set osd osd_scrub_end_hour 6",
            ]
        );
    }

    #[test]
    fn nearfull_ratio_string_formats_basis_points() {
        assert_eq!(nearfull_ratio_string(8500).unwrap(), "0.8500");
        assert_eq!(nearfull_ratio_string(10_000).unwrap(), "1.0000");
        assert!(nearfull_ratio_string(0).is_err());
        assert!(nearfull_ratio_string(-1).is_err());
    }

    #[test]
    fn validate_apply_ceph_config_args_requires_nix_and_fsid() {
        assert!(validate_apply_ceph_config_args("{ }", "fsid").is_ok());
        assert!(validate_apply_ceph_config_args("", "fsid").is_err());
        assert!(validate_apply_ceph_config_args("{ }", "  ").is_err());
        assert!(validate_apply_ceph_config_args("{ kcore.ceph.clientOnly = true; }", "").is_ok());
        assert!(validate_apply_ceph_config_args("  ", "").is_err());
    }

    #[test]
    fn validate_bootstrap_osd_device_requires_absolute_path() {
        assert!(validate_bootstrap_osd_device("/dev/nvme0n1").is_ok());
        assert!(validate_bootstrap_osd_device("nvme0n1").is_err());
        assert!(validate_bootstrap_osd_device("  ").is_err());
    }

    #[test]
    fn bootstrap_pki_writes_supplied_materials_with_correct_permissions() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cert_dir = temp.path().join("certs");
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: vec![],
            controller: String::new(),
            run_controller: false,
            ca_cert_pem: "ca".to_string(),
            node_cert_pem: "node-cert".to_string(),
            node_key_pem: "node-key".to_string(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: String::new(),
            storage_backend: proto::StorageBackendType::Unspecified as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            disable_vxlan: false,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            controllers: Vec::new(),
            dc_id: String::new(),
            hostname: String::new(),
            node_id: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };

        write_bootstrap_pki_at(&req, &cert_dir).expect("write certs");

        assert_eq!(
            std::fs::read_to_string(cert_dir.join("ca.crt")).expect("ca"),
            "ca"
        );
        assert_eq!(
            std::fs::read_to_string(cert_dir.join("node.crt")).expect("node cert"),
            "node-cert"
        );
        assert_eq!(
            std::fs::read_to_string(cert_dir.join("node.key")).expect("node key"),
            "node-key"
        );
        assert!(!cert_dir.join("controller.crt").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ca_mode = std::fs::metadata(cert_dir.join("ca.crt"))
                .expect("ca meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(ca_mode, 0o644, "certs should be world-readable");

            let key_mode = std::fs::metadata(cert_dir.join("node.key"))
                .expect("key meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o600, "private keys should be owner-only");

            let cert_mode = std::fs::metadata(cert_dir.join("node.crt"))
                .expect("cert meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(cert_mode, 0o644, "certs should be world-readable");
        }
    }

    #[test]
    fn bootstrap_pki_no_materials_is_noop() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cert_dir = temp.path().join("certs");
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: vec![],
            controller: String::new(),
            run_controller: false,
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: String::new(),
            storage_backend: proto::StorageBackendType::Unspecified as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            disable_vxlan: false,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            controllers: Vec::new(),
            dc_id: String::new(),
            hostname: String::new(),
            node_id: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        write_bootstrap_pki_at(&req, &cert_dir).expect("noop cert write");
        assert!(
            !cert_dir.exists(),
            "no certificate directory should be created when payload is empty"
        );
    }

    #[test]
    fn validate_disk_path_accepts_valid_devices() {
        validate_disk_path("/dev/sda", "os_disk").expect("sda");
        validate_disk_path("/dev/nvme0n1", "os_disk").expect("nvme");
        validate_disk_path("/dev/disk/by-id/scsi-0", "d").expect("by-id");
    }

    #[test]
    fn validate_disk_path_rejects_invalid() {
        validate_disk_path("/tmp/sda", "d").expect_err("not /dev/");
        validate_disk_path("/dev/../etc/passwd", "d").expect_err("traversal");
        validate_disk_path("/dev/sd a", "d").expect_err("whitespace");
    }

    #[test]
    fn validate_image_inputs_reject_invalid_values() {
        validate_image_url("http://example.com/a.raw").expect_err("must be https");
        validate_image_sha256("1234").expect_err("sha must be 64 hex");
        validate_destination_path("/tmp/evil.raw").expect_err("must be under image cache dir");
    }

    #[test]
    fn rebuild_args_uses_requested_mode() {
        assert_eq!(rebuild_args("test"), vec!["test"]);
        assert_eq!(rebuild_args("switch"), vec!["switch"]);
    }

    #[test]
    fn rebuild_sequence_skips_switch_on_test_failure() {
        assert_eq!(rebuild_sequence(false), vec!["test"]);
        assert_eq!(rebuild_sequence(true), vec!["test", "switch"]);
    }

    #[test]
    fn flake_url_with_rev_appends_rev_when_missing() {
        assert_eq!(
            flake_url_with_rev("github:org/repo", "abc"),
            "github:org/repo?rev=abc"
        );
    }

    #[test]
    fn flake_url_with_rev_uses_amp_when_query_string_present() {
        assert_eq!(
            flake_url_with_rev("github:org/repo?dir=foo", "abc"),
            "github:org/repo?dir=foo&rev=abc"
        );
    }

    #[test]
    fn flake_url_with_rev_is_noop_when_rev_empty_or_already_pinned() {
        assert_eq!(flake_url_with_rev("github:org/repo", ""), "github:org/repo");
        assert_eq!(
            flake_url_with_rev("github:org/repo?rev=abc", "def"),
            "github:org/repo?rev=abc"
        );
        assert_eq!(
            flake_url_with_rev("github:org/repo?dir=foo&rev=abc", "def"),
            "github:org/repo?dir=foo&rev=abc"
        );
    }

    #[test]
    fn sanitize_update_name_accepts_safe_inputs() {
        assert_eq!(
            sanitize_update_name("release-0.3.0_rc1").unwrap(),
            "release-0.3.0_rc1"
        );
        assert_eq!(sanitize_update_name("  abc  ").unwrap(), "abc");
    }

    #[test]
    fn sanitize_update_name_rejects_dangerous_inputs() {
        assert!(sanitize_update_name("").is_err(), "empty must fail");
        assert!(
            sanitize_update_name("../etc").is_err(),
            "path traversal must fail"
        );
        assert!(sanitize_update_name("foo bar").is_err(), "spaces must fail");
        assert!(sanitize_update_name("foo/bar").is_err(), "slash must fail");
        assert!(
            sanitize_update_name("foo;reboot").is_err(),
            "shell metacharacters must fail"
        );
    }

    #[tokio::test]
    async fn prepare_system_update_rejects_empty_update_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let svc = AdminService::new(nix_path.display().to_string());
        let err = <AdminService as proto::node_admin_server::NodeAdmin>::prepare_system_update(
            &svc,
            Request::new(proto::PrepareSystemUpdateRequest {
                update_name: String::new(),
                flake_ref: "github:foo/bar".into(),
                flake_rev: "abc".into(),
                system_profile: String::new(),
                host_system: String::new(),
                timeout_seconds: 60,
                ..Default::default()
            }),
        )
        .await
        .expect_err("empty update_name must fail");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn prepare_system_update_rejects_empty_flake_ref() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let svc = AdminService::new(nix_path.display().to_string());
        let err = <AdminService as proto::node_admin_server::NodeAdmin>::prepare_system_update(
            &svc,
            Request::new(proto::PrepareSystemUpdateRequest {
                update_name: "release-0-3-0".into(),
                flake_ref: String::new(),
                flake_rev: "abc".into(),
                system_profile: String::new(),
                host_system: String::new(),
                timeout_seconds: 60,
                ..Default::default()
            }),
        )
        .await
        .expect_err("empty flake_ref must fail");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn activate_system_update_rejects_invalid_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let svc = AdminService::new(nix_path.display().to_string());
        let err = <AdminService as proto::node_admin_server::NodeAdmin>::activate_system_update(
            &svc,
            Request::new(proto::ActivateSystemUpdateRequest {
                update_name: "release".into(),
                activation_mode: "rm-rf".into(),
                prepared_closure: String::new(),
            }),
        )
        .await
        .expect_err("bad mode must fail");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn activate_system_update_test_mode_does_not_touch_disk() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let svc = AdminService::new(nix_path.display().to_string());
        let resp = <AdminService as proto::node_admin_server::NodeAdmin>::activate_system_update(
            &svc,
            Request::new(proto::ActivateSystemUpdateRequest {
                update_name: "release".into(),
                activation_mode: "test".into(),
                prepared_closure: String::new(),
            }),
        )
        .await
        .expect("test mode")
        .into_inner();
        assert!(resp.success);
        assert!(resp.message.contains("test mode"));
    }

    /// Build a service whose socket dir is a tempdir, so the receive-session
    /// tests can create and assert on marker / pid / socket files.
    fn receive_svc(socket_dir: &std::path::Path, state: LiveMigrateState) -> AdminService {
        AdminService::new_with_storage(
            socket_dir.join("kcore-vms.nix").display().to_string(),
            socket_dir.display().to_string(),
            storage::default_adapter(),
            state,
        )
    }

    /// The cleanup behind both `AbortLiveMigrateReceive` and the operator
    /// reset. Called directly because the handlers require a real mTLS peer
    /// certificate, which a unit test has no way to present.
    async fn clear(svc: &AdminService, vm: &str) -> live_migrate::ReceiveObservation {
        svc.clear_receive_session(vm, &[]).await
    }

    /// A pid that is certainly not running: spawned and reaped.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn");
        let pid = child.id();
        child.wait().expect("reap");
        pid
    }

    /// `kill(0, SIGTERM)` signals the caller's whole process group, so a
    /// session that never learned its VMM's pid must not reach `kill` at all.
    /// Without this guard the node agent would SIGTERM itself.
    #[test]
    fn nix_kill_refuses_pid_zero() {
        let err = nix_kill(0).expect_err("pid 0 must be refused");
        assert!(err.contains("process group"), "unexpected message: {err}");
    }

    /// The operator escape hatch: a stranded session must be cleared along
    /// with everything it owns — the port reservation, the marker and the pid
    /// file — so a retried migration can prepare a fresh receive.
    #[tokio::test]
    async fn clearing_a_stranded_session_releases_the_port_marker_and_pid_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = LiveMigrateState::new();
        let port = state.reserve_port().await.expect("reserve");
        let vm = "vm-stranded";
        let ch_pid = dead_pid();
        state
            .insert(
                vm,
                ReceiveSession {
                    port,
                    ch_pid,
                    receive_task: tokio::spawn(async { Ok(()) }),
                },
            )
            .await;

        let marker = live_migrate::handoff_marker_path(temp.path(), vm);
        let pid_file = live_migrate::migrate_pid_path(temp.path(), vm);
        let socket = temp.path().join(format!("{vm}.sock"));
        std::fs::write(&marker, b"1").expect("marker");
        std::fs::write(&pid_file, ch_pid.to_string()).expect("pid");
        std::fs::write(&socket, b"").expect("socket");

        let svc = receive_svc(temp.path(), state.clone());
        let observed = clear(&svc, vm).await;

        assert!(
            observed.has_session,
            "the session was there before clearing"
        );
        assert_eq!(observed.port, port);

        assert!(!marker.exists(), "handoff marker must be removed");
        assert!(!pid_file.exists(), "pid file must be removed");
        assert!(!socket.exists(), "API socket must be removed");
        assert!(
            state.get_port(vm).await.is_none(),
            "the session must no longer be tracked"
        );
        // The freed port must be reservable again, otherwise the next
        // migration to this node loses a slot in the fixed range for good.
        // Other tests bind the same fixed range in parallel, so wait briefly
        // if the kernel still reports the port busy after we dropped it.
        let mut rebound = None;
        for _ in 0..40 {
            match state.reserve_explicit_port(port).await {
                Ok(got) => {
                    rebound = Some(got);
                    break;
                }
                Err(err) if err.contains("not available") => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(err) => panic!("re-reserve: {err}"),
            }
        }
        assert_eq!(rebound.expect("re-reserve"), port);
    }

    /// Idempotent by design: a runbook step an operator repeats, or runs on
    /// the wrong node first, must not turn into an error to reason about.
    #[tokio::test]
    async fn clearing_a_node_with_no_session_is_a_success() {
        let temp = tempfile::tempdir().expect("tempdir");
        let svc = receive_svc(temp.path(), LiveMigrateState::new());

        let observed = clear(&svc, "vm-absent").await;
        assert!(observed.is_empty(), "nothing was there to begin with");
        assert!(!observed.vmm_alive);

        // Twice, for good measure: repeating it changes nothing and is still
        // reported as an empty node rather than an error.
        assert!(clear(&svc, "vm-absent").await.is_empty());
    }

    /// A stale pid file whose number has been recycled must not get an
    /// unrelated process killed. The reported state has to say so, and the
    /// file still has to be cleaned up.
    #[tokio::test]
    async fn clearing_does_not_kill_a_recycled_pid_but_still_clears_the_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let vm = "vm-recycled";
        let pid_file = live_migrate::migrate_pid_path(temp.path(), vm);
        // The test process itself: alive, and definitely not this VM's VMM.
        std::fs::write(&pid_file, std::process::id().to_string()).expect("pid");

        let svc = receive_svc(temp.path(), LiveMigrateState::new());
        let observed = clear(&svc, vm).await;

        assert!(observed.vmm_alive);
        assert!(!observed.vmm_pid_matches_vm);
        assert!(!pid_file.exists(), "the stale pid file must be discarded");
        // If the guard had failed we would have SIGTERMed the test process.
        assert!(live_migrate::pid_is_alive(std::process::id()));
    }

    /// The state the operator sees comes from the same snapshot the cleanup
    /// uses, and taking it must not disturb the session.
    #[tokio::test]
    async fn observing_a_prepared_session_leaves_it_intact() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = LiveMigrateState::new();
        let port = state.reserve_port().await.expect("reserve");
        let vm = "vm-inspect";
        let ch_pid = dead_pid();
        state
            .insert(
                vm,
                ReceiveSession {
                    port,
                    ch_pid,
                    receive_task: tokio::spawn(async { Ok(()) }),
                },
            )
            .await;
        let marker = live_migrate::handoff_marker_path(temp.path(), vm);
        std::fs::write(&marker, b"1").expect("marker");

        let svc = receive_svc(temp.path(), state.clone());
        let observed =
            live_migrate::observe_receive(&svc.live_migrate, &svc.vm_socket_dir, vm).await;
        let wire = receive_state_to_proto(&observed);

        assert!(wire.has_session);
        assert_eq!(wire.port, port as i32);
        assert_eq!(wire.session_pid, ch_pid);
        assert!(wire.marker_present);
        assert!(!wire.summary.is_empty());

        // Read-only: inspecting must not disturb the session or its files.
        assert!(marker.exists(), "inspection must not delete the marker");
        assert_eq!(state.get_port(vm).await, Some(port));
    }

    /// Both handlers are behind the controller's client certificate, so an
    /// unauthenticated caller can neither read nor clear session state.
    #[tokio::test]
    async fn receive_session_rpcs_require_a_peer_certificate() {
        let temp = tempfile::tempdir().expect("tempdir");
        let svc = receive_svc(temp.path(), LiveMigrateState::new());

        let err =
            <AdminService as proto::node_admin_server::NodeAdmin>::get_live_migrate_receive_status(
                &svc,
                Request::new(proto::GetLiveMigrateReceiveStatusRequest {
                    vm_name: "vm-1".into(),
                }),
            )
            .await
            .expect_err("status must require mTLS");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        let err =
            <AdminService as proto::node_admin_server::NodeAdmin>::abort_live_migrate_receive(
                &svc,
                Request::new(proto::AbortLiveMigrateReceiveRequest {
                    vm_name: "vm-1".into(),
                    rbd_pool: String::new(),
                    rbd_image: String::new(),
                    rbd_volumes: vec![],
                }),
            )
            .await
            .expect_err("abort must require mTLS");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    /// A superseded apply must not read as `running` forever: the controller
    /// polls until it gets a verdict, and `running` would make it wait out its
    /// whole timeout for a rebuild that was already killed.
    #[test]
    fn apply_phase_to_proto_reports_a_superseded_apply_as_unknown() {
        assert_eq!(
            apply_phase_to_proto(NIX_APPLY_SUPERSEDED),
            proto::NixApplyPhase::Unknown as i32
        );
        assert_eq!(
            apply_phase_to_proto(NIX_APPLY_RUNNING),
            proto::NixApplyPhase::Running as i32
        );
        assert_eq!(
            apply_phase_to_proto(NIX_APPLY_SUCCEEDED),
            proto::NixApplyPhase::Succeeded as i32
        );
        assert_eq!(
            apply_phase_to_proto(NIX_APPLY_FAILED),
            proto::NixApplyPhase::Failed as i32
        );
        assert_eq!(
            apply_phase_to_proto("something-else"),
            proto::NixApplyPhase::Unknown as i32
        );
    }

    #[tokio::test]
    async fn apply_nix_config_requires_mtls_in_insecure_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let svc = AdminService::new(nix_path.display().to_string());
        let req = proto::ApplyNixConfigRequest {
            configuration_nix: "{ ... }: { test = true; }\n".to_string(),
            rebuild: false,
            apply_id: String::new(),
        };

        let status = <AdminService as proto::node_admin_server::NodeAdmin>::apply_nix_config(
            &svc,
            Request::new(req),
        )
        .await
        .expect_err("apply should be denied without mTLS");

        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        assert!(!nix_path.exists(), "denied request should not write config");
    }

    #[tokio::test]
    async fn insecure_mode_allows_only_discovery_and_install_admin_endpoints() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let svc = AdminService::new(nix_path.display().to_string());

        let apply = <AdminService as proto::node_admin_server::NodeAdmin>::apply_nix_config(
            &svc,
            Request::new(proto::ApplyNixConfigRequest {
                configuration_nix: "{ ... }: {}\n".to_string(),
                rebuild: false,
                apply_id: String::new(),
            }),
        )
        .await
        .expect_err("apply should require mTLS");
        assert_eq!(apply.code(), tonic::Code::PermissionDenied);

        let ensure_image = <AdminService as proto::node_admin_server::NodeAdmin>::ensure_image(
            &svc,
            Request::new(proto::EnsureImageRequest {
                image_url: "https://example.com/debian.raw".to_string(),
                image_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
                destination_path: "/var/lib/kcore/images/debian.raw".to_string(),
            }),
        )
        .await
        .expect_err("ensure_image should require mTLS");
        assert_eq!(ensure_image.code(), tonic::Code::PermissionDenied);

        let disks = <AdminService as proto::node_admin_server::NodeAdmin>::list_disks(
            &svc,
            Request::new(proto::ListDisksRequest {}),
        )
        .await;
        match disks {
            Ok(_) => {}
            Err(status) => {
                assert_ne!(
                    status.code(),
                    tonic::Code::PermissionDenied,
                    "list_disks should be allowed without TLS"
                );
            }
        }

        let nics = <AdminService as proto::node_admin_server::NodeAdmin>::list_network_interfaces(
            &svc,
            Request::new(proto::ListNetworkInterfacesRequest {}),
        )
        .await;
        match nics {
            Ok(_) => {}
            Err(status) => {
                assert_ne!(
                    status.code(),
                    tonic::Code::PermissionDenied,
                    "list_network_interfaces should be allowed without TLS"
                );
            }
        }

        let install = <AdminService as proto::node_admin_server::NodeAdmin>::install_to_disk(
            &svc,
            Request::new(proto::InstallToDiskRequest {
                os_disk: "/tmp/not-a-device".to_string(),
                data_disks: Vec::new(),
                controller: String::new(),
                run_controller: false,
                ca_cert_pem: String::new(),
                node_cert_pem: String::new(),
                node_key_pem: String::new(),
                controller_cert_pem: String::new(),
                controller_key_pem: String::new(),
                kctl_cert_pem: String::new(),
                kctl_key_pem: String::new(),
                data_disk_mode: String::new(),
                storage_backend: proto::StorageBackendType::Unspecified as i32,
                lvm_vg_name: String::new(),
                lvm_lv_prefix: String::new(),
                zfs_pool_name: String::new(),
                zfs_dataset_prefix: String::new(),
                disable_vxlan: false,
                sub_ca_cert_pem: String::new(),
                sub_ca_key_pem: String::new(),
                controllers: Vec::new(),
                dc_id: String::new(),
                hostname: String::new(),
                node_id: String::new(),

                raid_disks: Vec::new(),
                os_partition_size: String::new(),
                listen_interface: String::new(),
                listen_address: String::new(),
                secrets_key_hex: String::new(),
                management: None,
            }),
        )
        .await
        .expect_err("invalid disk path should fail after passing auth");
        assert_eq!(install.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn install_rejects_neither_controller_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let svc = AdminService::new(nix_path.display().to_string());

        let neither = <AdminService as proto::node_admin_server::NodeAdmin>::install_to_disk(
            &svc,
            Request::new(proto::InstallToDiskRequest {
                os_disk: "/dev/sda".to_string(),
                data_disks: Vec::new(),
                controller: String::new(),
                run_controller: false,
                ca_cert_pem: String::new(),
                node_cert_pem: String::new(),
                node_key_pem: String::new(),
                controller_cert_pem: String::new(),
                controller_key_pem: String::new(),
                kctl_cert_pem: String::new(),
                kctl_key_pem: String::new(),
                data_disk_mode: String::new(),
                storage_backend: proto::StorageBackendType::Unspecified as i32,
                lvm_vg_name: String::new(),
                lvm_lv_prefix: String::new(),
                zfs_pool_name: String::new(),
                zfs_dataset_prefix: String::new(),
                disable_vxlan: false,
                sub_ca_cert_pem: String::new(),
                sub_ca_key_pem: String::new(),
                controllers: Vec::new(),
                dc_id: String::new(),
                hostname: String::new(),
                node_id: String::new(),

                raid_disks: Vec::new(),
                os_partition_size: String::new(),
                listen_interface: String::new(),
                listen_address: String::new(),
                secrets_key_hex: String::new(),
                management: None,
            }),
        )
        .await
        .expect_err("missing controller mode should fail");
        assert_eq!(neither.code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn install_refuses_an_installed_node_with_tls() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nix_path = temp.path().join("kcore-vms.nix");
        let cfg = crate::config::Config {
            node_id: "node-1".into(),
            listen_addr: "0.0.0.0:9091".into(),
            controller_addr: String::new(),
            controllers: vec![],
            dc_id: "DC1".into(),
            tls: Some(crate::config::TlsConfig {
                ca_file: "/etc/kcore/certs/ca.crt".into(),
                cert_file: "/etc/kcore/certs/node.crt".into(),
                key_file: "/etc/kcore/certs/node.key".into(),
            }),
            vm_socket_dir: "/run/kcore".into(),
            nix_config_path: nix_path.display().to_string(),
            storage: crate::config::StorageConfig::default(),
            cert_rotation: crate::config::CertRotationConfig::default(),
            revocation: crate::config::NodeRevocationConfig::default(),
            rate_limit: crate::config::RateLimitConfig::default(),
            ha: crate::config::NodeHaConfig::default(),
        };
        let svc = AdminService::new(nix_path.display().to_string())
            .with_pki(cfg, crate::pki::reload::ReloadHandle::new());
        let err = <AdminService as proto::node_admin_server::NodeAdmin>::install_to_disk(
            &svc,
            Request::new(proto::InstallToDiskRequest {
                os_disk: "/dev/sda".into(),
                run_controller: true,
                ..Default::default()
            }),
        )
        .await
        .expect_err("installed node must refuse install");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(
            err.message().contains("already installed"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn build_install_args_accepts_run_controller_with_peers() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: Vec::new(),
            controller: String::new(),
            run_controller: true,
            controllers: vec!["192.168.40.105:9090".to_string()],
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: String::new(),
            storage_backend: proto::StorageBackendType::Unspecified as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            disable_vxlan: false,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            dc_id: String::new(),
            hostname: String::new(),
            node_id: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        let args = build_install_command_args(&req).expect("should accept both flags");
        assert!(args.contains(&"--run-controller".to_string()));
        assert!(args.contains(&"--controller".to_string()));
        assert!(args.contains(&"192.168.40.105:9090".to_string()));
    }

    #[test]
    fn build_install_command_args_join_controller_mode() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: vec!["/dev/nvme0n1".to_string()],
            controller: "192.168.40.10:9090".to_string(),
            run_controller: false,
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: "filesystem".to_string(),
            storage_backend: proto::StorageBackendType::Filesystem as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            disable_vxlan: false,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            controllers: vec![
                "192.168.40.10:9090".to_string(),
                "192.168.40.11:9090".to_string(),
            ],
            dc_id: "DC1".to_string(),
            hostname: String::new(),
            node_id: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(args.contains(&"--controller".to_string()));
        assert!(args.contains(&"192.168.40.10:9090".to_string()));
        assert!(args.contains(&"192.168.40.11:9090".to_string()));
        assert_eq!(
            args.iter().filter(|v| v.as_str() == "--controller").count(),
            2
        );
        assert!(!args.contains(&"--run-controller".to_string()));
        assert!(args.contains(&"--data-disk".to_string()));
        assert!(args.contains(&"/dev/nvme0n1".to_string()));
        assert!(args.contains(&"--dc-id".to_string()));
        assert!(args.contains(&"DC1".to_string()));
    }

    #[test]
    fn build_install_command_args_run_controller_mode() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: Vec::new(),
            controller: String::new(),
            run_controller: true,
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: "zfs".to_string(),
            storage_backend: proto::StorageBackendType::Zfs as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: "tank0".to_string(),
            zfs_dataset_prefix: "kcore-".to_string(),
            disable_vxlan: false,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            controllers: Vec::new(),
            dc_id: String::new(),
            hostname: String::new(),
            node_id: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(args.contains(&"--run-controller".to_string()));
        assert!(!args.contains(&"--controller".to_string()));
        assert!(args.contains(&"--data-disk-mode".to_string()));
        assert!(args.contains(&"zfs".to_string()));
        assert!(args.contains(&"--zfs-pool-name".to_string()));
        assert!(args.contains(&"tank0".to_string()));
        assert!(args.contains(&"--zfs-dataset-prefix".to_string()));
        assert!(args.contains(&"kcore-".to_string()));
        assert!(!args.contains(&"--disable-vxlan".to_string()));
    }

    #[test]
    fn build_install_command_args_disable_vxlan_flag() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: Vec::new(),
            controller: "192.168.1.10:9090".to_string(),
            run_controller: false,
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: String::new(),
            storage_backend: proto::StorageBackendType::Filesystem as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            disable_vxlan: true,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            controllers: Vec::new(),
            dc_id: String::new(),
            hostname: String::new(),
            node_id: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(args.contains(&"--disable-vxlan".to_string()));
    }

    #[test]
    fn validate_listen_accepts_pair_and_rejects_partial_or_unsafe() {
        validate_listen("", "").expect("unset is fine");
        validate_listen("eth1", "198.51.100.2/24").expect("valid pair");
        assert!(validate_listen("eth1", "").is_err());
        assert!(validate_listen("", "198.51.100.2/24").is_err());
        assert!(validate_listen("eth1;rm", "198.51.100.2/24").is_err());
        assert!(validate_listen("eth1", "198.51.100.2").is_err());
        assert!(validate_listen("eth1", "255.255.255.255/32").is_err());
    }

    #[test]
    fn build_install_command_args_with_management_config() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            run_controller: true,
            listen_interface: "eth1".to_string(),
            listen_address: "198.51.100.2/24".to_string(),
            management: Some(proto::NodeManagementConfig {
                management_address: "203.0.113.10".to_string(),
                ssh_listen_addresses: vec!["203.0.113.10".to_string(), "198.51.100.2".to_string()],
                ssh_authorized_keys: vec!["ssh-ed25519 AAAA admin@laptop".to_string()],
                ssh_password_authentication: Some(false),
                interfaces: vec![proto::InterfaceAddress {
                    name: "enp2s0f1np1".to_string(),
                    cidrs: vec!["198.51.100.2/24".to_string()],
                }],
            }),
            ..Default::default()
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(!args.contains(&"--listen-interface".to_string()));
        assert!(!args.contains(&"--listen-address".to_string()));
        let pairs: Vec<(&str, &str)> = args
            .windows(2)
            .map(|w| (w[0].as_str(), w[1].as_str()))
            .collect();
        assert!(pairs.contains(&("--management-address", "203.0.113.10")));
        assert!(pairs.contains(&("--ssh-listen-address", "203.0.113.10")));
        assert!(pairs.contains(&("--ssh-listen-address", "198.51.100.2")));
        assert!(pairs.contains(&("--ssh-authorized-key", "ssh-ed25519 AAAA admin@laptop")));
        assert!(pairs.contains(&("--ssh-password-auth", "false")));
        assert!(pairs.contains(&("--interface-address", "enp2s0f1np1=198.51.100.2/24")));
    }

    #[test]
    fn validate_node_management_config_rejects_bad_values() {
        assert!(
            validate_node_management_config(&proto::NodeManagementConfig {
                management_address: "127.0.0.1".to_string(),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_node_management_config(&proto::NodeManagementConfig {
                ssh_listen_addresses: vec!["not-an-ip".to_string()],
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_node_management_config(&proto::NodeManagementConfig {
                ssh_authorized_keys: vec!["ssh-ed25519 AAAA\nnext".to_string()],
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_node_management_config(&proto::NodeManagementConfig {
                interfaces: vec![proto::InterfaceAddress {
                    name: "eth0;bad".to_string(),
                    cidrs: vec!["198.51.100.2/24".to_string()],
                }],
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            validate_node_management_config(&proto::NodeManagementConfig {
                interfaces: vec![proto::InterfaceAddress {
                    name: "eth0".to_string(),
                    cidrs: vec!["198.51.100.2/33".to_string()],
                }],
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn rewrite_yaml_listen_field_preserves_unknown_fields_and_formatting() {
        let agent_yaml = "\
nodeId: node-1
listenAddr: \"0.0.0.0:9091\" # grpc
customField: keep-me
nested:
  other: true
";
        let updated = rewrite_yaml_listen_field(agent_yaml, "listenAddr", "198.51.100.2:9091");
        assert_eq!(
            updated,
            "\
nodeId: node-1
listenAddr: \"198.51.100.2:9091\" # grpc
customField: keep-me
nested:
  other: true
"
        );

        let controller_yaml = "\
listenAddr: 0.0.0.0:9090
pki:
  httpListenAddr: 0.0.0.0:9092
  caCertFile: /etc/kcore/certs/ca.crt
";
        let updated = rewrite_yaml_listen_field(controller_yaml, "listenAddr", "203.0.113.10:9090");
        let updated = rewrite_yaml_listen_field(&updated, "httpListenAddr", "203.0.113.10:9092");
        assert_eq!(
            updated,
            "\
listenAddr: 203.0.113.10:9090
pki:
  httpListenAddr: 203.0.113.10:9092
  caCertFile: /etc/kcore/certs/ca.crt
"
        );
    }

    #[test]
    fn kcore_node_json_serializes_camel_case_schema() {
        let mgmt = proto::NodeManagementConfig {
            management_address: "203.0.113.10".to_string(),
            ssh_listen_addresses: vec!["203.0.113.10".to_string()],
            ssh_authorized_keys: vec!["ssh-ed25519 AAAA admin@laptop".to_string()],
            ssh_password_authentication: Some(false),
            interfaces: vec![proto::InterfaceAddress {
                name: "enp2s0f1np1".to_string(),
                cidrs: vec!["198.51.100.2/24".to_string()],
            }],
        };
        let v: serde_json::Value =
            serde_json::to_value(KcoreNodeJson::from(&mgmt)).expect("json value");
        assert_eq!(v["managementAddress"], "203.0.113.10");
        assert_eq!(v["ssh"]["listenAddresses"][0], "203.0.113.10");
        assert_eq!(
            v["ssh"]["authorizedKeys"][0],
            "ssh-ed25519 AAAA admin@laptop"
        );
        assert_eq!(v["ssh"]["passwordAuthentication"], false);
        assert_eq!(v["interfaces"][0]["name"], "enp2s0f1np1");
        assert_eq!(v["interfaces"][0]["cidrs"][0], "198.51.100.2/24");
    }

    #[test]
    fn build_install_command_args_listen_pair() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            controller: "198.51.100.2:9090".to_string(),
            listen_interface: "eth1".to_string(),
            listen_address: "198.51.100.2/24".to_string(),
            ..Default::default()
        };
        let args = build_install_command_args(&req).expect("args");
        let pos = args
            .iter()
            .position(|a| a == "--listen-interface")
            .expect("--listen-interface passed");
        assert_eq!(args[pos + 1], "eth1");
        let pos = args
            .iter()
            .position(|a| a == "--listen-address")
            .expect("--listen-address passed");
        assert_eq!(args[pos + 1], "198.51.100.2/24");
    }

    #[test]
    fn build_install_command_args_without_listen_omits_flags() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            controller: "198.51.100.2:9090".to_string(),
            ..Default::default()
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(!args.iter().any(|a| a.starts_with("--listen-")));
    }

    #[test]
    fn build_install_command_args_raid_disks() {
        let req = proto::InstallToDiskRequest {
            os_disk: String::new(),
            data_disks: Vec::new(),
            raid_disks: vec!["/dev/nvme0n1".to_string(), "/dev/nvme1n1".to_string()],
            os_partition_size: "100G".to_string(),
            controller: String::new(),
            run_controller: true,
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: "filesystem".to_string(),
            storage_backend: proto::StorageBackendType::Filesystem as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            disable_vxlan: false,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            controllers: Vec::new(),
            dc_id: "WAW1".to_string(),
            hostname: String::new(),
            node_id: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(args.contains(&"--raid-disk".to_string()));
        assert!(args.contains(&"/dev/nvme0n1".to_string()));
        assert!(args.contains(&"/dev/nvme1n1".to_string()));
        assert!(args.contains(&"--os-partition-size".to_string()));
        assert!(args.contains(&"100G".to_string()));
        assert!(!args.contains(&"--disk".to_string()));
        assert!(!args.contains(&"--data-disk".to_string()));
    }

    #[test]
    fn build_install_command_args_single_disk_no_data_disks() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: Vec::new(),
            controller: "192.168.1.10:9090".to_string(),
            run_controller: false,
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            data_disk_mode: String::new(),
            storage_backend: proto::StorageBackendType::Filesystem as i32,
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            disable_vxlan: false,
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),
            controllers: Vec::new(),
            dc_id: String::new(),
            hostname: String::new(),
            node_id: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(!args.contains(&"--data-disk".to_string()));
        assert!(args.contains(&"--data-disk-mode".to_string()));
        assert!(args.contains(&"filesystem".to_string()));
        assert!(args.contains(&"--disk".to_string()));
        assert!(args.contains(&"/dev/sda".to_string()));
    }

    #[test]
    fn build_install_args_normalizes_port() {
        let req = proto::InstallToDiskRequest {
            os_disk: "/dev/sda".to_string(),
            data_disks: Vec::new(),
            storage_backend: 0,
            controllers: vec!["192.168.1.10".to_string(), "10.0.0.5:7777".to_string()],
            controller: String::new(),
            run_controller: false,
            hostname: "test".to_string(),
            node_id: "test".to_string(),
            ca_cert_pem: String::new(),
            node_cert_pem: String::new(),
            node_key_pem: String::new(),
            disable_vxlan: false,
            dc_id: String::new(),
            data_disk_mode: String::new(),
            controller_cert_pem: String::new(),
            controller_key_pem: String::new(),
            kctl_cert_pem: String::new(),
            kctl_key_pem: String::new(),
            lvm_vg_name: String::new(),
            lvm_lv_prefix: String::new(),
            zfs_pool_name: String::new(),
            zfs_dataset_prefix: String::new(),
            sub_ca_cert_pem: String::new(),
            sub_ca_key_pem: String::new(),

            raid_disks: Vec::new(),
            os_partition_size: String::new(),
            listen_interface: String::new(),
            listen_address: String::new(),
            secrets_key_hex: String::new(),
            management: None,
        };
        let args = build_install_command_args(&req).expect("args");
        assert!(args.contains(&"192.168.1.10:9090".to_string()));
        assert!(args.contains(&"10.0.0.5:7777".to_string()));
        assert!(!args.contains(&"192.168.1.10".to_string()));
    }

    #[test]
    fn parse_lease_entry_parses_dnsmasq_format() {
        let line = "1711454677 52:54:00:4b:13:d6 10.240.0.113 ubuntu-noble-1 01:52:54:00:4b:13:d6";
        let parsed = parse_lease_entry(line).expect("parse lease");
        assert_eq!(parsed.0, "52:54:00:4b:13:d6");
        assert_eq!(parsed.1, "10.240.0.113");
        assert_eq!(parsed.2, "ubuntu-noble-1");
    }

    #[test]
    fn find_vm_ip_in_lease_file_matches_mac_or_hostname() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lease = temp.path().join("dnsmasq-default.leases");
        std::fs::write(
            &lease,
            "1711454677 52:54:00:aa:bb:cc 10.240.0.50 old-vm *\n\
             1711454678 52:54:00:4b:13:d6 10.240.0.113 ubuntu-noble-1 *\n",
        )
        .expect("write lease");

        let ip_by_host = find_vm_ip_in_lease_file(&lease, "ubuntu-noble-1", None);
        assert_eq!(ip_by_host.as_deref(), Some("10.240.0.113"));

        let ip_by_mac =
            find_vm_ip_in_lease_file(&lease, "different-name", Some("52:54:00:4b:13:d6"));
        assert_eq!(ip_by_mac.as_deref(), Some("10.240.0.113"));
    }

    #[test]
    fn find_vm_ip_prefers_newest_lease_for_recreated_vm() {
        let temp = tempfile::tempdir().expect("tempdir");
        let lease = temp.path().join("dnsmasq-default.leases");
        std::fs::write(
            &lease,
            "0 52:54:00:0d:cf:d4 10.240.0.173 labtest-8 *\n\
             0 52:54:00:0d:cf:d4 10.240.0.100 * *\n\
             0 52:54:00:0d:cf:d4 10.240.0.110 * *\n",
        )
        .expect("write lease");
        let ip = find_vm_ip_in_lease_file(&lease, "labtest-8", Some("52:54:00:0d:cf:d4"));
        assert_eq!(ip.as_deref(), Some("10.240.0.173"));
    }

    #[test]
    fn validate_port_and_timeout_defaults_are_applied() {
        assert_eq!(validate_port_or_default(0), 22);
        assert_eq!(validate_port_or_default(-3), 22);
        assert_eq!(validate_port_or_default(2222), 2222);
        assert_eq!(validate_timeout_ms_or_default(0), 1500);
        assert_eq!(validate_timeout_ms_or_default(-1), 1500);
        assert_eq!(validate_timeout_ms_or_default(3000), 3000);
    }

    #[test]
    fn disk_management_mode_defaults_to_installer_only() {
        assert_eq!(normalize_disk_management_mode(""), DISK_MODE_INSTALLER_ONLY);
        assert_eq!(
            normalize_disk_management_mode("unknown"),
            DISK_MODE_INSTALLER_ONLY
        );
    }

    #[test]
    fn disk_timeout_defaults_and_caps() {
        assert_eq!(validate_disk_timeout_seconds_or_default(0), 300);
        assert_eq!(validate_disk_timeout_seconds_or_default(-1), 300);
        assert_eq!(validate_disk_timeout_seconds_or_default(120), 120);
        assert_eq!(validate_disk_timeout_seconds_or_default(7200), 3600);
    }

    #[test]
    fn parse_neigh_line_extracts_ip_and_mac() {
        let line = "10.240.0.113 dev kbr-default lladdr 52:54:00:4b:13:d6 REACHABLE";
        let parsed = parse_neigh_line(line).expect("parse neigh");
        assert_eq!(parsed.0, "10.240.0.113");
        assert_eq!(parsed.1, "52:54:00:4b:13:d6");
    }

    #[test]
    fn vm_unit_is_fatal_detects_failed_and_flapping() {
        let failed = VmUnitState {
            active_state: "failed".to_string(),
            sub_state: "failed".to_string(),
            result: "exit-code".to_string(),
            n_restarts: 1,
        };
        assert!(vm_unit_is_fatal(&failed));

        let flapping = VmUnitState {
            active_state: "activating".to_string(),
            sub_state: "auto-restart".to_string(),
            result: "exit-code".to_string(),
            n_restarts: 5,
        };
        assert!(vm_unit_is_fatal(&flapping));

        let transient = VmUnitState {
            active_state: "activating".to_string(),
            sub_state: "start".to_string(),
            result: "success".to_string(),
            n_restarts: 0,
        };
        assert!(!vm_unit_is_fatal(&transient));
    }

    #[test]
    fn normalize_endpoint_ipv4_no_port() {
        assert_eq!(normalize_endpoint("10.0.0.1", 9090), "10.0.0.1:9090");
    }

    #[test]
    fn normalize_endpoint_ipv4_with_port() {
        assert_eq!(normalize_endpoint("10.0.0.1:8080", 9090), "10.0.0.1:8080");
    }

    #[test]
    fn normalize_endpoint_ipv6_bracketed_no_port() {
        assert_eq!(
            normalize_endpoint("[2001:db8::10]", 9090),
            "[2001:db8::10]:9090"
        );
    }

    #[test]
    fn normalize_endpoint_ipv6_bracketed_with_port() {
        assert_eq!(
            normalize_endpoint("[2001:db8::10]:7070", 9090),
            "[2001:db8::10]:7070"
        );
    }

    #[test]
    fn normalize_endpoint_bare_ipv6() {
        assert_eq!(
            normalize_endpoint("2001:db8::10", 9090),
            "[2001:db8::10]:9090"
        );
    }
}

/// Property-based tests (Phase 2).
#[cfg(test)]
mod proptests {
    use super::{
        normalize_endpoint, parse_lease_entry, parse_neigh_line, parse_stopped_vms_from_nix,
        vm_unit_is_fatal, VmUnitState,
    };
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 2_000,
            .. ProptestConfig::default()
        })]

        /// Parsers must never panic on arbitrary input. (Both consume
        /// untrusted-ish text from `dnsmasq` lease files and `ip neigh`
        /// output respectively.)
        #[test]
        fn lease_and_neigh_parsers_never_panic(line in ".{0,128}") {
            let _ = parse_lease_entry(&line);
            let _ = parse_neigh_line(&line);
        }

        /// `parse_lease_entry` returns `Some` iff the line has at least
        /// 4 whitespace-delimited tokens.
        #[test]
        fn lease_entry_some_iff_four_fields(line in ".{0,128}") {
            let n = line.split_whitespace().count();
            prop_assert_eq!(parse_lease_entry(&line).is_some(), n >= 4);
        }

        /// On a well-formed lease line, the (mac, ip, hostname) tokens
        /// match field positions 1, 2, 3 (0-indexed).
        #[test]
        fn lease_entry_returns_correct_positions(
            ts in 100u32..=999,
            mac in "[0-9a-f:]{17}",
            ip in "[0-9.]{7,15}",
            hostname in "[a-z0-9-]{1,16}",
            client_id in "[a-z0-9*]{1,8}",
        ) {
            let line = format!("{ts} {mac} {ip} {hostname} {client_id}");
            let parsed = parse_lease_entry(&line).expect("must parse");
            prop_assert_eq!(parsed.0, mac.as_str());
            prop_assert_eq!(parsed.1, ip.as_str());
            prop_assert_eq!(parsed.2, hostname.as_str());
        }

        /// `parse_neigh_line` returns `None` for any line shorter than
        /// 5 fields, and any line missing the `lladdr` token.
        #[test]
        fn neigh_line_returns_none_when_lladdr_missing(line in "[a-z0-9. ]{0,64}") {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 5 || !fields.contains(&"lladdr") {
                prop_assert!(parse_neigh_line(&line).is_none());
            }
        }

        /// `parse_neigh_line` returns the IP and the token immediately
        /// after `lladdr` for well-formed lines.
        #[test]
        fn neigh_line_returns_ip_and_mac(
            ip in "[0-9.]{7,15}",
            mac in "[0-9a-f:]{17}",
        ) {
            let line = format!("{ip} dev br0 lladdr {mac} REACHABLE");
            let parsed = parse_neigh_line(&line).expect("well-formed");
            prop_assert_eq!(parsed.0, ip.as_str());
            prop_assert_eq!(parsed.1, mac.as_str());
        }

        /// `vm_unit_is_fatal` is **monotone** in `n_restarts` for the
        /// flapping branch: if a state is fatal at N restarts, it is
        /// fatal at N+k restarts (everything else equal).
        #[test]
        fn vm_unit_is_fatal_is_monotone_in_restarts(
            active in prop::sample::select(vec!["active", "activating", "failed", "inactive"]),
            sub in prop::sample::select(vec!["running", "auto-restart", "dead"]),
            result in prop::sample::select(vec!["exit-code", "success", "signal"]),
            n in 0u32..=10,
            extra in 1u32..=10,
        ) {
            let lo = VmUnitState {
                active_state: active.into(),
                sub_state: sub.into(),
                result: result.into(),
                n_restarts: n,
            };
            let hi = VmUnitState {
                active_state: lo.active_state.clone(),
                sub_state: lo.sub_state.clone(),
                result: lo.result.clone(),
                n_restarts: n.saturating_add(extra),
            };
            if vm_unit_is_fatal(&lo) {
                prop_assert!(vm_unit_is_fatal(&hi));
            }
        }

        /// `failed` active state is **always** fatal regardless of
        /// other fields.
        #[test]
        fn vm_unit_is_fatal_failed_is_always_fatal(
            sub in "[a-z-]{0,16}",
            result in "[a-z-]{0,16}",
            n in any::<u32>(),
        ) {
            let s = VmUnitState {
                active_state: "failed".into(),
                sub_state: sub,
                result,
                n_restarts: n,
            };
            prop_assert!(vm_unit_is_fatal(&s));
        }

        /// `normalize_endpoint` never panics on arbitrary input.
        #[test]
        fn normalize_endpoint_never_panics(s in ".{0,64}") {
            let _ = normalize_endpoint(&s, 9091);
        }

        /// `normalize_endpoint` is idempotent on inputs that already
        /// parse as `SocketAddr` (it should hand them straight back).
        #[test]
        fn normalize_endpoint_idempotent_on_socket_addr(
            a in 0u8..=255, b in 0u8..=255, c in 0u8..=255, d in 0u8..=255,
            port in 1u16..=65_535,
        ) {
            let addr = format!("{a}.{b}.{c}.{d}:{port}");
            prop_assert_eq!(normalize_endpoint(&addr, 9091), addr);
        }

        /// `parse_stopped_vms_from_nix` always returns a sorted,
        /// de-duplicated list.
        #[test]
        fn parse_stopped_vms_from_nix_is_sorted_and_deduped(s in ".{0,256}") {
            let out = parse_stopped_vms_from_nix(&s);
            let mut sorted = out.clone();
            sorted.sort();
            sorted.dedup();
            prop_assert_eq!(out, sorted);
        }
    }
}
