#![allow(
    dead_code,
    clippy::too_many_arguments,
    clippy::enum_variant_names,
    clippy::result_large_err
)]

mod apply_summary;
mod client;
mod commands;
mod config;
mod features;
mod output;
mod path_safety;
mod pki;

pub mod api_proto {
    #![allow(clippy::result_large_err, clippy::double_must_use)]
    tonic::include_proto!("kcore.api");
}

use std::path::PathBuf;
use std::process;

use clap::{Parser, Subcommand, ValueEnum};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn install_crypto_provider() {
    #[cfg(target_os = "macos")]
    let mut provider = rustls::crypto::ring::default_provider();
    #[cfg(not(target_os = "macos"))]
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();

    provider.cipher_suites.retain(|suite| {
        matches!(
            suite.suite(),
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
                | rustls::CipherSuite::TLS13_AES_128_GCM_SHA256
                | rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
                | rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
                | rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384
                | rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
        )
    });

    provider.kx_groups.retain(|group| {
        matches!(
            group.name(),
            rustls::NamedGroup::secp256r1 | rustls::NamedGroup::secp384r1
        )
    });

    provider
        .install_default()
        .expect("failed to install crypto provider");
}

#[derive(Parser)]
#[command(name = "kctl", version = VERSION, about = "kcore CLI")]
struct Cli {
    /// Path to config file
    #[arg(short = 'c', long, global = true)]
    config: Option<PathBuf>,

    /// Controller address (host:port), repeatable for fallback order
    #[arg(short = 's', long, global = true)]
    controller: Vec<String>,

    /// Skip TLS (connect over plain HTTP)
    #[arg(short = 'k', long, global = true)]
    insecure: bool,

    /// TLS server name (SNI + certificate verification) when the controller address is an IP or the
    /// server certificate does not match the connection host. Overrides `tls-server-name` in config.
    #[arg(long = "tls-server-name", global = true)]
    tls_server_name: Option<String>,

    /// Use per-operator client certificate `~/.kcore/operators/<OPERATOR>/operator.{crt,key}` (overrides `operator:` in config context).
    #[arg(long = "as", global = true, value_name = "OPERATOR")]
    operator_as: Option<String>,

    /// Node address for direct node commands (host:port)
    #[arg(long, global = true)]
    node: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Create a resource
    Create {
        #[command(subcommand)]
        resource: CreateResource,
    },
    /// Write node certs from a local cluster CA. Does not contact a controller.
    #[command(name = "write-node-pki")]
    WriteNodePki {
        /// Directory from `kctl create cluster` (ca.crt, ca.key, sub-ca material)
        #[arg(long)]
        certs_dir: PathBuf,
        /// Host placed in the certificate CN and SAN
        #[arg(long)]
        host: String,
        /// Directory that receives ca.crt, node.crt, node.key, and controller material
        #[arg(long)]
        out: PathBuf,
        /// Also write controller and sub-CA files for a co-located controller
        #[arg(long)]
        run_controller: bool,
    },
    /// Delete a resource
    Delete {
        #[command(subcommand)]
        resource: DeleteResource,
    },
    /// Ingress gateway: plan a configuration, tune the WAF
    Ingress {
        #[command(subcommand)]
        action: IngressAction,
    },
    /// Mail server: plan a configuration, set the admin secret
    Mail {
        #[command(subcommand)]
        action: MailAction,
    },
    /// Start a resource
    Start {
        #[command(subcommand)]
        resource: StartResource,
    },
    /// Stop a resource
    Stop {
        #[command(subcommand)]
        resource: StopResource,
    },
    /// Attach a resource (e.g. volume to a stopped VM)
    Attach {
        #[command(subcommand)]
        resource: AttachResource,
    },
    /// Detach a resource (e.g. data volume from a stopped VM)
    Detach {
        #[command(subcommand)]
        resource: DetachResource,
    },
    /// Cancel a long-running operation (when phase allows)
    Cancel {
        #[command(subcommand)]
        resource: CancelOpResource,
    },
    /// Set desired resource state (declarative)
    Set {
        #[command(subcommand)]
        resource: SetResource,
    },
    /// Update a resource
    Update {
        #[command(subcommand)]
        resource: UpdateResource,
    },
    /// Set labels on a resource
    Label {
        #[command(subcommand)]
        resource: LabelResource,
    },
    /// Restore a volume from a snapshot (in-place rollback; VM must be stopped)
    Restore {
        #[command(subcommand)]
        resource: RestoreResource,
    },
    /// Flatten a cloned volume (break parent snapshot dependency)
    Flatten {
        #[command(subcommand)]
        resource: FlattenResource,
    },
    /// Grow or shrink a Ceph, LVM, or ZFS volume
    Resize {
        #[command(subcommand)]
        resource: ResizeResource,
    },
    /// Convert storage backends (`kctl convert volume|vm`)
    Convert {
        #[command(subcommand)]
        resource: ConvertResource,
    },
    /// Format an LVM or ZFS volume as ext4 or xfs
    Format {
        #[command(subcommand)]
        resource: FormatResource,
    },
    /// Mount an LVM or ZFS volume on its node
    Mount {
        #[command(subcommand)]
        resource: MountResource,
    },
    /// Unmount an LVM or ZFS volume
    Unmount {
        #[command(subcommand)]
        resource: UnmountResource,
    },
    /// Format LUKS on an existing plain RBD volume (data-destructive)
    Encrypt {
        #[command(subcommand)]
        resource: EncryptResource,
    },
    /// Copy a Ceph volume onto another CephCluster (`kctl volume copy`)
    Volume {
        #[command(subcommand)]
        action: VolumeAction,
    },
    /// Get or list resources
    Get {
        #[command(subcommand)]
        resource: GetResource,
    },
    /// Describe a resource with full details
    Describe {
        #[command(subcommand)]
        resource: DescribeResource,
    },
    /// Fetch logs for a resource
    Logs {
        #[command(subcommand)]
        resource: LogsResource,
    },
    /// Cluster PKI and shared secrets
    Cluster {
        #[command(subcommand)]
        action: ClusterCmd,
    },
    /// List GPUs on this machine or across the cluster
    Gpu {
        #[command(subcommand)]
        action: GpuAction,
    },
    /// List PCI devices that can be attached to a VM
    Pci {
        #[command(subcommand)]
        action: PciAction,
    },
    /// Node administration commands
    Node {
        #[command(subcommand)]
        action: NodeAction,
    },
    /// Install a booted kcore Vault image.
    ///
    /// The live image listens on port 9091 without TLS, like the hypervisor
    /// installer. Pass `-k` and `--node`.
    ///
    /// Example: kctl --node 192.168.40.120 -k vault install --os-disk /dev/nvme0n1 --data-disk /dev/sda
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },
    /// Kubernetes cluster management
    Kubernetes {
        #[command(subcommand)]
        action: KubernetesAction,
    },
    /// Slurm cluster management
    Slurm {
        #[command(subcommand)]
        action: SlurmAction,
    },
    /// PostgreSQL cluster (Patroni primary with streaming standbys) management
    #[command(name = "pg-cluster", alias = "postgresql-cluster")]
    PgCluster {
        #[command(subcommand)]
        action: PgClusterAction,
    },
    /// Ceph cluster lifecycle (`finalize-osd-release`, key/dmcrypt rotation)
    Ceph {
        #[command(subcommand)]
        action: CephAction,
    },
    /// Pull a resource
    Pull {
        #[command(subcommand)]
        resource: PullResource,
    },
    /// Manage SSH keys
    SshKey {
        #[command(subcommand)]
        action: SshKeyAction,
    },
    /// Manage RBAC operators (per-operator client certificates)
    Operator {
        #[command(subcommand)]
        action: OperatorAction,
    },
    /// Write a consistent SQLite snapshot of the controller database
    Backup {
        /// File to write
        #[arg(short = 'o', long)]
        output: PathBuf,
    },
    /// Export a volume snapshot to a sparse raw file
    Export {
        #[command(subcommand)]
        resource: ExportResource,
    },
    /// Import a sparse raw file into a new (or existing) volume
    Import {
        #[command(subcommand)]
        resource: ImportResource,
    },
    /// Drain a node (migrate all VMs to other nodes)
    Drain {
        #[command(subcommand)]
        resource: DrainResource,
    },
    /// Migrate a VM. GPU VMs move cold onto a free or named GPU.
    Migrate {
        #[command(subcommand)]
        resource: MigrateResource,
    },
    /// Rotate certificates
    Rotate {
        #[command(subcommand)]
        resource: RotateResource,
    },
    /// Revoke a certificate (adds it to the cluster CRL and OCSP responder)
    Revoke {
        #[command(subcommand)]
        resource: RevokeResource,
    },
    /// Apply a typed resource manifest
    Apply {
        /// Path to the NixOS configuration file
        #[arg(short = 'f', long = "filename")]
        file: String,
        /// Print the config without applying
        #[arg(long)]
        dry_run: bool,
    },
    /// Show a controller-side pre-flight diff/safety report for a manifest.
    /// Currently supports `kind: DiskLayout` manifests (`spec.diskLayout` YAML,
    /// or `layoutNix` / `layoutNixFile`); other kinds will be added as their
    /// classifiers land.
    Diff {
        /// Path to the manifest file
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
    /// Show version
    Version {
        /// Also query the controller GetApiInfo
        #[arg(long)]
        server: bool,
    },
    /// Print controller API features, deprecations, and kinds
    #[command(name = "api-info")]
    ApiInfo,
    /// Attach to a VM serial console (Ctrl-] to detach)
    Console {
        /// VM name or id
        name: String,
    },
    /// Unified workload operations via controller API
    Workload {
        #[command(subcommand)]
        action: WorkloadAction,
    },
    /// Manage security groups
    #[command(name = "security-group", alias = "sg")]
    SecurityGroup {
        #[command(subcommand)]
        action: SecurityGroupAction,
    },
}

#[derive(Subcommand)]
enum NodeLvmAction {
    /// Create a logical volume in the node's volume group
    Create {
        /// Volume id. Used as the LV name when --lv-name is omitted, with the kcore- prefix.
        #[arg(long)]
        id: String,
        /// Size in bytes
        #[arg(long)]
        size_bytes: i64,
        /// Logical volume name without the VM prefix
        #[arg(long)]
        lv_name: Option<String>,
    },
    /// Grow or shrink a logical volume. Shrink needs --allow-shrink and an unmounted ext4 filesystem.
    Resize {
        /// Device path, /dev/<vg>/<lv>
        #[arg(long)]
        device: String,
        /// New size in bytes, a multiple of 1 MiB
        #[arg(long)]
        size_bytes: i64,
        /// Allow the volume to become smaller
        #[arg(long)]
        allow_shrink: bool,
    },
    /// Format a logical volume as ext4 or xfs
    Format {
        /// Device path, /dev/<vg>/<lv>
        #[arg(long)]
        device: String,
        /// ext4 or xfs
        #[arg(long)]
        fs: String,
        /// Replace an existing filesystem
        #[arg(long)]
        force: bool,
    },
    /// Mount a logical volume under /var/lib/kcore or /mnt/kcore
    Mount {
        /// Device path, /dev/<vg>/<lv>
        #[arg(long)]
        device: String,
        /// Mount point
        #[arg(long)]
        path: String,
        /// ext4 or xfs. Empty uses the filesystem already on the volume.
        #[arg(long)]
        fs: Option<String>,
        /// Install a systemd mount unit so the volume returns after reboot
        #[arg(long)]
        persistent: bool,
    },
    /// Unmount a logical volume
    Unmount {
        /// Mount point
        #[arg(long)]
        path: String,
        /// Also remove the systemd mount unit
        #[arg(long)]
        persistent: bool,
    },
}

#[derive(Subcommand)]
enum NodeZfsAction {
    /// Create a zvol in the node's pool
    Create {
        /// Volume id. Used as the zvol name when --dataset is omitted, with the kcore- prefix.
        #[arg(long)]
        id: String,
        /// Size in bytes
        #[arg(long)]
        size_bytes: i64,
        /// Zvol name without the VM prefix
        #[arg(long)]
        dataset: Option<String>,
    },
    /// Grow or shrink a zvol. Shrink needs --allow-shrink and an unmounted ext4 filesystem.
    Resize {
        /// Device path, /dev/zvol/<pool>/<name>
        #[arg(long)]
        device: String,
        /// New size in bytes, a multiple of 1 MiB
        #[arg(long)]
        size_bytes: i64,
        /// Allow the volume to become smaller
        #[arg(long)]
        allow_shrink: bool,
    },
    /// Format a zvol as ext4 or xfs
    Format {
        /// Device path, /dev/zvol/<pool>/<name>
        #[arg(long)]
        device: String,
        /// ext4 or xfs
        #[arg(long)]
        fs: String,
        /// Replace an existing filesystem
        #[arg(long)]
        force: bool,
    },
    /// Mount a zvol under /var/lib/kcore or /mnt/kcore
    Mount {
        /// Device path, /dev/zvol/<pool>/<name>
        #[arg(long)]
        device: String,
        /// Mount point
        #[arg(long)]
        path: String,
        /// ext4 or xfs. Empty uses the filesystem already on the volume.
        #[arg(long)]
        fs: Option<String>,
        /// Install a systemd mount unit so the volume returns after reboot
        #[arg(long)]
        persistent: bool,
    },
    /// Unmount a zvol
    Unmount {
        /// Mount point
        #[arg(long)]
        path: String,
        /// Also remove the systemd mount unit
        #[arg(long)]
        persistent: bool,
    },
}

#[derive(Subcommand)]
enum UpdateClusterCmd {
    /// Dry-run: resolve nodes and compatibility (reads YAML manifest)
    Plan {
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
    /// Create or update a cluster update from YAML manifest
    Apply {
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
    /// Show one cluster update and per-node status
    Get { name: String },
    /// List cluster updates
    List,
    /// Approve a manual cluster update
    Approve { name: String },
    /// Cancel a cluster update
    Cancel { name: String },
    /// Request rollback on nodes (best-effort)
    Rollback { name: String },
    /// Boot a generation that was staged because the kernel or guest units changed.
    Reboot { name: String, node: String },
    /// End the canary's soak now, or accept a canary that had no verdict
    Promote { name: String },
}

#[derive(Subcommand)]
enum UpdateVersionCmd {
    /// Move every node to a release tag, upgrading or downgrading
    Set {
        /// Release tag, for example v0.7.0
        version: String,
        /// Repository the tag is resolved in (default github:kcorehypervisor/kcore)
        #[arg(long)]
        flake_ref: Option<String>,
        /// Update channel: community or enterprise. Empty uses enterprise when
        /// a subscription is stored, otherwise community.
        #[arg(long)]
        channel: Option<String>,
        /// Migrate guests off a node before it reboots into a new kernel
        #[arg(long)]
        drain_vms: bool,
        /// Resolve the tag and show which nodes would change
        #[arg(long)]
        dry_run: bool,
        /// How long the canary runs the release before the other nodes, for
        /// example 30m or 2h (default 24h for a new NixOS release, else 1h)
        #[arg(long)]
        soak: Option<String>,
        /// Node to update first as the canary (default: a node labelled
        /// kcore.io/update-canary, else the first node in rollout order)
        #[arg(long)]
        canary: Option<String>,
        /// Update every node one at a time with no canary
        #[arg(long)]
        no_canary: bool,
        /// Force every updated node to stage a boot and reboot
        #[arg(long)]
        reboot: bool,
    },
    /// Show the version set last and what each node runs
    Get,
}

#[derive(Subcommand)]
enum RotateResource {
    /// Rotate controller TLS certificate with a new address SAN
    Certs {
        /// New controller address (host:port) for the certificate SAN
        #[arg(long)]
        controller: String,
        /// Certificate directory (defaults to active context's cert dir)
        #[arg(long)]
        certs_dir: Option<PathBuf>,
    },
    /// Generate a new sub-CA and push it to the controller
    #[command(name = "sub-ca")]
    SubCa {
        /// Certificate directory (defaults to active context's cert dir)
        #[arg(long)]
        certs_dir: Option<PathBuf>,
    },
    /// Rotate node certificates via CSR (private keys stay on the nodes)
    #[command(name = "node-certs", alias = "node-cert")]
    NodeCerts {
        /// Node to rotate
        #[arg(long)]
        node: Option<String>,
        /// Rotate every approved node
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum RevokeResource {
    /// Revoke an issued certificate by serial, subject CN or node id
    #[command(name = "cert", alias = "certificate")]
    Cert {
        /// Serial number in hex (as shown by `kctl get certificates`)
        #[arg(long)]
        serial: Option<String>,
        /// Subject common name, e.g. kctl:alice
        #[arg(long)]
        subject: Option<String>,
        /// Node id whose active certificate should be revoked
        #[arg(long)]
        node: Option<String>,
        /// RFC 5280 reason: unspecified, key-compromise, ca-compromise,
        /// affiliation-changed, superseded, cessation-of-operation,
        /// certificate-hold, remove-from-crl, privilege-withdrawn,
        /// aa-compromise
        #[arg(long, default_value = "unspecified")]
        reason: String,
    },
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum CreateResource {
    /// Create or update an operator Nix fragment
    #[command(name = "nix-config", alias = "nixconfig")]
    NixConfig {
        /// Resource name and operator.d basename
        name: String,
        /// Nix module file
        #[arg(short = 'f', long = "file", visible_alias = "filename")]
        file: String,
        /// Target node ID (repeatable)
        #[arg(long = "node", required = true)]
        nodes: Vec<String>,
    },
    /// Create a virtual machine
    Vm {
        /// VM name (optional if using -f)
        name: Option<String>,
        /// Create from YAML manifest
        #[arg(short = 'f', long = "filename")]
        file: Option<String>,
        /// Number of CPU cores
        #[arg(long, default_value = "2")]
        cpu: i32,
        /// Memory size (e.g. 2G, 4096M)
        #[arg(long, default_value = "2G")]
        memory: String,
        /// VM boot image HTTPS URL
        #[arg(long)]
        image: Option<String>,
        /// Required SHA256 for --image URL
        #[arg(long = "image-sha256")]
        image_sha256: Option<String>,
        /// Node-local image path (alternative to --image URL mode)
        #[arg(long = "image-path")]
        image_path: Option<String>,
        /// Image format for --image-path mode (raw or qcow2)
        #[arg(long = "image-format")]
        image_format: Option<String>,
        /// Network name
        #[arg(long)]
        network: Option<String>,
        /// Additional NIC on another network. Repeat for each extra interface.
        #[arg(long = "extra-network")]
        extra_networks: Vec<String>,
        /// Target node (optional, controller picks if empty)
        #[arg(long = "target-node")]
        target_node: Option<String>,
        /// Wait until VM reaches running state
        #[arg(long)]
        wait: bool,
        /// Wait until VM is running and SSH port is reachable from node host
        #[arg(long = "wait-for-ssh")]
        wait_for_ssh: bool,
        /// Max wait time in seconds for --wait/--wait-for-ssh
        #[arg(long = "wait-timeout-seconds", default_value_t = 300)]
        wait_timeout_seconds: u64,
        /// SSH port to probe when using --wait-for-ssh
        #[arg(long = "ssh-port", default_value_t = 22)]
        ssh_port: i32,
        /// SSH TCP probe timeout (milliseconds) when using --wait-for-ssh
        #[arg(long = "ssh-probe-timeout-ms", default_value_t = 1500)]
        ssh_probe_timeout_ms: i32,
        /// SSH key names to inject (can specify multiple times)
        #[arg(long = "ssh-key")]
        ssh_keys: Vec<String>,
        /// SSH public key values to embed directly in generated cloud-init user-data
        #[arg(long = "ssh-public-key")]
        ssh_public_keys: Vec<String>,
        /// Path to cloud-init user-data YAML (overrides default/generated user-data)
        #[arg(long = "cloud-init-user-data-file")]
        cloud_init_user_data_file: Option<String>,
        /// VM login username for generated cloud-init user-data
        #[arg(long)]
        username: Option<String>,
        /// VM login password for generated cloud-init user-data (non-compliant unless --compliant=false)
        #[arg(long)]
        password: Option<String>,
        /// Compliance mode (default true). Set false to acknowledge non-compliant auth like password login.
        #[arg(long = "compliant", default_value_t = true, action = clap::ArgAction::Set)]
        compliant: bool,
        /// VM storage backend (filesystem, lvm, zfs). Can also be set in YAML manifest under spec.storageBackend.
        #[arg(long = "storage-backend", value_enum)]
        storage_backend: Option<StorageBackend>,
        /// VM storage size in bytes. Can also be set in YAML manifest under spec.storageSizeBytes.
        #[arg(long = "storage-size-bytes")]
        storage_size_bytes: Option<i64>,
        /// Target datacenter (optional; controller picks any DC if empty)
        #[arg(long = "dc")]
        target_dc: Option<String>,
        /// AI GPU to assign, by inventory name or family (repeatable). Requires --target-node.
        /// Example: --gpu radeon0. A family (`radeon`, `nvidia`, `intel`, `accel`) takes the first free one.
        #[arg(long = "gpu")]
        gpu: Vec<String>,
        /// vGPU slice (repeatable). Requires --target-node.
        /// Example: --vgpu A2-4C, --vgpu nvidia0/3=A2-4C, --vgpu intel-2vf, or --vgpu radeon-4vf.
        #[arg(long = "vgpu")]
        vgpu: Vec<String>,
        /// Ethernet NIC to assign, by inventory name or family (repeatable).
        /// Example: --nic nic0. Family `nic` takes the first free one.
        #[arg(long = "nic")]
        nic: Vec<String>,
        /// NVMe controller to assign, by inventory name or family (repeatable).
        /// Example: --nvme nvme0. Family `nvme` takes the first free one.
        #[arg(long = "nvme")]
        nvme: Vec<String>,
        /// Raw PCI address to pass through (repeatable). Every function in the IOMMU group.
        /// Example: --pci 0000:03:00.0 --pci 0000:03:00.1
        #[arg(long = "pci")]
        pci: Vec<String>,
        /// Required node label (key=value). Repeat to require every label.
        #[arg(long = "label")]
        node_labels: Vec<String>,
        /// VM label key=value. Repeat for more than one. Example: kcore-vault/restore=job
        #[arg(long = "vm-label")]
        vm_label: Vec<String>,
        /// Keep this VM off nodes that already host the same anti-affinity group
        #[arg(long = "anti-affinity")]
        anti_affinity: Option<String>,
        /// Restart order after a host failure: high, medium, or low
        #[arg(long = "restart-priority")]
        restart_priority: Option<String>,
        /// Node that keeps an asynchronous ZFS replica of this VM
        #[arg(long = "replica-node")]
        replica_node: Option<String>,
        /// Seconds between ZFS replica sends
        #[arg(long = "replica-interval")]
        replica_interval_secs: Option<i32>,
        /// Guest heartbeat policy: off or restart
        #[arg(long = "vm-monitoring")]
        vm_monitoring: Option<String>,
        /// Seconds a guest heartbeat may be stale before a restart
        #[arg(long = "vm-monitoring-secs")]
        vm_monitoring_secs: Option<i32>,
        /// Create even when the cluster cannot tolerate another host failure
        #[arg(long = "ignore-admission-control", default_value_t = false)]
        ignore_admission_control: bool,
    },
    /// Create a container on a node
    Container {
        /// Container name
        name: String,
        /// OCI image reference (e.g. nginx:alpine)
        #[arg(long)]
        image: String,
        /// Runtime network name (optional)
        #[arg(long)]
        network: Option<String>,
        /// Port mapping (repeatable), e.g. 8080:80
        #[arg(long = "port")]
        ports: Vec<String>,
        /// Env var (repeatable), e.g. KEY=VALUE
        #[arg(long = "env")]
        env: Vec<String>,
        /// Command arguments appended after image
        #[arg(long = "cmd")]
        cmd: Vec<String>,
    },
    /// Create a network on a node (declarative)
    Network {
        /// Network name
        name: String,
        /// External IP used as NAT source for this network
        #[arg(long = "external-ip")]
        external_ip: String,
        /// Gateway IP assigned to the bridge
        #[arg(long = "gateway-ip")]
        gateway_ip: String,
        /// Internal netmask (default: 255.255.255.0)
        #[arg(long = "internal-netmask", default_value = "255.255.255.0")]
        internal_netmask: String,
        /// Target node (optional, controller picks if empty)
        #[arg(long = "target-node")]
        target_node: Option<String>,
        /// 802.1Q VLAN tag (0 = no VLAN)
        #[arg(long = "vlan-id", default_value_t = 0)]
        vlan_id: i32,
        /// Network type: nat, bridge, or vxlan (default: nat)
        #[arg(long = "type", default_value = "nat")]
        network_type: String,
        /// Disable outbound NAT (for vxlan networks; makes overlay fully isolated)
        #[arg(long = "no-outbound-nat")]
        no_outbound_nat: bool,
        /// Optional IPv6 /64. The gateway must be the first address of this prefix.
        #[arg(long = "ipv6-prefix")]
        ipv6_prefix: Option<String>,
        /// IPv6 gateway on the bridge (prefix::1)
        #[arg(long = "ipv6-gateway")]
        ipv6_gateway: Option<String>,
        /// Drop VM-to-VM traffic on this bridge except security-group allows, the gateway, and DHCP
        #[arg(long = "east-west-firewall")]
        east_west_firewall: bool,
    },
    /// Create a volume. Ceph by default; lvm and zfs need --node.
    Volume {
        /// Volume name
        name: String,
        /// Size in bytes
        #[arg(long = "size-bytes", default_value_t = 0)]
        size_bytes: i64,
        /// ceph, lvm, or zfs
        #[arg(long, default_value = "ceph")]
        storage_class: String,
        /// Node id. Required for lvm and zfs.
        #[arg(long)]
        node: Option<String>,
        /// Logical volume or zvol name. Empty keeps the kcore- prefix.
        #[arg(long)]
        volume_name: Option<String>,
        /// Optional VM id or name to attach immediately (Ceph only; VM must be stopped)
        #[arg(long)]
        vm: Option<String>,
        /// Clone from an existing volume snapshot (Ceph only)
        #[arg(long = "from-snapshot")]
        from_snapshot: Option<String>,
        /// Host-side LUKS over RBD (E2); DEK wrapped by cluster master key
        #[arg(long)]
        encrypt: bool,
        /// CephCluster name when more than one cluster exists. Empty picks a healthy one.
        #[arg(long = "ceph-cluster")]
        ceph_cluster: Option<String>,
    },
    /// Create a crash-consistent snapshot of a volume
    VolumeSnapshot {
        /// Volume id or name
        volume: String,
        /// Snapshot name (optional; auto-generated if empty)
        #[arg(long)]
        name: Option<String>,
    },
    /// Create a SnapshotPolicy (scheduled crash-consistent snaps + retention)
    SnapshotPolicy {
        name: String,
        /// Select volumes by VM id or name
        #[arg(long)]
        vm: Option<String>,
        /// Select a single volume by id or name
        #[arg(long)]
        volume: Option<String>,
        /// `@hourly`, `@daily`, or `every:<seconds>`
        #[arg(long, default_value = "@daily")]
        schedule: String,
        /// Number of snapshots to retain per volume
        #[arg(long, default_value_t = 7)]
        keep: i32,
        /// Disable the policy on create/update
        #[arg(long)]
        disabled: bool,
    },
    /// Create a SharedFilesystem (CephFS) from a YAML manifest
    #[command(name = "shared-filesystem", alias = "sharedfilesystem")]
    SharedFilesystem {
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
    /// Create an ObjectStore (RGW) from a YAML manifest
    #[command(name = "object-store", alias = "objectstore")]
    ObjectStore {
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
    /// Create an RGW user on an ObjectStore. The secret key is shown once.
    #[command(name = "object-user", alias = "objectuser")]
    ObjectUser {
        /// User name (optional when using -f)
        name: Option<String>,
        /// ObjectStore the user belongs to
        #[arg(long)]
        store: Option<String>,
        /// Create from a YAML manifest (kind: ObjectUser)
        #[arg(short = 'f', long = "filename")]
        file: Option<String>,
    },
    /// Create one PostgreSQL database from the NixOS postgresql package
    #[command(alias = "postgres")]
    Postgresql {
        /// Instance name (optional when using -f)
        name: Option<String>,
        /// Create from a Postgresql YAML manifest
        #[arg(short = 'f', long = "filename")]
        file: Option<String>,
        /// Database name. Defaults to the instance name.
        #[arg(long)]
        database: Option<String>,
        /// nixpkgs attribute: postgresql, postgresql_14, postgresql_15, postgresql_16, postgresql_17
        #[arg(long, default_value = "postgresql")]
        package: String,
        /// TCP port recorded for the service. Clients still use the local Unix socket in v1.
        #[arg(long, default_value_t = 5432)]
        port: i32,
        /// Target node (optional, controller picks a free ready node)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Create cluster PKI and local context for mTLS
    Cluster {
        /// Controller address (host:port)
        #[arg(long)]
        controller: String,
        /// Optional cert output directory
        #[arg(long)]
        certs_dir: Option<PathBuf>,
        /// Context name to write in config
        #[arg(long, default_value = "default")]
        context: String,
        /// Overwrite existing certificate files
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum IngressAction {
    /// Validate documents against the cluster and show what would be loaded
    Plan {
        /// IngressGateway, IngressRoute or WafPolicy manifest (repeatable)
        #[arg(short = 'f', long = "filename", required = true)]
        files: Vec<String>,
        /// Gateway to render; defaults to the one the documents name
        #[arg(long)]
        gateway: Option<String>,
        /// Also print the rendered Caddy JSON
        #[arg(long)]
        show_config: bool,
    },
    /// WAF tuning
    Waf {
        #[command(subcommand)]
        action: IngressWafAction,
    },
    /// Secrets the gateway reads from disk
    Secret {
        #[command(subcommand)]
        action: IngressSecretAction,
    },
}

#[derive(Subcommand)]
enum IngressSecretAction {
    /// Write the DNS-01 credentials file (dns.env) on every gateway node
    Set {
        #[arg(long)]
        gateway: String,
        /// File name; only dns.env exists today
        #[arg(long, default_value = "dns.env")]
        name: String,
        /// Read the content from this file, or `-` for stdin
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
}

#[derive(Subcommand)]
enum MailAction {
    /// Validate a MailServer manifest against the cluster
    Plan {
        /// MailServer manifest
        #[arg(short = 'f', long = "filename", required = true)]
        file: String,
    },
    /// Write the Stalwart admin secret on the mail server's node
    Secret {
        #[command(subcommand)]
        action: MailSecretAction,
    },
}

#[derive(Subcommand)]
enum MailSecretAction {
    /// Write /etc/kcore/mail/admin-secret on the MailServer's node
    Set {
        #[arg(long)]
        name: String,
        /// Read the content from this file, or `-` for stdin
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
}

#[derive(Subcommand)]
enum IngressWafAction {
    /// Set a route's WAF mode: detect, block or off
    #[command(name = "set-mode")]
    SetMode {
        #[arg(long)]
        route: String,
        /// detect | block | off
        mode: String,
    },
    /// Print exclusions that would have cleared recent detections, as YAML
    Suggest {
        #[arg(long)]
        route: String,
        /// Look-back window, for example 24h or 7d
        #[arg(long, default_value = "24h")]
        since: String,
        /// Ignore rule/path pairs seen fewer times than this
        #[arg(long, default_value_t = 3)]
        min_events: usize,
    },
}

#[derive(Subcommand)]
enum DeleteResource {
    /// Delete a NixConfig
    #[command(name = "nix-config", alias = "nixconfig")]
    NixConfig { name: String },
    /// Delete an IngressGateway
    #[command(name = "ingress-gateway", alias = "ingressgateway")]
    IngressGateway { name: String },
    /// Delete an IngressRoute
    #[command(name = "ingress-route", alias = "ingressroute")]
    IngressRoute { name: String },
    /// Delete a WafPolicy
    #[command(name = "waf-policy", alias = "wafpolicy")]
    WafPolicy { name: String },
    /// Delete a MailServer
    #[command(name = "mail-server", alias = "mailserver")]
    MailServer { name: String },
    /// Delete a virtual machine
    Vm {
        /// VM ID or name
        vm_id: String,
        /// Target node (optional)
        #[arg(long = "target-node")]
        target_node: Option<String>,
        /// Also delete Ceph data volumes belonging to the VM
        #[arg(long = "delete-data-volumes")]
        delete_data_volumes: bool,
    },
    /// Delete a detached data volume
    Volume { name: String },
    /// Delete a volume snapshot
    VolumeSnapshot { name: String },
    /// Delete a SnapshotPolicy
    SnapshotPolicy { name: String },
    /// Delete a network
    Network {
        /// Network name
        name: String,
        /// Target node (optional; required if network exists on multiple nodes)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Delete a PostgreSQL database from the node config
    #[command(alias = "postgres")]
    Postgresql {
        /// Instance name
        name: String,
    },
    /// Delete a SlurmCluster
    #[command(
        name = "slurm-cluster",
        alias = "slurmcluster",
        alias = "slurm-clusters",
        alias = "slurmclusters"
    )]
    SlurmCluster {
        /// Cluster name
        name: String,
        /// Drop rows even when members are unreachable
        #[arg(long)]
        force: bool,
    },
    /// Delete an image from a node
    Image {
        /// Image name
        name: String,
        /// Force deletion
        #[arg(long)]
        force: bool,
    },
    /// Delete a container
    Container {
        /// Container name
        name: String,
        /// Also delete volumes owned by this container
        #[arg(long = "delete-volumes")]
        delete_volumes: bool,
    },
    /// Delete a DiskLayout (controller-side; does not touch the node)
    #[command(name = "disk-layout", alias = "disklayout")]
    DiskLayout {
        /// DiskLayout name
        name: String,
    },
    /// Delete a CephCluster. Stops mons and OSDs on members first.
    /// `--force` deletes the record when a member cannot be reached.
    #[command(name = "ceph-cluster", alias = "cephcluster")]
    CephCluster {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Delete a SharedFilesystem (CephFS) resource
    #[command(name = "shared-filesystem", alias = "sharedfilesystem")]
    SharedFilesystem { name: String },
    /// Delete an ObjectStore (RGW) resource
    #[command(name = "object-store", alias = "objectstore")]
    ObjectStore { name: String },
    /// Delete an RGW user from an ObjectStore
    #[command(name = "object-user", alias = "objectuser")]
    ObjectUser {
        name: String,
        /// ObjectStore the user belongs to
        #[arg(long)]
        store: String,
    },
}

#[derive(Subcommand)]
enum StartResource {
    /// Request desired running state for a virtual machine (declarative apply)
    Vm {
        /// VM ID or name
        vm_id: String,
        /// Target node (optional)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Start a container on a node
    Container {
        /// Container name
        name: String,
    },
}

#[derive(Subcommand)]
enum StopResource {
    /// Request desired stopped state for a virtual machine (declarative apply)
    Vm {
        /// VM ID or name
        vm_id: String,
        /// Target node (optional)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Stop a container on a node
    Container {
        /// Container name
        name: String,
    },
}

#[derive(Subcommand)]
enum AttachResource {
    /// Attach a detached data volume to a stopped Ceph VM
    Volume {
        name: String,
        #[arg(long)]
        vm: String,
    },
    /// Share a SharedFilesystem into a stopped VM as virtio-fs
    SharedFilesystem {
        name: String,
        #[arg(long)]
        vm: String,
        #[arg(long)]
        filesystem: String,
        /// Guest mount tag. Defaults to the filesystem name.
        #[arg(long)]
        tag: Option<String>,
        /// Host directory to share. Defaults to /var/lib/kcore/virtiofs/<vm>/<tag>.
        #[arg(long)]
        source_path: Option<String>,
    },
}

#[derive(Subcommand)]
enum DetachResource {
    /// Detach a data volume from its VM (VM must be stopped)
    Volume { name: String },
}

#[derive(Subcommand)]
enum CancelOpResource {
    /// Cancel a VM operation (only while still Preparing for live migrate)
    Operation { id: String },
}

#[derive(Subcommand)]
enum RestoreResource {
    Volume {
        name: String,
        #[arg(long)]
        snapshot: String,
    },
    /// Replace the controller database from a snapshot taken by `kctl backup`
    Controller {
        /// Snapshot file
        #[arg(short = 'f', long)]
        file: PathBuf,
        /// Required. Restore overwrites the live controller database.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
enum FlattenResource {
    Volume { name: String },
}

#[derive(Subcommand)]
enum ConvertResource {
    /// Move a detached, unmounted LVM or ZFS volume onto Ceph and remove the
    /// old backing volume. The volume keeps its name and filesystem.
    Volume {
        name: String,
        /// Target storage class. Only ceph is supported.
        #[arg(long)]
        to: String,
        /// CephCluster to create the image on (default: any healthy member)
        #[arg(long = "ceph-cluster")]
        ceph_cluster: Option<String>,
    },
    /// Copy a stopped LVM or ZFS VM's root disk onto Ceph and switch the guest.
    /// The local disk is left on the node.
    Vm {
        /// VM id or name
        vm: String,
        /// Target backend (only ceph)
        #[arg(long)]
        to: String,
        /// Allow stopping a running guest for the copy
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ResizeResource {
    /// Grow or shrink a volume. LVM and ZFS shrink an unmounted ext4 filesystem.
    Volume {
        name: String,
        #[arg(long = "size-bytes")]
        size_bytes: i64,
        /// Attempt guest filesystem grow when SSH is available (best-effort)
        #[arg(long)]
        grow_filesystem: bool,
        /// Shrink via `rbd resize --allow-shrink` (destroys tail; volume must be detached)
        #[arg(long = "allow-shrink")]
        allow_shrink: bool,
    },
}

#[derive(Subcommand)]
enum FormatResource {
    /// Format an LVM or ZFS volume
    Volume {
        name: String,
        /// ext4 or xfs
        #[arg(long)]
        fs: String,
        /// Replace an existing filesystem
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum MountResource {
    /// Mount an LVM or ZFS volume under /var/lib/kcore or /mnt/kcore
    Volume {
        name: String,
        #[arg(long)]
        path: String,
        /// ext4 or xfs. Empty uses the filesystem already on the volume.
        #[arg(long)]
        fs: Option<String>,
        /// Install a systemd mount unit
        #[arg(long)]
        persistent: bool,
    },
}

#[derive(Subcommand)]
enum UnmountResource {
    /// Unmount an LVM or ZFS volume
    Volume {
        name: String,
        /// Also remove the systemd mount unit
        #[arg(long)]
        persistent: bool,
    },
}

#[derive(Subcommand)]
enum EncryptResource {
    /// LUKS-format a plain volume (destroys existing plaintext; VM stopped or detached)
    Volume {
        name: String,
        /// Acknowledge that all existing volume data will be destroyed (no offline migration)
        #[arg(long = "destroy-data")]
        destroy_data: bool,
    },
}

#[derive(Subcommand)]
enum VolumeAction {
    /// Copy a Ceph volume into a new volume on another CephCluster.
    Copy {
        /// Volume id or name
        volume: String,
        /// Destination CephCluster
        #[arg(long = "to-cluster")]
        to_cluster: String,
        /// Name of the new volume (default: <volume>-copy)
        #[arg(long = "name")]
        new_name: Option<String>,
        /// Source CephCluster when the volume does not record it
        #[arg(long = "from-cluster")]
        from_cluster: Option<String>,
    },
    /// List or purge RBD trash entries
    Trash {
        #[command(subcommand)]
        action: VolumeTrashAction,
    },
}

#[derive(Subcommand)]
enum VolumeTrashAction {
    /// List RBD trash entries
    List {
        /// Pool name (default: kcore-vms on the controller)
        #[arg(long)]
        pool: Option<String>,
        /// Optional RBD namespace
        #[arg(long)]
        namespace: Option<String>,
    },
    /// Permanently purge RBD trash
    Purge {
        /// Acknowledge irreversible purge
        #[arg(long)]
        yes: bool,
        /// Pool name (default: kcore-vms on the controller)
        #[arg(long)]
        pool: Option<String>,
        /// Trash entry id; empty purges every entry in the pool/namespace
        #[arg(long = "id")]
        trash_id: Option<String>,
        /// Optional RBD namespace
        #[arg(long)]
        namespace: Option<String>,
    },
}

#[derive(Subcommand)]
enum CephAction {
    /// Set `ceph osd require-osd-release` after a Ceph upgrade
    #[command(name = "finalize-osd-release")]
    FinalizeOsdRelease {
        /// CephCluster name
        #[arg(long)]
        name: String,
        /// Acknowledge the mutation
        #[arg(long)]
        yes: bool,
        /// Ceph release codename (empty: ask a member for its binary release)
        #[arg(long)]
        release: Option<String>,
    },
    /// Rotate keys / dm-crypt material
    Rotate {
        #[command(subcommand)]
        action: CephRotateAction,
    },
}

#[derive(Subcommand)]
enum CephRotateAction {
    /// Rotate the cluster mon. key on one member (rebuild redistributes)
    #[command(name = "mon-key")]
    MonKey {
        /// CephCluster name
        #[arg(long)]
        name: String,
        /// Acknowledge the mutation
        #[arg(long)]
        yes: bool,
    },
    /// Drain, zap, and recreate an encrypted OSD with a fresh dmcrypt key
    #[command(name = "osd-dmcrypt")]
    OsdDmcrypt {
        /// CephCluster name
        #[arg(long)]
        name: String,
        /// OSD id
        #[arg(long = "osd")]
        osd_id: i32,
        /// Acknowledge the mutation
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum ExportResource {
    /// Export a volume snapshot to a sparse raw image
    Volume {
        /// Volume id or name
        name: String,
        /// Snapshot name (VolumeSnapshotInfo.name)
        #[arg(long)]
        snapshot: String,
        /// Optional older snapshot; only changed extents are written
        #[arg(long = "from-snapshot")]
        from_snapshot: Option<String>,
        /// Output path for the sparse raw file
        #[arg(short = 'o', long)]
        output: PathBuf,
        /// Transfer block size in bytes (default 4 MiB)
        #[arg(long = "block-size", default_value_t = 4 * 1024 * 1024)]
        block_size: i32,
    },
}

#[derive(Subcommand)]
enum ImportResource {
    /// Import a sparse raw image into a volume
    Volume {
        /// Input sparse raw file
        #[arg(short = 'f', long)]
        file: PathBuf,
        /// New volume name (required unless --base is set)
        #[arg(long)]
        name: Option<String>,
        /// Existing detached volume to overwrite instead of creating
        #[arg(long)]
        base: Option<String>,
        /// Size in bytes for a new volume (default: file logical size)
        #[arg(long = "size-bytes")]
        size_bytes: Option<i64>,
        /// ceph, lvm, or zfs
        #[arg(long, default_value = "ceph")]
        storage_class: String,
        /// Node id (required for lvm/zfs)
        #[arg(long)]
        node: Option<String>,
        /// Punch holes for zero runs where the backend supports it
        #[arg(long, default_value_t = true)]
        punch_zeros: bool,
    },
}

#[derive(Clone, ValueEnum)]
enum DesiredVmState {
    Running,
    Stopped,
}

#[derive(Subcommand)]
enum SetResource {
    /// Set desired state for a virtual machine (declarative apply)
    Vm {
        /// VM ID or name
        vm_id: String,
        /// Desired VM state
        #[arg(long, value_enum)]
        state: DesiredVmState,
        /// Target node (optional)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Store Ceph mgr Dashboard login credentials (cluster-admin)
    #[command(name = "ceph-dashboard-credentials", alias = "ceph-dashboard-creds")]
    CephDashboardCredentials {
        /// Logical CephCluster name these credentials belong to
        name: String,
        /// Dashboard base URL (e.g. https://192.168.40.103:8444/)
        #[arg(long)]
        url: String,
        /// Dashboard username
        #[arg(long, default_value = "admin")]
        username: String,
        /// Dashboard password (Ceph stores only a hash; kcore keeps the plaintext)
        #[arg(long)]
        password: String,
    },
    /// Store or clear the enterprise update-channel GitHub token
    Subscription {
        /// File containing a classic GitHub PAT (repo scope)
        #[arg(long = "token-file", conflicts_with = "clear")]
        token_file: Option<std::path::PathBuf>,
        /// Remove the stored subscription (return to community channel)
        #[arg(long, default_value_t = false)]
        clear: bool,
    },
}

#[derive(Subcommand)]
enum LabelResource {
    /// Merge key=value labels onto a virtual machine
    Vm {
        /// VM ID or name
        vm_id: String,
        /// Label key=value. Repeat to set more than one.
        #[arg(long = "label", required = true)]
        label: Vec<String>,
        /// Target node (optional)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
}

#[derive(Subcommand)]
enum UpdateResource {
    /// Update a virtual machine (resize CPU/memory)
    Vm {
        /// VM ID or name
        vm_id: String,
        /// New CPU count
        #[arg(long)]
        cpu: Option<i32>,
        /// New memory size (e.g. 4G, 8192M)
        #[arg(long)]
        memory: Option<String>,
        /// Target node (optional)
        #[arg(long = "target-node")]
        target_node: Option<String>,
        /// Whole GPU, NIC, or NVMe to attach. The VM must be stopped.
        #[arg(long = "gpu")]
        gpu: Vec<String>,
        /// vGPU slice, for example A2-4C or nvidia0/0=A2-4C. The VM must be stopped.
        #[arg(long = "vgpu")]
        vgpu: Vec<String>,
    },
    /// Cluster / host OS updates (`ClusterUpdate` resource)
    #[command(name = "cluster", alias = "os")]
    Cluster {
        #[command(subcommand)]
        action: UpdateClusterCmd,
    },
    /// kcore release of the whole cluster
    Version {
        #[command(subcommand)]
        action: UpdateVersionCmd,
    },
}

#[derive(Subcommand)]
enum LogsResource {
    /// Fetch logs from a container via the controller
    Container {
        /// Container name
        name: String,
        /// Number of lines from the end of the log (0 = runtime default)
        #[arg(long, default_value_t = 100)]
        tail: u32,
    },
}

#[derive(Subcommand)]
enum ClusterCmd {
    /// Install the cluster secrets key on existing controller hosts over SSH
    #[command(name = "distribute-secrets-key")]
    DistributeSecretsKey {
        /// SSH target, for example root@10.0.0.10 (repeatable)
        #[arg(long = "ssh", required = true)]
        targets: Vec<String>,
        /// Directory that holds secrets.key (defaults to the install certs dir)
        #[arg(long)]
        certs_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum GetResource {
    /// List NixConfigs, or describe one when NAME is given
    #[command(name = "nix-configs", alias = "nix-config", alias = "nixconfig")]
    NixConfigs { name: Option<String> },
    /// List IngressGateways, or describe one when NAME is given
    #[command(
        name = "ingress-gateways",
        alias = "ingress-gateway",
        alias = "ingressgateway"
    )]
    IngressGateways { name: Option<String> },
    /// List MailServers, or describe one when NAME is given
    #[command(name = "mail-servers", alias = "mail-server", alias = "mailserver")]
    MailServers { name: Option<String> },
    /// List IngressRoutes, or describe one when NAME is given
    #[command(
        name = "ingress-routes",
        alias = "ingress-route",
        alias = "ingressroute"
    )]
    IngressRoutes {
        name: Option<String>,
        /// Only routes of this gateway
        #[arg(long)]
        gateway: Option<String>,
    },
    /// List WafPolicies, or describe one when NAME is given
    #[command(name = "waf-policies", alias = "waf-policy", alias = "wafpolicy")]
    WafPolicies { name: Option<String> },
    /// List WAF events reported by gateway nodes
    #[command(name = "waf-events", alias = "waf-event")]
    WafEvents {
        #[arg(long)]
        route: Option<String>,
        /// Look-back window, for example 1h or 7d
        #[arg(long)]
        since: Option<String>,
        /// Only this CRS rule id
        #[arg(long)]
        rule: Option<i32>,
        #[arg(long, default_value_t = 200)]
        limit: i32,
    },
    /// Get or list virtual machines
    #[command(alias = "vm")]
    Vms {
        /// VM ID or name (omit to list all)
        name: Option<String>,
        /// Filter by node
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Get or list containers on a node
    #[command(alias = "container")]
    Containers {
        /// Container name (omit to list all)
        name: Option<String>,
    },
    /// Get or list nodes
    #[command(alias = "node")]
    Nodes {
        /// Node ID (omit to list all)
        name: Option<String>,
    },
    /// List custom networks
    #[command(alias = "network")]
    Networks {
        /// Filter by node
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Get or list PostgreSQL databases
    #[command(name = "postgresql", alias = "postgres")]
    Postgresql {
        /// Instance name (omit to list all)
        name: Option<String>,
        /// Filter by node
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Get or list SlurmClusters
    #[command(
        name = "slurm-cluster",
        alias = "slurmcluster",
        alias = "slurm-clusters",
        alias = "slurmclusters"
    )]
    SlurmCluster {
        /// Cluster name (omit to list all)
        name: Option<String>,
    },
    /// List storage classes
    #[command(name = "storage-class", alias = "storage-classes")]
    StorageClass,
    /// List VM volumes across the cluster
    Volumes {
        /// Optional VM id or name filter
        #[arg(long)]
        vm: Option<String>,
    },
    /// Get one volume by name or id
    Volume { name: String },
    /// List long-running VM operations (live migrate, …)
    Operations {
        #[arg(long)]
        include_finished: bool,
        #[arg(long)]
        vm: Option<String>,
    },
    /// Get one VM operation by id
    Operation { id: String },
    /// List volume snapshots
    #[command(alias = "snapshot")]
    Snapshots {
        #[arg(long)]
        volume: Option<String>,
    },
    /// List or get SnapshotPolicy resources
    #[command(alias = "snapshot-policy")]
    SnapshotPolicies {
        /// Policy name (omit to list all)
        name: Option<String>,
    },
    /// Show compliance report
    #[command(alias = "compliance")]
    ComplianceReport,
    /// Node readiness, VM placement, certificate expiry, and replication conflicts
    #[command(name = "cluster-health")]
    ClusterHealth,
    /// High-availability lease, admission, and failover capacity
    Ha,
    /// Recent failover, fence, and replica events
    #[command(name = "ha-events")]
    HaEvents {
        /// How many events to print
        #[arg(long, default_value_t = 50)]
        limit: i32,
    },
    /// Show the controller cryptographic configuration
    #[command(name = "crypto-config", alias = "crypto")]
    CryptoConfig,
    /// Export a CycloneDX SBOM from the controller
    Sbom {
        /// `crates` (default) or `iso-closure`
        #[arg(long, default_value = "crates")]
        kind: String,
        /// Write the document to this path. Without it, only the summary is printed.
        #[arg(short = 'o', long)]
        output: Option<String>,
    },
    /// List recent audit events
    #[command(name = "audit-events", alias = "audit")]
    AuditEvents {
        /// Max events to return (default 100, max 1000)
        #[arg(long, default_value_t = 100)]
        limit: u32,
        /// Filter by exact action name (e.g. CreateVm)
        #[arg(long)]
        action: Option<String>,
        /// Only events at or after this RFC3339 timestamp
        #[arg(long)]
        since: Option<String>,
    },
    /// List unresolved replication conflicts
    Conflicts {
        /// Max conflicts to return
        #[arg(long, default_value_t = 100)]
        limit: i32,
    },
    /// Show replication zero-manual SLO status
    #[command(name = "replication-status")]
    ReplicationStatus {
        /// Exit non-zero when status is unhealthy
        #[arg(long)]
        require_healthy: bool,
    },
    /// List DiskLayout resources
    #[command(name = "disk-layouts", alias = "disk-layout", alias = "disklayout")]
    DiskLayouts {
        /// Optional node filter (only show layouts targeted at this node)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// List CephCluster resources
    #[command(name = "ceph-clusters", alias = "ceph-cluster", alias = "cephcluster")]
    CephClusters,
    /// Get Ceph mgr Dashboard login credentials (cluster-admin)
    #[command(name = "ceph-dashboard-credentials", alias = "ceph-dashboard-creds")]
    CephDashboardCredentials {
        /// Logical CephCluster name
        name: String,
    },
    /// Show the enterprise update-channel subscription status
    Subscription,
    /// List SharedFilesystem resources
    #[command(
        name = "shared-filesystems",
        alias = "shared-filesystem",
        alias = "sharedfilesystem"
    )]
    SharedFilesystems,
    /// List ObjectStore resources
    #[command(name = "object-stores", alias = "object-store", alias = "objectstore")]
    ObjectStores,
    /// List the controller's certificate inventory
    #[command(name = "certificates", alias = "certificate", alias = "certs")]
    Certificates {
        /// Only certificates issued to this node
        #[arg(long)]
        node: Option<String>,
        /// Filter by status: active, rotated, revoked or all
        #[arg(long)]
        status: Option<String>,
        /// Only certificates expiring within this many days
        #[arg(long = "expiring-within-days", default_value_t = 0)]
        expiring_within_days: i32,
    },
    /// Show certificate rotation and revocation health
    #[command(name = "pki-status", alias = "pki")]
    PkiStatus,
    /// Fetch the current certificate revocation list
    Crl {
        /// Write the CRL to this file (.der for DER, anything else for PEM)
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },
    /// Show live-migrate receive session state for a VM (read-only)
    #[command(name = "migrate-session", alias = "migrate-sessions")]
    MigrateSession {
        /// VM id or name
        vm_id: String,
        /// Only query this node (default: every CephCluster member)
        #[arg(long)]
        node: Option<String>,
    },
}

#[derive(Subcommand)]
enum DescribeResource {
    /// Describe an IngressGateway
    #[command(name = "ingress-gateway", alias = "ingressgateway")]
    IngressGateway { name: String },
    /// Describe an IngressRoute
    #[command(name = "ingress-route", alias = "ingressroute")]
    IngressRoute { name: String },
    /// Describe a WafPolicy
    #[command(name = "waf-policy", alias = "wafpolicy")]
    WafPolicy { name: String },
    /// Describe a MailServer
    #[command(name = "mail-server", alias = "mailserver")]
    MailServer { name: String },
    /// Describe a virtual machine
    #[command(alias = "vms")]
    Vm {
        /// VM ID or name
        name: String,
        /// Target node (optional)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Describe a node
    #[command(alias = "nodes")]
    Node {
        /// Node ID
        name: String,
    },
    /// Describe a network
    #[command(alias = "networks")]
    Network {
        /// Network name
        name: String,
        /// Target node (optional; required if name exists on multiple nodes)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Describe a PostgreSQL database
    #[command(name = "postgresql", alias = "postgres")]
    Postgresql {
        /// Instance name
        name: String,
    },
    /// Describe a SlurmCluster
    #[command(name = "slurm-cluster", alias = "slurmcluster")]
    SlurmCluster {
        /// Cluster name
        name: String,
    },
    /// Describe a storage class
    #[command(name = "storage-class", alias = "storage-classes")]
    StorageClass {
        /// Storage class name (filesystem, lvm, zfs, unspecified)
        name: String,
    },
    /// Describe an SSH key
    #[command(name = "ssh-key", alias = "sshkey")]
    SshKey {
        /// Key name
        name: String,
    },
    /// Describe cluster compliance report
    #[command(name = "compliance-report", alias = "compliance")]
    ComplianceReport,
    /// Describe the controller cryptographic configuration
    #[command(name = "crypto-config", alias = "crypto")]
    CryptoConfig,
    /// Describe a DiskLayout (current generation, observed status, body)
    #[command(name = "disk-layout", alias = "disklayout")]
    DiskLayout {
        /// DiskLayout name
        name: String,
    },
    /// Describe a CephCluster
    #[command(name = "ceph-cluster", alias = "cephcluster")]
    CephCluster { name: String },
    /// Describe a SharedFilesystem
    #[command(name = "shared-filesystem", alias = "sharedfilesystem")]
    SharedFilesystem { name: String },
    /// Describe an ObjectStore
    #[command(name = "object-store", alias = "objectstore")]
    ObjectStore { name: String },
}

#[derive(Subcommand)]
// `Install` carries every install flag. It is parsed once from argv, so the size gap
// to the other variants costs nothing.
#[allow(clippy::large_enum_variant)]
enum NodeAction {
    /// List block devices on a node
    Disks,
    /// List network interfaces on a node
    Nics,
    /// Create, resize, format, and mount a logical volume on this node
    Lvm {
        #[command(subcommand)]
        action: NodeLvmAction,
    },
    /// Create, resize, format, and mount a zvol on this node
    Zfs {
        #[command(subcommand)]
        action: NodeZfsAction,
    },
    /// Install kcore to disk on a node
    Install {
        /// OS disk (e.g. /dev/sda). Omit when using --raid-disk.
        #[arg(long)]
        os_disk: Option<String>,
        /// Data disks (optional; omit for single-disk installs where OS and VMs share one disk)
        #[arg(long)]
        data_disk: Vec<String>,
        /// Software RAID1 members (at least two). Mutually exclusive with --os-disk/--data-disk.
        #[arg(long = "raid-disk")]
        raid_disk: Vec<String>,
        /// Size of the OS RAID partition on each raid member (default: 100G)
        #[arg(long = "os-partition-size", default_value = "100G")]
        os_partition_size: String,
        /// Controller to join after install
        #[arg(long)]
        join_controller: Vec<String>,
        /// Install and run controller on this node
        #[arg(long)]
        run_controller: bool,
        /// Storage mode for data disks: filesystem, lvm, or zfs
        #[arg(long, default_value = "filesystem")]
        data_disk_mode: String,
        /// Storage backend (filesystem, lvm, zfs). Defaults to filesystem for single-disk installs
        #[arg(long = "storage-backend", value_enum)]
        storage_backend: Option<StorageBackend>,
        /// Optional LVM VG name (used when backend is lvm)
        #[arg(long = "lvm-vg-name")]
        lvm_vg_name: Option<String>,
        /// Optional LVM LV prefix (used when backend is lvm)
        #[arg(long = "lvm-lv-prefix")]
        lvm_lv_prefix: Option<String>,
        /// Optional ZFS pool name (used when backend is zfs)
        #[arg(long = "zfs-pool-name")]
        zfs_pool_name: Option<String>,
        /// Optional ZFS dataset prefix (used when backend is zfs)
        #[arg(long = "zfs-dataset-prefix")]
        zfs_dataset_prefix: Option<String>,
        /// Disable VXLAN overlay networking on this node
        #[arg(long = "disable-vxlan")]
        disable_vxlan: bool,
        /// Datacenter identity for the installed node (default: DC1)
        #[arg(long = "dc-id", default_value = "DC1")]
        dc_id: String,
        /// Hostname for the installed node (auto-generated from IP if not set)
        #[arg(long)]
        hostname: Option<String>,
        /// Node identity for registration (defaults to hostname if not set)
        #[arg(long = "node-id")]
        node_id: Option<String>,
        /// NIC that carries the management plane after install (e.g. eth1). Requires --listen-address.
        #[arg(long = "listen-interface")]
        listen_interface: Option<String>,
        /// Static IPv4 CIDR on --listen-interface (e.g. 10.10.5.2/24). The node-agent, controller,
        /// dashboard and sshd bind to this address after install.
        #[arg(long = "listen-address")]
        listen_address: Option<String>,
        /// IPv4 address for the management plane (node-agent, controller, dashboard, CRL, metrics)
        #[arg(long = "management-address")]
        management_address: Option<String>,
        /// IPv4 address for sshd to listen on (repeatable)
        #[arg(long = "ssh-listen-address")]
        ssh_listen_address: Vec<String>,
        /// OpenSSH public key for root (repeatable)
        #[arg(long = "ssh-authorized-key")]
        ssh_authorized_key: Vec<String>,
        /// Root password authentication over SSH (true|false)
        #[arg(long = "ssh-password-auth")]
        ssh_password_auth: Option<bool>,
        /// Static interface IPv4 CIDR in NIC=CIDR format (repeatable)
        #[arg(long = "interface-address")]
        interface_address: Vec<String>,
    },
    /// Approve a pending node to join the cluster
    Approve {
        /// Node ID to approve
        node_id: String,
    },
    /// Reject a pending node
    Reject {
        /// Node ID to reject
        node_id: String,
    },
    /// Stop scheduling new VMs onto a node without moving the ones already there
    Cordon {
        /// Node ID to cordon
        node_id: String,
    },
    /// Make a cordoned node schedulable again
    Uncordon {
        /// Node ID to uncordon
        node_id: String,
    },
    /// Enter or leave maintenance: cordon, drain VMs, set Ceph `noout` on a survivor
    Maintenance {
        /// Node ID
        node_id: String,
        /// on or off
        state: String,
    },
    /// Remove a node that has no VMs or networks, and revoke its certificates
    Delete {
        /// Node ID to delete
        node_id: String,
    },
    /// Validate/apply a day-2 disk layout on a node (built on disko)
    #[command(visible_alias = "apply-disko")]
    ApplyDisk {
        /// Path to the disk-layout Nix expression file
        #[arg(short = 'f', long = "filename")]
        file: String,
        /// Apply partitioning/mount changes (default validates only)
        #[arg(long)]
        apply: bool,
        /// Command timeout in seconds
        #[arg(long = "timeout-seconds", default_value_t = 300)]
        timeout_seconds: i32,
        /// Skip the automatic nixos-rebuild test+switch after apply
        #[arg(long)]
        no_rebuild: bool,
    },
    /// Upload a local image file to a node image cache
    UploadImage {
        /// Local image filename (qcow2 or raw)
        #[arg(short = 'f', long = "filename")]
        file: String,
        /// Optional destination filename on node
        #[arg(long)]
        name: Option<String>,
        /// Image format (defaults to extension-based inference)
        #[arg(long, value_enum)]
        format: Option<NodeImageFormat>,
        /// Optional expected SHA256 checksum
        #[arg(long = "image-sha256")]
        image_sha256: Option<String>,
    },
    /// Enable, show, or disable the vGPU host (NVIDIA, Intel, or AMD) on a node
    Vgpu {
        #[command(subcommand)]
        action: NodeVgpuAction,
    },
    /// Reboot a node through the controller
    Reboot {
        /// Node ID
        node_id: String,
        /// Reboot even when a VM is still set to run
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum NodeVgpuAction {
    /// Split a card into vGPU slices and push the host configuration.
    ///
    /// NVIDIA stages the Virtual GPU Manager (--url, --sha256, --file).
    /// Intel (xe) and AMD (GIM) split the card with SR-IOV and need --num-vfs.
    /// Example: kctl node vgpu enable node-1 --vendor intel --host-card 0000:03:00.0 --num-vfs 2
    Enable {
        /// Node ID
        node_id: String,
        /// Card vendor: nvidia, intel, or amd
        #[arg(long, default_value = "nvidia")]
        vendor: String,
        /// Physical function that stays on the host driver. Repeat for more cards.
        /// Intel and AMD cards take their own count: --host-card 0000:c3:00.0=4
        #[arg(long = "host-card", required = true)]
        host_card: Vec<String>,
        /// Virtual functions to create, or the default for cards without =N.
        /// NVIDIA accepts 0 for every function the card supports.
        #[arg(long = "num-vfs", default_value_t = 0)]
        num_vfs: i32,
        /// HTTP(S) URL of the NVIDIA Virtual GPU Manager .run file (NVIDIA only)
        #[arg(long)]
        url: Option<String>,
        /// SHA256 of the .run file (NVIDIA only)
        #[arg(long)]
        sha256: Option<String>,
        /// Installer filename, for example NVIDIA-Linux-x86_64-595.91.04-vgpu-kvm-aie.run (NVIDIA only)
        #[arg(long)]
        file: Option<String>,
        /// Driver version recorded in the host configuration
        #[arg(long, default_value = "595.91.04")]
        version: String,
        /// Leave the node running even when the kernel change needs a reboot
        #[arg(long)]
        no_reboot: bool,
    },
    /// Show the stored vGPU host configuration
    Show {
        /// Node ID
        node_id: String,
    },
    /// Remove the vGPU host configuration and push Nix without the manager
    Disable {
        /// Node ID
        node_id: String,
    },
}

#[derive(Subcommand)]
enum PullResource {
    /// Pull an image to a node
    Image {
        /// Image URI (HTTPS)
        uri: String,
        /// Required SHA256 checksum for integrity verification
        #[arg(long)]
        sha256: Option<String>,
    },
}

#[derive(Subcommand)]
enum OperatorAction {
    /// Register an operator identity (CN=kctl:<name>) — initial bootstrap uses legacy `kctl` cert
    Create {
        /// Operator name (ASCII alphanumeric, `_`, `-`)
        name: String,
    },
    /// Delete an operator and all role assignments
    Delete { name: String },
    /// List operators
    List,
    /// Show one operator
    Get { name: String },
    /// Issue a client certificate from the controller sub-CA and write `~/.kcore/operators/<name>/operator.{crt,key}`
    #[command(name = "issue-cert")]
    IssueCert { name: String },
    /// Grant a role to an operator
    #[command(name = "grant-role")]
    GrantRole {
        name: String,
        #[arg(long)]
        role: OperatorRoleArg,
    },
    /// Revoke a role from an operator
    #[command(name = "revoke-role")]
    RevokeRole {
        name: String,
        #[arg(long)]
        role: OperatorRoleArg,
    },
    /// Grant a scoped storage or Ceph permission
    Grant {
        name: String,
        #[arg(long)]
        permission: String,
        #[arg(long, default_value = "")]
        scope: String,
    },
    /// Revoke a scoped storage or Ceph permission
    Revoke {
        name: String,
        #[arg(long)]
        permission: String,
        #[arg(long, default_value = "")]
        scope: String,
    },
    /// Set the dashboard password and end the operator's web sessions.
    /// Prompts without echo on a terminal, otherwise reads one line from stdin.
    #[command(name = "set-password")]
    SetPassword { name: String },
    /// Clear TOTP and recovery codes. The next dashboard login enrolls again.
    #[command(name = "reset-2fa")]
    Reset2fa { name: String },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum OperatorRoleArg {
    #[value(name = "read-only")]
    ReadOnly,
    #[value(name = "backup-operator")]
    BackupOperator,
    #[value(name = "vm-admin")]
    VmAdmin,
    #[value(name = "cluster-admin")]
    ClusterAdmin,
}

#[derive(Subcommand)]
enum KubernetesAction {
    /// Apply a Kubernetes cluster manifest from file
    Apply {
        /// YAML manifest file
        #[arg(short = 'f', long)]
        file: String,
        /// Allow a spec.version change that skips a minor version, downgrades,
        /// or retargets an upgrade that is still running
        #[arg(long)]
        force: bool,
        /// Apply the plan without asking
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
    /// Get a Kubernetes cluster
    Get {
        /// Cluster name
        name: String,
    },
    /// List all Kubernetes clusters
    List,
    /// Delete a Kubernetes cluster
    Delete {
        /// Cluster name
        name: String,
        /// Force delete even if nodes are unreachable
        #[arg(long)]
        force: bool,
        /// Delete without asking for the cluster name
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
    /// Get cluster health status
    Health {
        /// Cluster name
        name: String,
    },
    /// Scale a Kubernetes cluster (add/remove nodes)
    Scale {
        /// Cluster name
        name: String,
        /// Add control plane nodes (node IDs, comma-separated)
        #[arg(long = "add-control-plane")]
        add_control_plane: Option<String>,
        /// Add worker nodes (node IDs, comma-separated)
        #[arg(long = "add-workers")]
        add_workers: Option<String>,
        /// Remove nodes (node IDs, comma-separated)
        #[arg(long = "remove")]
        remove: Option<String>,
    },
    /// Show when the cluster's leaf certificates and CA expire
    Certs {
        /// Cluster name
        name: String,
    },
    /// Replace the cluster CA in three operator-run steps: begin, reissue, retire
    #[command(name = "rotate-ca")]
    RotateCa {
        /// Cluster name
        name: String,
        /// Which step to run; each one rolls every node once and stops
        #[arg(long, value_enum)]
        step: commands::kubernetes::CaStep,
        /// begin: replace the etcd CA too (the default)
        #[arg(long, conflicts_with = "kubernetes_only")]
        include_etcd: bool,
        /// begin: replace only the Kubernetes CA and keep the etcd CA
        #[arg(long)]
        kubernetes_only: bool,
        /// begin: go ahead without the pre-rotation etcd snapshot
        #[arg(long)]
        skip_backup: bool,
        /// Go ahead without a dry-run notice
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
    /// Rebuild the leaf certificates one node at a time
    RotateCerts {
        /// Cluster name
        name: String,
        /// Rotate even when no certificate is inside the renewal window
        #[arg(long)]
        force: bool,
        /// Go ahead without a dry-run notice
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
    /// Rotate encryption-at-rest keys and rewrite Secrets
    #[command(name = "rotate-encryption")]
    RotateEncryption {
        /// Cluster name
        name: String,
        /// Go ahead without a dry-run notice
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
    /// Manage etcd snapshots
    Backup {
        #[command(subcommand)]
        action: KubernetesBackupAction,
    },
    /// Restore etcd from a snapshot (not wired yet, see the error text)
    Restore {
        /// Cluster name
        name: String,
        /// Snapshot id from `kctl kubernetes backup list`
        #[arg(long)]
        snapshot: String,
        /// Go ahead without a dry-run notice
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
    /// Upgrade follow-up operations
    Upgrade {
        #[command(subcommand)]
        action: KubernetesUpgradeAction,
    },
    /// Swap a failed member for a different node
    ReplaceNode {
        /// Cluster name
        name: String,
        /// Member to remove
        #[arg(long = "old")]
        old: String,
        /// Registered node that takes its role
        #[arg(long = "new")]
        new: String,
        /// Go ahead without a dry-run notice
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum KubernetesBackupAction {
    /// Take an etcd snapshot now
    Create {
        /// Cluster name
        name: String,
    },
    /// List snapshots, newest first
    List {
        /// Cluster name
        name: String,
    },
    /// Delete one snapshot
    Delete {
        /// Cluster name
        name: String,
        /// Snapshot id
        snapshot: String,
        /// Go ahead without a dry-run notice
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum KubernetesUpgradeAction {
    /// Go back to the version the cluster ran before its last upgrade
    Rollback {
        /// Cluster name
        name: String,
        /// Go ahead without a dry-run notice
        #[arg(short = 'y', long, alias = "confirm")]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum PgClusterAction {
    /// Plan a PostgresqlCluster manifest without changing anything
    Plan {
        #[arg(short = 'f', long)]
        file: String,
    },
    /// Create or update from a manifest (refused without a clean plan)
    Apply {
        #[arg(short = 'f', long)]
        file: String,
        #[arg(long)]
        confirm: bool,
        /// Drop roles and databases that left the spec
        #[arg(long)]
        force: bool,
    },
    /// List PostgresqlClusters
    List,
    /// Show one PostgresqlCluster
    Get { name: String },
    /// Live health: leader, lag, etcd quorum, VIP
    Health { name: String },
    /// Failovers and leader moves
    Events {
        name: String,
        #[arg(long, default_value_t = 50)]
        limit: i32,
    },
    /// Superuser and generated role passwords, connection URIs, CA
    Credentials { name: String },
    /// Operations of a cluster
    Operations { name: String },
    /// Steps of one operation
    Operation { id: String },
    /// Cancel an operation before its next step
    Cancel { id: String },
    /// Planned move of the primary role
    Switchover {
        name: String,
        /// Candidate node id; empty lets the engine pick
        #[arg(long = "to", default_value = "")]
        to: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Manual promotion when Patroni cannot elect (may lose data)
    Failover {
        name: String,
        #[arg(long = "to")]
        to: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        confirm: bool,
    },
    /// Patroni maintenance mode: on pauses automatic failover
    Maintenance {
        name: String,
        /// on or off
        state: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Rebuild a standby from the leader
    Reinit {
        name: String,
        node_id: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Add a member from a member YAML, or remove members
    Scale {
        name: String,
        #[arg(long = "add")]
        add: Option<String>,
        #[arg(long = "remove")]
        remove: Vec<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        confirm: bool,
    },
    /// Replace a member (and its etcd vote) with a new node
    Replace {
        name: String,
        #[arg(long = "old")]
        old: String,
        #[arg(short = 'f', long)]
        file: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        confirm: bool,
    },
    /// Rolling minor upgrade (same package) or pg_upgrade to a newer major
    Upgrade {
        name: String,
        #[arg(long, default_value = "")]
        package: String,
        /// Accept pg_upgrade --link (no rollback) on filesystems without reflink
        #[arg(long)]
        force: bool,
        #[arg(long)]
        confirm: bool,
    },
    /// Remove the pre-upgrade data; rollback is no longer possible
    FinalizeUpgrade {
        name: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Return to the previous major (loses writes made since the upgrade)
    RollbackUpgrade {
        name: String,
        #[arg(long)]
        confirm: bool,
    },
    /// Delete the cluster
    Delete {
        name: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        retain_data: bool,
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
enum SlurmAction {
    /// Plan a SlurmCluster manifest without changing anything
    Plan {
        #[arg(short = 'f', long)]
        file: String,
    },
    /// Drain a Slurm compute node
    DrainNode {
        /// SlurmCluster name
        name: String,
        /// Node id
        node_id: String,
        /// Drain reason
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Resume a Slurm compute node
    ResumeNode {
        /// SlurmCluster name
        name: String,
        /// Node id
        node_id: String,
    },
    /// Rotate the cluster munge key
    RotateMungeKey {
        /// SlurmCluster name
        name: String,
    },
}

#[derive(Subcommand)]
enum SshKeyAction {
    /// Create an SSH key
    Create {
        /// Key name
        name: String,
        /// Public key content (e.g., "ssh-rsa AAAA... user@host")
        #[arg(long = "public-key")]
        public_key: String,
    },
    /// Delete an SSH key
    Delete {
        /// Key name
        name: String,
    },
    /// List all SSH keys
    List,
    /// Get SSH key details
    Get {
        /// Key name
        name: String,
    },
}

#[derive(Subcommand)]
enum GpuAction {
    /// List AI and platform GPUs. Use --local to read this machine.
    List {
        /// Only GPUs on this node
        #[arg(long)]
        node: Option<String>,
        /// Scan PCI devices on the machine where kctl is running
        #[arg(long)]
        local: bool,
    },
}

#[derive(Subcommand)]
enum PciAction {
    /// List GPUs, NICs, NVMe, and raw PCI groups.
    List {
        /// Only devices on this node
        #[arg(long)]
        node: Option<String>,
        /// Scan PCI devices on the machine where kctl is running
        #[arg(long)]
        local: bool,
        /// gpu, nic, nvme, or raw
        #[arg(long = "type")]
        kind: Option<String>,
    },
}

#[derive(Subcommand)]
enum VaultAction {
    /// List disks on the booted Vault image
    Disks,
    /// Install the booted Vault image onto disk
    Install {
        /// OS disk. The installer erases it.
        #[arg(long)]
        os_disk: String,
        /// Repository disk, formatted as ZFS pool "vault"
        #[arg(long)]
        data_disk: Option<String>,
        /// Installed hostname (default: kcore-vault)
        #[arg(long)]
        hostname: Option<String>,
        /// Leave the machine on the installer after install-vault finishes
        #[arg(long)]
        no_reboot: bool,
    },
}

#[derive(Subcommand)]
enum DrainResource {
    /// Drain a node
    Node {
        /// Node ID to drain
        node_id: String,
        /// Target node to move VMs to (optional; auto-schedules if empty)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
}

#[derive(Subcommand)]
enum MigrateResource {
    /// Move a VM to another node. A GPU VM is cold-migrated onto a destination GPU.
    Vm {
        /// VM id or name
        vm_id: String,
        /// Destination node id (or address)
        #[arg(long = "target-node")]
        target_node: String,
        /// Fall back to cold reassignment if live migrate fails
        #[arg(long = "allow-cold-fallback")]
        allow_cold_fallback: bool,
        /// GPU to attach on the destination (repeatable).
        /// Omit this to take a free GPU of the same family.
        /// Example: --gpu radeon0
        #[arg(long = "gpu")]
        gpu: Vec<String>,
        /// vGPU slice to attach on the destination (repeatable).
        /// Omit this to take a free slice of the same profile.
        /// Example: --vgpu nvidia1=A2-4C
        #[arg(long = "vgpu")]
        vgpu: Vec<String>,
        /// NIC to attach on the destination (repeatable).
        /// Omit this to take a free NIC of the same family.
        #[arg(long = "nic")]
        nic: Vec<String>,
        /// NVMe controller to attach on the destination (repeatable).
        #[arg(long = "nvme")]
        nvme: Vec<String>,
    },
    /// Clear a stranded live-migrate receive session on a node.
    ///
    /// Reports what it would clear and does nothing unless --force is given.
    /// Clearing a session whose receive VMM is still alive kills an in-flight
    /// migration; inspect with `kctl get migrate-session <vm>` first.
    #[command(name = "reset-session")]
    ResetSession {
        /// VM id or name
        vm_id: String,
        /// Node holding the stranded session
        #[arg(long)]
        node: String,
        /// Actually clear it. Without this the command only reports.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum WorkloadAction {
    /// Create a workload (vm or container)
    Create {
        /// Workload kind
        #[arg(long, default_value = "container")]
        kind: String,
        /// Workload name
        name: String,
        /// Image (required for container, optional for vm URL mode)
        #[arg(long)]
        image: Option<String>,
        /// CPU cores
        #[arg(long, default_value_t = 2)]
        cpu: i32,
        /// Memory size (e.g. 2G)
        #[arg(long, default_value = "2G")]
        memory: String,
        /// Network name
        #[arg(long)]
        network: Option<String>,
        /// Target node id/address
        #[arg(long = "target-node")]
        target_node: Option<String>,
        /// Storage backend
        #[arg(long = "storage-backend", value_enum, default_value_t = StorageBackend::Filesystem)]
        storage_backend: StorageBackend,
        /// Storage size bytes
        #[arg(long = "storage-size-bytes", default_value_t = 0)]
        storage_size_bytes: i64,
    },
    /// List workloads
    List {
        /// Kind filter: vm, container, all
        #[arg(long, default_value = "all")]
        kind: String,
        /// Target node filter
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Get a workload by id/name
    Get {
        /// Kind: vm or container
        #[arg(long)]
        kind: String,
        /// Workload id or name
        id: String,
        /// Target node filter
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Delete workload
    Delete {
        /// Kind: vm or container
        #[arg(long)]
        kind: String,
        /// Workload id or name
        id: String,
        /// Target node filter
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Start workload
    Start {
        /// Kind: vm or container
        #[arg(long)]
        kind: String,
        /// Workload id or name
        id: String,
        /// Target node filter
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
    /// Stop workload
    Stop {
        /// Kind: vm or container
        #[arg(long)]
        kind: String,
        /// Workload id or name
        id: String,
        /// Target node filter
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
}

#[derive(Subcommand)]
enum SecurityGroupAction {
    /// Create security group from YAML manifest
    Create {
        /// SecurityGroup manifest file
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
    /// Apply security group manifest (reconciles attachments)
    Apply {
        /// SecurityGroup manifest file
        #[arg(short = 'f', long = "filename")]
        file: String,
    },
    /// List security groups
    List,
    /// Get security group details
    Get {
        /// Security group name
        name: String,
    },
    /// Delete security group
    Delete {
        /// Security group name
        name: String,
    },
    /// Attach security group to VM, network, or node
    Attach {
        /// Security group name
        #[arg(long)]
        name: String,
        /// Target kind: vm|network|node
        #[arg(long)]
        kind: String,
        /// Target id (vm id/name, network name, or node id)
        #[arg(long)]
        target: String,
        /// Target node (required for network attach)
        #[arg(long = "target-node")]
        target_node: Option<String>,
        /// Interface for node attach (default br0 / gateway)
        #[arg(long)]
        interface: Option<String>,
        /// Permit claiming SSH without an accept on node attach
        #[arg(long)]
        allow_lockout: bool,
    },
    /// Detach security group from VM, network, or node
    Detach {
        /// Security group name
        #[arg(long)]
        name: String,
        /// Target kind: vm|network|node
        #[arg(long)]
        kind: String,
        /// Target id (vm id/name, network name, or node id)
        #[arg(long)]
        target: String,
        /// Target node (required for network detach)
        #[arg(long = "target-node")]
        target_node: Option<String>,
    },
}

#[derive(Clone, ValueEnum)]
enum NodeImageFormat {
    Raw,
    Qcow2,
}

#[derive(Clone, ValueEnum)]
enum StorageBackend {
    Filesystem,
    Lvm,
    Zfs,
    Ceph,
}

fn resolve_controller(cli: &Cli) -> Result<config::ConnectionInfo, String> {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(config::default_config_path);
    config::resolve_controller(
        &config_path,
        &cli.controller,
        cli.insecure,
        cli.tls_server_name.as_deref(),
        cli.operator_as.as_deref(),
    )
}

fn resolve_node(cli: &Cli) -> Result<config::ConnectionInfo, String> {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(config::default_config_path);
    config::resolve_node(
        &config_path,
        &cli.node,
        cli.insecure,
        cli.tls_server_name.clone(),
        cli.operator_as.as_deref(),
    )
}

#[tokio::main]
async fn main() {
    install_crypto_provider();
    let cli = Cli::parse();

    let result = match &cli.command {
        Command::Create {
            resource: CreateResource::NixConfig { name, file, nodes },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::nix_config::create(&info, name, file, nodes).await
        }
        Command::Create {
            resource:
                CreateResource::Vm {
                    name,
                    file,
                    cpu,
                    memory,
                    image,
                    image_sha256,
                    image_path,
                    image_format,
                    network,
                    extra_networks,
                    target_node,
                    wait,
                    wait_for_ssh,
                    wait_timeout_seconds,
                    ssh_port,
                    ssh_probe_timeout_ms,
                    ssh_keys,
                    ssh_public_keys,
                    cloud_init_user_data_file,
                    username,
                    password,
                    compliant,
                    storage_backend,
                    storage_size_bytes,
                    target_dc,
                    gpu,
                    vgpu,
                    nic,
                    nvme,
                    pci,
                    node_labels,
                    vm_label,
                    anti_affinity,
                    restart_priority,
                    replica_node,
                    replica_interval_secs,
                    vm_monitoring,
                    vm_monitoring_secs,
                    ignore_admission_control,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::create(
                &info,
                commands::vm::CreateArgs {
                    name: name.clone(),
                    filename: file.clone(),
                    cpu: *cpu,
                    memory: memory.clone(),
                    image: image.clone(),
                    image_sha256: image_sha256.clone(),
                    image_path: image_path.clone(),
                    image_format: image_format.clone(),
                    network: network.clone(),
                    extra_networks: extra_networks.clone(),
                    target_node: target_node.clone(),
                    wait: *wait,
                    wait_for_ssh: *wait_for_ssh,
                    wait_timeout_seconds: *wait_timeout_seconds,
                    ssh_port: *ssh_port,
                    ssh_probe_timeout_ms: *ssh_probe_timeout_ms,
                    ssh_keys: ssh_keys.clone(),
                    ssh_public_keys: ssh_public_keys.clone(),
                    cloud_init_user_data_file: cloud_init_user_data_file.clone(),
                    username: username.clone(),
                    password: password.clone(),
                    compliant: *compliant,
                    storage_backend: storage_backend.as_ref().map(|v| match v {
                        StorageBackend::Filesystem => "filesystem".to_string(),
                        StorageBackend::Lvm => "lvm".to_string(),
                        StorageBackend::Zfs => "zfs".to_string(),
                        StorageBackend::Ceph => "ceph".to_string(),
                    }),
                    storage_size_bytes: *storage_size_bytes,
                    target_dc: target_dc.clone(),
                    gpu: gpu.clone(),
                    vgpu: vgpu.clone(),
                    nic: nic.clone(),
                    nvme: nvme.clone(),
                    pci: pci.clone(),
                    node_labels: node_labels.clone(),
                    labels: vm_label.clone(),
                    anti_affinity: anti_affinity.clone(),
                    restart_priority: restart_priority.clone(),
                    replica_node: replica_node.clone(),
                    replica_interval_secs: *replica_interval_secs,
                    vm_monitoring: vm_monitoring.clone(),
                    vm_monitoring_secs: *vm_monitoring_secs,
                    ignore_admission_control: *ignore_admission_control,
                },
            )
            .await
        }
        Command::Create {
            resource:
                CreateResource::Container {
                    name,
                    image,
                    network,
                    ports,
                    env,
                    cmd,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::container::create(
                &info,
                name,
                image,
                network.as_deref(),
                ports.clone(),
                env.clone(),
                cmd.clone(),
            )
            .await
        }
        Command::Create {
            resource:
                CreateResource::Network {
                    name,
                    external_ip,
                    gateway_ip,
                    internal_netmask,
                    target_node,
                    vlan_id,
                    network_type,
                    no_outbound_nat,
                    ipv6_prefix,
                    ipv6_gateway,
                    east_west_firewall,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::network::create(
                &info,
                commands::network::CreateArgs {
                    name: name.clone(),
                    external_ip: external_ip.clone(),
                    gateway_ip: gateway_ip.clone(),
                    internal_netmask: internal_netmask.clone(),
                    target_node: target_node.clone(),
                    vlan_id: *vlan_id,
                    network_type: network_type.clone(),
                    enable_outbound_nat: !*no_outbound_nat,
                    ipv6_prefix: ipv6_prefix.clone().unwrap_or_default(),
                    ipv6_gateway: ipv6_gateway.clone().unwrap_or_default(),
                    east_west_firewall: *east_west_firewall,
                },
            )
            .await
        }
        Command::Create {
            resource:
                CreateResource::Postgresql {
                    name,
                    file,
                    database,
                    package,
                    port,
                    target_node,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if let Some(file) = file {
                commands::postgresql::create_from_manifest(&info, file).await
            } else {
                let Some(name) = name.as_deref() else {
                    fatal("postgresql name is required unless -f is set");
                };
                commands::postgresql::create(
                    &info,
                    name,
                    database.as_deref(),
                    package,
                    *port,
                    target_node.as_deref(),
                )
                .await
            }
        }
        Command::Create {
            resource:
                CreateResource::Volume {
                    name,
                    size_bytes,
                    storage_class,
                    node,
                    volume_name,
                    vm,
                    from_snapshot,
                    encrypt,
                    ceph_cluster,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::create(
                &info,
                name,
                *size_bytes,
                storage_class,
                node.as_deref(),
                volume_name.as_deref(),
                vm.clone(),
                from_snapshot.clone(),
                *encrypt,
                ceph_cluster.as_deref(),
            )
            .await
        }
        Command::Create {
            resource: CreateResource::VolumeSnapshot { volume, name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::snapshot(&info, volume, name.clone()).await
        }
        Command::Create {
            resource:
                CreateResource::SnapshotPolicy {
                    name,
                    vm,
                    volume,
                    schedule,
                    keep,
                    disabled,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::create_snapshot_policy(
                &info,
                name,
                vm.clone(),
                volume.clone(),
                schedule.clone(),
                *keep,
                !*disabled,
            )
            .await
        }
        Command::Create {
            resource: CreateResource::SharedFilesystem { file },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::shared_filesystem::apply_from_file(&info, file).await
        }
        Command::Create {
            resource: CreateResource::ObjectStore { file },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::object_store::apply_from_file(&info, file).await
        }
        Command::Create {
            resource: CreateResource::ObjectUser { name, store, file },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match (file, name, store) {
                (Some(file), None, None) => {
                    commands::object_user::apply_from_file(&info, file).await
                }
                (None, Some(name), Some(store)) => {
                    commands::object_user::create(&info, name, store).await
                }
                _ => fatal("pass either -f FILE or NAME --store STORE"),
            }
        }
        Command::Create {
            resource:
                CreateResource::Cluster {
                    controller,
                    certs_dir,
                    context,
                    force,
                },
        } => {
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(config::default_config_path);
            let certs_path = certs_dir
                .clone()
                .unwrap_or_else(|| config::default_cluster_certs_dir(context));
            commands::cluster::create(&config_path, controller, &certs_path, context, *force)
        }

        Command::WriteNodePki {
            certs_dir,
            host,
            out,
            run_controller,
        } => pki::write_node_pki(certs_dir, host, out, *run_controller)
            .map_err(|err| anyhow::anyhow!(err)),

        Command::Delete {
            resource: DeleteResource::NixConfig { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::nix_config::delete(&info, name).await
        }
        Command::Delete {
            resource:
                DeleteResource::Vm {
                    vm_id,
                    target_node,
                    delete_data_volumes,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::delete(&info, vm_id, target_node.clone(), *delete_data_volumes).await
        }
        Command::Delete {
            resource: DeleteResource::Volume { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::delete(&info, name).await
        }
        Command::Delete {
            resource: DeleteResource::VolumeSnapshot { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::delete_snapshot(&info, name).await
        }
        Command::Delete {
            resource: DeleteResource::SnapshotPolicy { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::delete_snapshot_policy(&info, name).await
        }
        Command::Delete {
            resource: DeleteResource::Network { name, target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::network::delete(&info, name, target_node.clone()).await
        }
        Command::Delete {
            resource: DeleteResource::Postgresql { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::postgresql::delete(&info, name).await
        }

        Command::Delete {
            resource: DeleteResource::SlurmCluster { name, force },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::slurm::delete(&info, name, *force).await
        }

        Command::Delete {
            resource: DeleteResource::Image { name, force },
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            commands::image::delete(&info, name, *force).await
        }
        Command::Delete {
            resource:
                DeleteResource::Container {
                    name,
                    delete_volumes,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::container::delete(&info, name, *delete_volumes).await
        }
        Command::Delete {
            resource: DeleteResource::DiskLayout { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::disk_layout::delete(&info, name).await
        }
        Command::Delete {
            resource: DeleteResource::CephCluster { name, force },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_cluster::delete(&info, name, *force).await
        }
        Command::Delete {
            resource: DeleteResource::SharedFilesystem { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::shared_filesystem::delete(&info, name).await
        }
        Command::Delete {
            resource: DeleteResource::ObjectStore { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::object_store::delete(&info, name).await
        }
        Command::Delete {
            resource: DeleteResource::ObjectUser { name, store },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::object_user::delete(&info, name, store).await
        }

        Command::Start {
            resource: StartResource::Vm { vm_id, target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::start(&info, vm_id, target_node.clone()).await
        }
        Command::Start {
            resource: StartResource::Container { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::container::start(&info, name).await
        }

        Command::Stop {
            resource: StopResource::Vm { vm_id, target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::stop(&info, vm_id, target_node.clone()).await
        }
        Command::Stop {
            resource: StopResource::Container { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::container::stop(&info, name).await
        }

        Command::Attach {
            resource: AttachResource::Volume { name, vm },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::attach(&info, name, vm).await
        }
        Command::Attach {
            resource:
                AttachResource::SharedFilesystem {
                    name,
                    vm,
                    filesystem,
                    tag,
                    source_path,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::attach_shared_filesystem(
                &info,
                name,
                vm,
                filesystem,
                tag.as_deref(),
                source_path.as_deref(),
            )
            .await
        }
        Command::Detach {
            resource: DetachResource::Volume { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::detach(&info, name).await
        }
        Command::Cancel {
            resource: CancelOpResource::Operation { id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operation::cancel(&info, id).await
        }

        Command::Restore {
            resource: RestoreResource::Volume { name, snapshot },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::restore(&info, name, snapshot).await
        }
        Command::Restore {
            resource: RestoreResource::Controller { file, confirm },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::cluster_ops::restore(&info, file, *confirm).await
        }
        Command::Backup { output } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::cluster_ops::backup(&info, output).await
        }
        Command::Export {
            resource:
                ExportResource::Volume {
                    name,
                    snapshot,
                    from_snapshot,
                    output,
                    block_size,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::export(
                &info,
                name,
                snapshot,
                from_snapshot.as_deref(),
                output,
                *block_size,
            )
            .await
        }
        Command::Import {
            resource:
                ImportResource::Volume {
                    file,
                    name,
                    base,
                    size_bytes,
                    storage_class,
                    node,
                    punch_zeros,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::import(
                &info,
                file,
                name.as_deref(),
                base.as_deref(),
                *size_bytes,
                storage_class,
                node.as_deref(),
                *punch_zeros,
            )
            .await
        }
        Command::Convert {
            resource:
                ConvertResource::Volume {
                    name,
                    to,
                    ceph_cluster,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::convert_to_ceph(&info, name, to, ceph_cluster.as_deref()).await
        }
        Command::Convert {
            resource: ConvertResource::Vm { vm, to, yes },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::convert_vm(&info, vm, to, *yes).await
        }
        Command::Flatten {
            resource: FlattenResource::Volume { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::flatten(&info, name).await
        }
        Command::Resize {
            resource:
                ResizeResource::Volume {
                    name,
                    size_bytes,
                    grow_filesystem,
                    allow_shrink,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::resize(&info, name, *size_bytes, *grow_filesystem, *allow_shrink)
                .await
        }
        Command::Format {
            resource: FormatResource::Volume { name, fs, force },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::format(&info, name, fs, *force).await
        }
        Command::Mount {
            resource:
                MountResource::Volume {
                    name,
                    path,
                    fs,
                    persistent,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::mount(&info, name, path, fs.as_deref(), *persistent).await
        }
        Command::Unmount {
            resource: UnmountResource::Volume { name, persistent },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::unmount(&info, name, *persistent).await
        }
        Command::Encrypt {
            resource: EncryptResource::Volume { name, destroy_data },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::encrypt(&info, name, *destroy_data).await
        }
        Command::Volume {
            action:
                VolumeAction::Copy {
                    volume,
                    to_cluster,
                    new_name,
                    from_cluster,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::copy_to_cluster(
                &info,
                volume,
                to_cluster,
                new_name.as_deref(),
                from_cluster.as_deref(),
            )
            .await
        }
        Command::Volume {
            action:
                VolumeAction::Trash {
                    action: VolumeTrashAction::List { pool, namespace },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::trash_list(&info, pool.clone(), namespace.clone()).await
        }
        Command::Volume {
            action:
                VolumeAction::Trash {
                    action:
                        VolumeTrashAction::Purge {
                            yes,
                            pool,
                            trash_id,
                            namespace,
                        },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::trash_purge(
                &info,
                *yes,
                pool.clone(),
                trash_id.clone(),
                namespace.clone(),
            )
            .await
        }
        Command::Ceph {
            action: CephAction::FinalizeOsdRelease { name, yes, release },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_cluster::finalize_osd_release(&info, name, *yes, release.clone()).await
        }
        Command::Ceph {
            action:
                CephAction::Rotate {
                    action: CephRotateAction::MonKey { name, yes },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_cluster::rotate_mon_key(&info, name, *yes).await
        }
        Command::Ceph {
            action:
                CephAction::Rotate {
                    action: CephRotateAction::OsdDmcrypt { name, osd_id, yes },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_cluster::rotate_osd_dmcrypt(&info, name, *osd_id, *yes).await
        }

        Command::Set {
            resource:
                SetResource::Vm {
                    vm_id,
                    state,
                    target_node,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            let (desired, label) = match state {
                DesiredVmState::Running => {
                    (client::controller_proto::VmDesiredState::Running, "running")
                }
                DesiredVmState::Stopped => {
                    (client::controller_proto::VmDesiredState::Stopped, "stopped")
                }
            };
            commands::vm::set_desired_state(&info, vm_id, desired, target_node.clone(), label).await
        }
        Command::Set {
            resource:
                SetResource::CephDashboardCredentials {
                    name,
                    url,
                    username,
                    password,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_dashboard_credentials::set(&info, name, url, username, password).await
        }
        Command::Set {
            resource: SetResource::Subscription { token_file, clear },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if *clear {
                commands::subscription::clear(&info).await
            } else if let Some(path) = token_file {
                commands::subscription::set(&info, path).await
            } else {
                fatal("pass --token-file PATH or --clear")
            }
        }

        Command::Update {
            resource:
                UpdateResource::Vm {
                    vm_id,
                    cpu,
                    memory,
                    target_node,
                    gpu,
                    vgpu,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::update(
                &info,
                vm_id,
                *cpu,
                memory.clone(),
                target_node.clone(),
                std::collections::HashMap::new(),
                gpu.clone(),
                vgpu.clone(),
            )
            .await
        }
        Command::Label {
            resource:
                LabelResource::Vm {
                    vm_id,
                    label,
                    target_node,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::label(&info, vm_id, label, target_node.clone()).await
        }
        Command::Update {
            resource: UpdateResource::Cluster { action },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                UpdateClusterCmd::Plan { file } => {
                    commands::cluster_update::plan(&info, file).await
                }
                UpdateClusterCmd::Apply { file } => {
                    commands::cluster_update::apply(&info, file).await
                }
                UpdateClusterCmd::Get { name } => commands::cluster_update::get(&info, name).await,
                UpdateClusterCmd::List => commands::cluster_update::list_cmd(&info).await,
                UpdateClusterCmd::Approve { name } => {
                    commands::cluster_update::approve(&info, name).await
                }
                UpdateClusterCmd::Cancel { name } => {
                    commands::cluster_update::cancel(&info, name).await
                }
                UpdateClusterCmd::Rollback { name } => {
                    commands::cluster_update::rollback(&info, name).await
                }
                UpdateClusterCmd::Reboot { name, node } => {
                    commands::cluster_update::reboot(&info, name, node).await
                }
                UpdateClusterCmd::Promote { name } => {
                    commands::cluster_update::promote(&info, name).await
                }
            }
        }
        Command::Update {
            resource: UpdateResource::Version { action },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                UpdateVersionCmd::Set {
                    version,
                    flake_ref,
                    channel,
                    drain_vms,
                    dry_run,
                    soak,
                    canary,
                    no_canary,
                    reboot,
                } => {
                    commands::cluster_update::set_version(
                        &info,
                        version,
                        flake_ref.as_deref().unwrap_or(""),
                        channel.as_deref().unwrap_or(""),
                        *drain_vms,
                        *dry_run,
                        commands::cluster_update::CanaryArgs {
                            soak: soak.as_deref(),
                            node: canary.as_deref(),
                            disabled: *no_canary,
                        },
                        *reboot,
                    )
                    .await
                }
                UpdateVersionCmd::Get => commands::cluster_update::get_version(&info).await,
            }
        }

        Command::Get {
            resource: GetResource::NixConfigs { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match name {
                Some(name) => commands::nix_config::get(&info, name).await,
                None => commands::nix_config::list(&info).await,
            }
        }
        Command::Get {
            resource: GetResource::Vms { name, target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if let Some(n) = name {
                commands::vm::get(&info, n, target_node.clone()).await
            } else {
                commands::vm::list(&info, target_node.clone()).await
            }
        }
        Command::Get {
            resource: GetResource::Containers { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if let Some(name) = name {
                commands::container::get(&info, name).await
            } else {
                commands::container::list(&info).await
            }
        }

        Command::Logs {
            resource: LogsResource::Container { name, tail },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::container::logs(&info, name, *tail).await
        }

        Command::Cluster {
            action: ClusterCmd::DistributeSecretsKey { targets, certs_dir },
        } => {
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(config::default_config_path);
            let certs_path = if let Some(dir) = certs_dir {
                dir.clone()
            } else {
                config::resolve_install_certs_dir(&config_path).unwrap_or_else(|e| fatal(&e))
            };
            if let Err(e) = commands::cluster::distribute_secrets_key(&certs_path, targets) {
                fatal(&format!("{e:#}"));
            }
            Ok(())
        }

        Command::Get {
            resource: GetResource::Nodes { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if let Some(n) = name {
                commands::node::get_node(&info, n).await
            } else {
                commands::node::list_nodes(&info).await
            }
        }
        Command::Get {
            resource: GetResource::Postgresql { name, target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if let Some(name) = name {
                commands::postgresql::get(&info, name).await
            } else {
                commands::postgresql::list(&info, target_node.as_deref()).await
            }
        }

        Command::Get {
            resource: GetResource::SlurmCluster { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if let Some(name) = name {
                commands::slurm::get(&info, name).await
            } else {
                commands::slurm::list(&info).await
            }
        }
        Command::Get {
            resource: GetResource::Networks { target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::network::list(&info, target_node.clone()).await
        }
        Command::Get {
            resource: GetResource::StorageClass,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::storage_class::list(&info).await
        }
        Command::Get {
            resource: GetResource::Volumes { vm },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::list(&info, vm.clone()).await
        }
        Command::Get {
            resource: GetResource::Volume { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::get(&info, name).await
        }
        Command::Get {
            resource:
                GetResource::Operations {
                    include_finished,
                    vm,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operation::list(&info, *include_finished, vm.clone()).await
        }
        Command::Get {
            resource: GetResource::Operation { id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operation::get(&info, id).await
        }
        Command::Get {
            resource: GetResource::Snapshots { volume },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::volume::list_snapshots(&info, volume.clone()).await
        }
        Command::Get {
            resource: GetResource::SnapshotPolicies { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            if let Some(n) = name {
                commands::volume::get_snapshot_policy(&info, n).await
            } else {
                commands::volume::list_snapshot_policies(&info).await
            }
        }
        Command::Get {
            resource: GetResource::ComplianceReport,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::compliance::report(&info).await
        }
        Command::Get {
            resource: GetResource::ClusterHealth,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::cluster_ops::health(&info).await
        }
        Command::Get {
            resource: GetResource::Ha,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::cluster_ops::ha_status(&info).await
        }
        Command::Get {
            resource: GetResource::HaEvents { limit },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::cluster_ops::ha_events(&info, *limit).await
        }
        Command::Get {
            resource: GetResource::CryptoConfig,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::compliance::crypto_config(&info).await
        }
        Command::Get {
            resource: GetResource::Sbom { kind, output },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::compliance::export_sbom(&info, kind, output.as_deref()).await
        }
        Command::Get {
            resource:
                GetResource::AuditEvents {
                    limit,
                    action,
                    since,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::audit::list(&info, *limit, action.clone(), since.clone()).await
        }
        Command::Get {
            resource: GetResource::Conflicts { limit },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::conflict::list(&info, *limit).await
        }
        Command::Get {
            resource: GetResource::ReplicationStatus { require_healthy },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::conflict::status(&info, *require_healthy).await
        }
        Command::Get {
            resource: GetResource::DiskLayouts { target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::disk_layout::list(&info, target_node.as_deref()).await
        }
        Command::Get {
            resource: GetResource::CephClusters,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_cluster::list(&info).await
        }
        Command::Get {
            resource: GetResource::CephDashboardCredentials { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_dashboard_credentials::get(&info, name).await
        }
        Command::Get {
            resource: GetResource::Subscription,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::subscription::get(&info).await
        }
        Command::Ingress {
            action:
                IngressAction::Plan {
                    files,
                    gateway,
                    show_config,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::plan(&info, files, gateway.as_deref(), *show_config).await
        }
        Command::Ingress {
            action:
                IngressAction::Secret {
                    action:
                        IngressSecretAction::Set {
                            gateway,
                            name,
                            file,
                        },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::secret_set(&info, gateway, name, file).await
        }
        Command::Mail {
            action: MailAction::Plan { file },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::mail::plan(&info, file).await
        }
        Command::Mail {
            action:
                MailAction::Secret {
                    action: MailSecretAction::Set { name, file },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::mail::secret_set(&info, name, file).await
        }
        Command::Ingress {
            action:
                IngressAction::Waf {
                    action: IngressWafAction::SetMode { route, mode },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::set_mode(&info, route, mode).await
        }
        Command::Ingress {
            action:
                IngressAction::Waf {
                    action:
                        IngressWafAction::Suggest {
                            route,
                            since,
                            min_events,
                        },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::waf_suggest(&info, route, since, *min_events).await
        }
        Command::Delete {
            resource: DeleteResource::IngressGateway { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::delete(&info, commands::ingress::KIND_GATEWAY, name).await
        }
        Command::Delete {
            resource: DeleteResource::IngressRoute { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::delete(&info, commands::ingress::KIND_ROUTE, name).await
        }
        Command::Delete {
            resource: DeleteResource::WafPolicy { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::delete(&info, commands::ingress::KIND_POLICY, name).await
        }
        Command::Delete {
            resource: DeleteResource::MailServer { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::mail::delete(&info, name).await
        }
        Command::Get {
            resource: GetResource::MailServers { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match name {
                Some(n) => commands::mail::describe(&info, n).await,
                None => commands::mail::list(&info).await,
            }
        }
        Command::Describe {
            resource: DescribeResource::MailServer { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::mail::describe(&info, name).await
        }
        Command::Get {
            resource: GetResource::IngressGateways { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match name {
                Some(n) => commands::ingress::describe_gateway(&info, n).await,
                None => commands::ingress::list_gateways(&info).await,
            }
        }
        Command::Get {
            resource: GetResource::IngressRoutes { name, gateway },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match name {
                Some(n) => commands::ingress::describe_route(&info, n).await,
                None => commands::ingress::list_routes(&info, gateway.as_deref()).await,
            }
        }
        Command::Get {
            resource: GetResource::WafPolicies { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match name {
                Some(n) => commands::ingress::describe_policy(&info, n).await,
                None => commands::ingress::list_policies(&info).await,
            }
        }
        Command::Get {
            resource:
                GetResource::WafEvents {
                    route,
                    since,
                    rule,
                    limit,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::waf_events(&info, route.as_deref(), since.as_deref(), *rule, *limit)
                .await
        }
        Command::Describe {
            resource: DescribeResource::IngressGateway { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::describe_gateway(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::IngressRoute { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::describe_route(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::WafPolicy { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ingress::describe_policy(&info, name).await
        }
        Command::Get {
            resource: GetResource::SharedFilesystems,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::shared_filesystem::list(&info).await
        }
        Command::Get {
            resource: GetResource::ObjectStores,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::object_store::list(&info).await
        }

        Command::Describe {
            resource: DescribeResource::Vm { name, target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::describe(&info, name, target_node.clone()).await
        }
        Command::Describe {
            resource: DescribeResource::Node { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::get_node(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::Network { name, target_node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::network::describe(&info, name, target_node.clone()).await
        }
        Command::Describe {
            resource: DescribeResource::Postgresql { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::postgresql::get(&info, name).await
        }

        Command::Describe {
            resource: DescribeResource::SlurmCluster { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::slurm::get(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::StorageClass { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::storage_class::describe(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::SshKey { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ssh_key::get(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::ComplianceReport,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::compliance::report(&info).await
        }
        Command::Describe {
            resource: DescribeResource::CryptoConfig,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::compliance::crypto_config(&info).await
        }
        Command::Describe {
            resource: DescribeResource::DiskLayout { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::disk_layout::get(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::CephCluster { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ceph_cluster::get(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::SharedFilesystem { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::shared_filesystem::get(&info, name).await
        }
        Command::Describe {
            resource: DescribeResource::ObjectStore { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::object_store::get(&info, name).await
        }

        Command::Gpu { action } => match action {
            GpuAction::List { node, local } => {
                if *local {
                    commands::gpu::list_local()
                } else {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::gpu::list(&info, node.as_deref()).await
                }
            }
        },
        Command::Pci { action } => match action {
            PciAction::List { node, local, kind } => {
                if *local {
                    commands::gpu::list_pci_local(kind.as_deref())
                } else {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::gpu::list_pci(&info, node.as_deref(), kind.as_deref()).await
                }
            }
        },
        Command::Node {
            action: NodeAction::Approve { node_id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::approve(&info, node_id).await
        }

        Command::Node {
            action: NodeAction::Reject { node_id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::reject(&info, node_id).await
        }

        Command::Node {
            action: NodeAction::Cordon { node_id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::cordon(&info, node_id).await
        }

        Command::Node {
            action: NodeAction::Uncordon { node_id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::uncordon(&info, node_id).await
        }

        Command::Node {
            action: NodeAction::Maintenance { node_id, state },
        } => {
            let enable = match state.as_str() {
                "on" => true,
                "off" => false,
                other => fatal(&format!("maintenance state must be on or off, got {other}")),
            };
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::maintenance(&info, node_id, enable).await
        }

        Command::Node {
            action: NodeAction::Delete { node_id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::delete(&info, node_id).await
        }

        Command::Node {
            action: NodeAction::Vgpu { action },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                NodeVgpuAction::Enable {
                    node_id,
                    vendor,
                    host_card,
                    num_vfs,
                    url,
                    sha256,
                    file,
                    version,
                    no_reboot,
                } => {
                    let enable = commands::node::VgpuEnable {
                        node_id: node_id.clone(),
                        vendor: vendor.clone(),
                        host_cards: host_card.clone(),
                        num_vfs: *num_vfs,
                        url: url.clone(),
                        sha256: sha256.clone(),
                        file: file.clone(),
                        version: version.clone(),
                    };
                    commands::node::vgpu_enable(&info, enable, !no_reboot).await
                }
                NodeVgpuAction::Show { node_id } => commands::node::vgpu_show(&info, node_id).await,
                NodeVgpuAction::Disable { node_id } => {
                    commands::node::vgpu_disable(&info, node_id).await
                }
            }
        }

        Command::Node {
            action: NodeAction::Reboot { node_id, force },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::reboot(&info, node_id, *force).await
        }

        Command::Node {
            action: NodeAction::Disks,
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::disks(&info).await
        }

        Command::Node {
            action: NodeAction::Nics,
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::nics(&info).await
        }

        Command::Node {
            action: NodeAction::Lvm { action },
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                NodeLvmAction::Create {
                    id,
                    size_bytes,
                    lv_name,
                } => commands::node::lvm_create(&info, id, *size_bytes, lv_name.as_deref()).await,
                NodeLvmAction::Resize {
                    device,
                    size_bytes,
                    allow_shrink,
                } => commands::node::lvm_resize(&info, device, *size_bytes, *allow_shrink).await,
                NodeLvmAction::Format { device, fs, force } => {
                    commands::node::lvm_format(&info, device, fs, *force).await
                }
                NodeLvmAction::Mount {
                    device,
                    path,
                    fs,
                    persistent,
                } => {
                    commands::node::lvm_mount(&info, device, path, fs.as_deref(), *persistent).await
                }
                NodeLvmAction::Unmount { path, persistent } => {
                    commands::node::lvm_unmount(&info, path, *persistent).await
                }
            }
        }

        Command::Node {
            action: NodeAction::Zfs { action },
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                NodeZfsAction::Create {
                    id,
                    size_bytes,
                    dataset,
                } => commands::node::zfs_create(&info, id, *size_bytes, dataset.as_deref()).await,
                NodeZfsAction::Resize {
                    device,
                    size_bytes,
                    allow_shrink,
                } => commands::node::lvm_resize(&info, device, *size_bytes, *allow_shrink).await,
                NodeZfsAction::Format { device, fs, force } => {
                    commands::node::lvm_format(&info, device, fs, *force).await
                }
                NodeZfsAction::Mount {
                    device,
                    path,
                    fs,
                    persistent,
                } => {
                    commands::node::lvm_mount(&info, device, path, fs.as_deref(), *persistent).await
                }
                NodeZfsAction::Unmount { path, persistent } => {
                    commands::node::lvm_unmount(&info, path, *persistent).await
                }
            }
        }

        Command::Node {
            action:
                NodeAction::Install {
                    os_disk,
                    data_disk,
                    raid_disk,
                    os_partition_size,
                    join_controller,
                    run_controller,
                    data_disk_mode,
                    storage_backend,
                    lvm_vg_name,
                    lvm_lv_prefix,
                    zfs_pool_name,
                    zfs_dataset_prefix,
                    disable_vxlan,
                    dc_id,
                    hostname,
                    node_id,
                    listen_interface,
                    listen_address,
                    management_address,
                    ssh_listen_address,
                    ssh_authorized_key,
                    ssh_password_auth,
                    interface_address,
                },
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(config::default_config_path);
            let controller_info = config::resolve_controller(
                &config_path,
                &cli.controller,
                false,
                cli.tls_server_name.as_deref(),
                cli.operator_as.as_deref(),
            )
            .ok();
            let certs_dir = config::resolve_install_certs_dir(&config_path).unwrap_or_else(|e| {
                fatal(&format!("resolving install cert directory: {e}"));
            });
            if !raid_disk.is_empty() {
                if raid_disk.len() < 2 {
                    fatal("at least two --raid-disk values are required");
                }
                if os_disk.as_ref().map(|s| !s.is_empty()).unwrap_or(false) {
                    fatal("--raid-disk cannot be combined with --os-disk");
                }
                if !data_disk.is_empty() {
                    fatal("--raid-disk cannot be combined with --data-disk");
                }
            } else if os_disk.as_ref().map(|s| s.is_empty()).unwrap_or(true) {
                fatal("either --os-disk or at least two --raid-disk values are required");
            }
            let (listen_interface, listen_address) = commands::node::validate_listen(
                listen_interface.as_deref(),
                listen_address.as_deref(),
            )
            .unwrap_or_else(|e| fatal(&format!("{e:#}")));
            let management = commands::node_resource::build_management_config_from_cli(
                management_address.as_deref(),
                ssh_listen_address,
                ssh_authorized_key,
                *ssh_password_auth,
                interface_address,
            )
            .unwrap_or_else(|e| fatal(&format!("{e:#}")));
            commands::node::install(
                &info,
                controller_info.as_ref(),
                os_disk.as_deref().unwrap_or(""),
                data_disk.clone(),
                raid_disk.clone(),
                os_partition_size,
                join_controller,
                *run_controller,
                data_disk_mode,
                storage_backend.as_ref().map(|v| match v {
                    StorageBackend::Filesystem => "filesystem",
                    StorageBackend::Lvm => "lvm",
                    StorageBackend::Zfs => "zfs",
                    StorageBackend::Ceph => "ceph",
                }),
                lvm_vg_name.as_deref(),
                lvm_lv_prefix.as_deref(),
                zfs_pool_name.as_deref(),
                zfs_dataset_prefix.as_deref(),
                &certs_dir,
                *disable_vxlan,
                dc_id,
                hostname.as_deref(),
                node_id.as_deref(),
                &listen_interface,
                &listen_address,
                management,
                &config_path,
            )
            .await
        }

        Command::Node {
            action:
                NodeAction::ApplyDisk {
                    file,
                    apply,
                    timeout_seconds,
                    no_rebuild,
                },
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            commands::node::apply_disk_layout(&info, file, *apply, *timeout_seconds, !no_rebuild)
                .await
        }
        Command::Node {
            action:
                NodeAction::UploadImage {
                    file,
                    name,
                    format,
                    image_sha256,
                },
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            let fmt = format.as_ref().map(|f| match f {
                NodeImageFormat::Raw => "raw",
                NodeImageFormat::Qcow2 => "qcow2",
            });
            commands::node::upload_image(&info, file, name.as_deref(), fmt, image_sha256.as_deref())
                .await
        }

        Command::Pull {
            resource: PullResource::Image { uri, sha256 },
        } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            commands::image::pull(&info, uri, sha256.as_deref()).await
        }

        Command::Vault { action } => {
            let info = resolve_node(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                VaultAction::Disks => commands::vault::disks(&info).await,
                VaultAction::Install {
                    os_disk,
                    data_disk,
                    hostname,
                    no_reboot,
                } => {
                    commands::vault::install(
                        &info,
                        os_disk,
                        data_disk.as_deref(),
                        hostname.as_deref(),
                        !no_reboot,
                    )
                    .await
                }
            }
        }

        Command::Kubernetes {
            action: KubernetesAction::Apply { file, force, yes },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::apply_from_file(&info, file, *force, *yes).await
        }

        Command::Kubernetes {
            action: KubernetesAction::Get { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::get(&info, name).await
        }

        Command::Kubernetes {
            action: KubernetesAction::List,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::list(&info).await
        }

        Command::Kubernetes {
            action: KubernetesAction::Delete { name, force, yes },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::delete(&info, name, *force, *yes).await
        }

        Command::Kubernetes {
            action: KubernetesAction::Health { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::health(&info, name).await
        }

        Command::Kubernetes {
            action:
                KubernetesAction::Scale {
                    name,
                    add_control_plane,
                    add_workers,
                    remove,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            let add_cp = add_control_plane
                .clone()
                .map(|s| s.split(',').map(String::from).collect())
                .unwrap_or_default();
            let add_wk = add_workers
                .clone()
                .map(|s| s.split(',').map(String::from).collect())
                .unwrap_or_default();
            let rem = remove
                .clone()
                .map(|s| s.split(',').map(String::from).collect())
                .unwrap_or_default();
            commands::kubernetes::scale(&info, name, add_cp, add_wk, rem).await
        }

        Command::Kubernetes {
            action: KubernetesAction::Certs { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::certs(&info, name).await
        }

        Command::Kubernetes {
            action:
                KubernetesAction::RotateCa {
                    name,
                    step,
                    include_etcd,
                    kubernetes_only,
                    skip_backup,
                    yes,
                },
        } => {
            let begin = *step == commands::kubernetes::CaStep::Begin;
            if !begin && (*include_etcd || *kubernetes_only || *skip_backup) {
                fatal("--include-etcd, --kubernetes-only and --skip-backup apply to --step begin only");
            }
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::rotate_ca(
                &info,
                name,
                *step,
                begin && !*kubernetes_only,
                *skip_backup,
                *yes,
            )
            .await
        }

        Command::Kubernetes {
            action: KubernetesAction::RotateCerts { name, force, yes },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::rotate_certs(&info, name, *force, *yes).await
        }

        Command::Kubernetes {
            action: KubernetesAction::RotateEncryption { name, yes },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::rotate_encryption(&info, name, *yes).await
        }

        Command::Kubernetes {
            action: KubernetesAction::Backup { action },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                KubernetesBackupAction::Create { name } => {
                    commands::kubernetes::backup_create(&info, name).await
                }
                KubernetesBackupAction::List { name } => {
                    commands::kubernetes::backup_list(&info, name).await
                }
                KubernetesBackupAction::Delete {
                    name,
                    snapshot,
                    yes,
                } => commands::kubernetes::backup_delete(&info, name, snapshot, *yes).await,
            }
        }

        Command::Kubernetes {
            action:
                KubernetesAction::Restore {
                    name,
                    snapshot,
                    yes,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::restore(&info, name, snapshot, *yes).await
        }

        Command::Kubernetes {
            action:
                KubernetesAction::Upgrade {
                    action: KubernetesUpgradeAction::Rollback { name, yes },
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::upgrade_rollback(&info, name, *yes).await
        }

        Command::Kubernetes {
            action:
                KubernetesAction::ReplaceNode {
                    name,
                    old,
                    new,
                    yes,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::kubernetes::replace_node(&info, name, old, new, *yes).await
        }

        Command::PgCluster { action } => {
            use commands::pg_cluster::{self as pg, Verb};
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                PgClusterAction::Plan { file } => pg::plan_from_file(&info, file).await,
                PgClusterAction::Apply {
                    file,
                    confirm,
                    force,
                } => pg::apply_from_file(&info, file, *confirm, *force).await,
                PgClusterAction::List => pg::list(&info).await,
                PgClusterAction::Get { name } => pg::get(&info, name).await,
                PgClusterAction::Health { name } => pg::health(&info, name).await,
                PgClusterAction::Events { name, limit } => pg::events(&info, name, *limit).await,
                PgClusterAction::Credentials { name } => pg::credentials(&info, name).await,
                PgClusterAction::Operations { name } => pg::operations(&info, name).await,
                PgClusterAction::Operation { id } => pg::operation(&info, id).await,
                PgClusterAction::Cancel { id } => pg::cancel(&info, id).await,
                PgClusterAction::Switchover { name, to, confirm } => {
                    pg::run(
                        &info,
                        name,
                        Verb::Switchover {
                            candidate: to.clone(),
                        },
                        *confirm,
                    )
                    .await
                }
                PgClusterAction::Failover {
                    name,
                    to,
                    force,
                    confirm,
                } => {
                    pg::run(
                        &info,
                        name,
                        Verb::Failover {
                            candidate: to.clone(),
                            force: *force,
                        },
                        *confirm,
                    )
                    .await
                }
                PgClusterAction::Maintenance {
                    name,
                    state,
                    confirm,
                } => {
                    let enabled = match state.as_str() {
                        "on" => true,
                        "off" => false,
                        other => {
                            fatal(&format!("maintenance state must be on or off, got {other}"))
                        }
                    };
                    pg::run(&info, name, Verb::Maintenance { enabled }, *confirm).await
                }
                PgClusterAction::Reinit {
                    name,
                    node_id,
                    confirm,
                } => {
                    pg::run(
                        &info,
                        name,
                        Verb::Reinit {
                            node: node_id.clone(),
                        },
                        *confirm,
                    )
                    .await
                }
                PgClusterAction::Scale {
                    name,
                    add,
                    remove,
                    force,
                    confirm,
                } => {
                    pg::run(
                        &info,
                        name,
                        Verb::Scale {
                            add: add.clone(),
                            remove: remove.clone(),
                            force: *force,
                        },
                        *confirm,
                    )
                    .await
                }
                PgClusterAction::Replace {
                    name,
                    old,
                    file,
                    force,
                    confirm,
                } => {
                    pg::run(
                        &info,
                        name,
                        Verb::Replace {
                            old: old.clone(),
                            file: file.clone(),
                            force: *force,
                        },
                        *confirm,
                    )
                    .await
                }
                PgClusterAction::Upgrade {
                    name,
                    package,
                    force,
                    confirm,
                } => {
                    pg::run(
                        &info,
                        name,
                        Verb::Upgrade {
                            package: package.clone(),
                            force: *force,
                        },
                        *confirm,
                    )
                    .await
                }
                PgClusterAction::FinalizeUpgrade { name, confirm } => {
                    pg::run(&info, name, Verb::Finalize, *confirm).await
                }
                PgClusterAction::RollbackUpgrade { name, confirm } => {
                    pg::run(&info, name, Verb::Rollback, *confirm).await
                }
                PgClusterAction::Delete {
                    name,
                    force,
                    retain_data,
                    confirm,
                } => {
                    pg::run(
                        &info,
                        name,
                        Verb::Delete {
                            force: *force,
                            retain_data: *retain_data,
                        },
                        *confirm,
                    )
                    .await
                }
            }
        }

        Command::Slurm {
            action: SlurmAction::Plan { file },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::slurm::plan_from_file(&info, file).await
        }

        Command::Slurm {
            action:
                SlurmAction::DrainNode {
                    name,
                    node_id,
                    reason,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::slurm::drain_node(&info, name, node_id, reason).await
        }

        Command::Slurm {
            action: SlurmAction::ResumeNode { name, node_id },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::slurm::resume_node(&info, name, node_id).await
        }

        Command::Slurm {
            action: SlurmAction::RotateMungeKey { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::slurm::rotate_munge_key(&info, name).await
        }

        Command::SshKey {
            action: SshKeyAction::Create { name, public_key },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ssh_key::create(&info, name, public_key).await
        }
        Command::SshKey {
            action: SshKeyAction::Delete { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ssh_key::delete(&info, name).await
        }
        Command::SshKey {
            action: SshKeyAction::List,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ssh_key::list(&info).await
        }
        Command::SshKey {
            action: SshKeyAction::Get { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::ssh_key::get(&info, name).await
        }

        Command::Operator {
            action: OperatorAction::Create { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::create(&info, name).await
        }
        Command::Operator {
            action: OperatorAction::Delete { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::delete(&info, name).await
        }
        Command::Operator {
            action: OperatorAction::List,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::list(&info).await
        }
        Command::Operator {
            action: OperatorAction::Get { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::get(&info, name).await
        }
        Command::Operator {
            action: OperatorAction::IssueCert { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::issue_cert(&info, name).await
        }
        Command::Operator {
            action: OperatorAction::GrantRole { name, role },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::grant_role(&info, name, *role).await
        }
        Command::Operator {
            action: OperatorAction::RevokeRole { name, role },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::revoke_role(&info, name, *role).await
        }
        Command::Operator {
            action:
                OperatorAction::Grant {
                    name,
                    permission,
                    scope,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::grant_permission(&info, name, permission, scope).await
        }
        Command::Operator {
            action:
                OperatorAction::Revoke {
                    name,
                    permission,
                    scope,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::revoke_permission(&info, name, permission, scope).await
        }
        Command::Operator {
            action: OperatorAction::SetPassword { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::set_password(&info, name).await
        }
        Command::Operator {
            action: OperatorAction::Reset2fa { name },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::operator::reset_second_factor(&info, name).await
        }

        Command::Drain {
            resource:
                DrainResource::Node {
                    node_id,
                    target_node,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            let mut client = client::controller_client(&info)
                .await
                .unwrap_or_else(|e| fatal(&format!("{e}")));
            let resp = client
                .drain_node(client::controller_proto::DrainNodeRequest {
                    node_id: node_id.to_string(),
                    target_node: target_node.clone().unwrap_or_default(),
                })
                .await;
            match resp {
                Ok(r) => {
                    let r = r.into_inner();
                    println!("{}", r.message);
                    if r.success {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("drain had errors"))
                    }
                }
                Err(e) => Err(anyhow::anyhow!("drain failed: {e}")),
            }
        }

        Command::Migrate {
            resource:
                MigrateResource::Vm {
                    vm_id,
                    target_node,
                    allow_cold_fallback,
                    gpu,
                    nic,
                    nvme,
                    vgpu,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            let mut client =
                client::controller_client_with_timeout(&info, client::LOCAL_DISK_MOVE_TIMEOUT)
                    .await
                    .unwrap_or_else(|e| fatal(&format!("{e}")));
            let mut devices = gpu.clone();
            devices.extend(nic.clone());
            devices.extend(nvme.clone());
            let mut request = tonic::Request::new(client::controller_proto::MigrateVmRequest {
                vm_id: vm_id.to_string(),
                target_node: target_node.to_string(),
                allow_cold_fallback: *allow_cold_fallback,
                gpus: devices,
                vgpus: vgpu.clone(),
                ignore_admission_control: false,
            });
            // The channel timeout is the shorter of this header and the
            // endpoint timeout. Both are six hours so a local-disk resync
            // is not abandoned while the controller is still copying.
            request.set_timeout(client::LOCAL_DISK_MOVE_TIMEOUT);
            let resp = client.migrate_vm(request).await;
            match resp {
                Ok(r) => {
                    let r = r.into_inner();
                    println!("{} (mode={})", r.message, r.mode);
                    if r.success {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("migrate had errors"))
                    }
                }
                Err(e) => Err(anyhow::anyhow!("migrate failed: {e}")),
            }
        }

        Command::Migrate {
            resource: MigrateResource::ResetSession { vm_id, node, force },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::migrate_session::reset(&info, vm_id, node, *force).await
        }

        Command::Rotate {
            resource:
                RotateResource::Certs {
                    controller,
                    certs_dir,
                },
        } => {
            let config_path = cli
                .config
                .clone()
                .unwrap_or_else(config::default_config_path);
            let certs_path = if let Some(dir) = certs_dir {
                dir.clone()
            } else {
                config::resolve_install_certs_dir(&config_path).unwrap_or_else(|e| fatal(&e))
            };
            let info = config::resolve_controller(
                &config_path,
                &[],
                cli.insecure,
                cli.tls_server_name.as_deref(),
                cli.operator_as.as_deref(),
            )
            .ok();
            commands::certs::rotate(&certs_path, controller, info.as_ref()).await
        }
        Command::Rotate {
            resource: RotateResource::NodeCerts { node, all },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::pki::rotate_node_certs(&info, node.as_deref(), *all).await
        }
        Command::Revoke {
            resource:
                RevokeResource::Cert {
                    serial,
                    subject,
                    node,
                    reason,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::pki::revoke_certificate(
                &info,
                serial.as_deref(),
                subject.as_deref(),
                node.as_deref(),
                reason,
            )
            .await
        }
        Command::Get {
            resource:
                GetResource::Certificates {
                    node,
                    status,
                    expiring_within_days,
                },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::pki::list_certificates(
                &info,
                node.as_deref(),
                status.as_deref(),
                *expiring_within_days,
            )
            .await
        }
        Command::Get {
            resource: GetResource::PkiStatus,
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::pki::pki_status(&info).await
        }
        Command::Get {
            resource: GetResource::Crl { output },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::pki::get_crl(&info, output.as_deref()).await
        }
        Command::Get {
            resource: GetResource::MigrateSession { vm_id, node },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::migrate_session::status(&info, vm_id, node.as_deref()).await
        }
        Command::Rotate {
            resource: RotateResource::SubCa { certs_dir },
        } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            let certs_path = if let Some(dir) = certs_dir {
                dir.clone()
            } else {
                let config_path = cli
                    .config
                    .clone()
                    .unwrap_or_else(config::default_config_path);
                config::resolve_install_certs_dir(&config_path).unwrap_or_else(|e| fatal(&e))
            };
            commands::certs::rotate_sub_ca(&certs_path, &info).await
        }

        Command::Apply { file, dry_run } if commands::apply::is_multi_document(file) => {
            let documents =
                commands::apply::read_documents(file).unwrap_or_else(|e| fatal(&format!("{e:#}")));
            let classified = commands::apply::classify_documents(&documents)
                .unwrap_or_else(|e| fatal(&format!("{e:#}")));
            let bootstrap = classified
                .iter()
                .filter(|d| {
                    matches!(
                        d.local,
                        Some(commands::apply::LocalManifestKind::Cluster)
                            | Some(commands::apply::LocalManifestKind::Node)
                            | Some(commands::apply::LocalManifestKind::NodeInstall)
                    )
                })
                .count();
            if bootstrap == 0 {
                if *dry_run {
                    commands::apply::print_documents(&documents)
                } else {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::apply::apply_documents(&info, &documents, file).await
                }
            } else if bootstrap != classified.len() {
                fatal(
                    "this file mixes Cluster/Node/NodeInstall with controller resources; \
                     apply the bootstrap documents from their own file",
                )
            } else if *dry_run {
                commands::apply::print_documents(&documents)
            } else {
                // Bootstrap kinds run locally: every Cluster first (PKI and context),
                // then each NodeInstall in file order.
                let config_path = cli
                    .config
                    .clone()
                    .unwrap_or_else(config::default_config_path);
                let mut ordered: Vec<_> = classified.iter().collect();
                ordered
                    .sort_by_key(|d| d.local != Some(commands::apply::LocalManifestKind::Cluster));
                let mut outcome = Ok(());
                for doc in ordered {
                    outcome = match doc.local {
                        Some(commands::apply::LocalManifestKind::Cluster) => {
                            commands::cluster::apply_from_manifest_str(
                                &doc.content,
                                &config_path,
                                false,
                            )
                            .await
                        }
                        Some(commands::apply::LocalManifestKind::Node) => {
                            commands::node_resource::apply_from_str(&doc.content, &config_path)
                                .await
                        }
                        Some(commands::apply::LocalManifestKind::NodeInstall) => {
                            commands::node::install_from_manifest_str(&doc.content, &config_path)
                                .await
                        }
                        Some(commands::apply::LocalManifestKind::NixConfig) => {
                            unreachable!("NixConfig is a controller resource")
                        }
                        None => unreachable!("every document is a local kind"),
                    };
                    if outcome.is_err() {
                        break;
                    }
                }
                outcome
            }
        }

        Command::Apply { file, dry_run } => {
            // Read + parse the manifest exactly once, then dispatch on the
            // classified kind. Cluster / NodeInstall manifests are bootstrap
            // resources and must NEVER be routed through the controller path
            // — including in `--dry-run`, where resolving a controller would
            // fail spuriously even though the local handler is what we want
            // to invoke.
            let classified = commands::apply::classify_manifest(file)
                .unwrap_or_else(|e| fatal(&format!("{e:#}")));
            if classified.kind.is_none() {
                fatal("manifest has no kind: field; operator Nix must use kind: NixConfig");
            }
            match classified.local {
                Some(commands::apply::LocalManifestKind::Cluster) => {
                    let config_path = cli
                        .config
                        .clone()
                        .unwrap_or_else(config::default_config_path);
                    commands::cluster::apply_from_manifest(file, &config_path, *dry_run).await
                }
                Some(commands::apply::LocalManifestKind::Node) => {
                    if *dry_run {
                        println!("--- dry run ---");
                        print!("{}", classified.content);
                        println!("--- end ---");
                        Ok(())
                    } else {
                        let config_path = cli
                            .config
                            .clone()
                            .unwrap_or_else(config::default_config_path);
                        commands::node_resource::apply_from_file(file, &config_path).await
                    }
                }
                Some(commands::apply::LocalManifestKind::NodeInstall) => {
                    if *dry_run {
                        println!("--- dry run ---");
                        print!("{}", classified.content);
                        println!("--- end ---");
                        Ok(())
                    } else {
                        let config_path = cli
                            .config
                            .clone()
                            .unwrap_or_else(config::default_config_path);
                        commands::node::install_from_manifest(file, &config_path).await
                    }
                }
                Some(commands::apply::LocalManifestKind::NixConfig) => {
                    if *dry_run {
                        println!("--- dry run ---");
                        print!("{}", classified.content);
                        println!("--- end ---");
                        Ok(())
                    } else {
                        let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                        commands::apply::apply(&info, file, false).await
                    }
                }
                None => {
                    if *dry_run {
                        // Remote manifests: dry-run only prints YAML; do not
                        // resolve the controller (bootstrap may not have one yet).
                        println!("--- dry run ---");
                        print!("{}", classified.content);
                        println!("--- end ---");
                        Ok(())
                    } else {
                        let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                        commands::apply::apply(&info, file, false).await
                    }
                }
            }
        }

        Command::Diff { file } => {
            let classified = commands::apply::classify_manifest(file)
                .unwrap_or_else(|e| fatal(&format!("{e:#}")));
            match classified.kind.as_deref().map(str::to_ascii_lowercase) {
                Some(ref k)
                    if matches!(k.as_str(), "disklayout" | "disk-layout" | "disk_layout") =>
                {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::disk_layout::diff_from_file(&info, file).await
                }
                Some(ref k)
                    if matches!(k.as_str(), "cephcluster" | "ceph-cluster" | "ceph_cluster") =>
                {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::ceph_cluster::plan_from_file(&info, file).await
                }
                Some(ref k) if k == "node" => {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::node_resource::diff_from_file(&info, file).await
                }
                Some(ref k)
                    if matches!(k.as_str(), "slurmcluster" | "slurm-cluster" | "slurm_cluster") =>
                {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::slurm::plan_from_file(&info, file).await
                }
                Some(ref k)
                    if matches!(k.as_str(), "nixconfig" | "nix-config" | "nix_config") =>
                {
                    let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                    commands::nix_config::plan_from_file(&info, file).await
                }
                Some(other) => fatal(&format!(
                    "kctl diff currently supports kind: DiskLayout, CephCluster, SlurmCluster, Node, or NixConfig (got {other})"
                )),
                None => fatal(
                    "manifest has no kind: field; operator Nix must use kind: NixConfig",
                ),
            }
        }

        Command::Version { server } => {
            println!("kctl {VERSION}");
            if *server {
                let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
                let mut client = client::controller_client(&info)
                    .await
                    .unwrap_or_else(|e| fatal(&e.to_string()));
                let resp = client
                    .get_api_info(api_proto::GetApiInfoRequest {})
                    .await
                    .unwrap_or_else(|e| fatal(&e.to_string()))
                    .into_inner();
                let client_ver = kcore_api::ProductVersion::parse(VERSION)
                    .unwrap_or_else(|_| kcore_api::ProductVersion::new(0, 9, 1));
                let server_ver = kcore_api::ProductVersion::parse(&resp.product_version)
                    .unwrap_or_else(|_| kcore_api::ProductVersion::new(0, 0, 0));
                let in_window = kcore_api::in_window(server_ver, client_ver);
                println!("server {}", resp.product_version);
                println!("api-generation {}", resp.api_generation);
                println!(
                    "peer-window {} .. {}",
                    resp.min_peer_version, resp.max_peer_version
                );
                println!(
                    "this-client {}",
                    if in_window {
                        "in-window"
                    } else {
                        "OUT-OF-WINDOW"
                    }
                );
            }
            Ok(())
        }
        Command::ApiInfo => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            let mut client = client::controller_client(&info)
                .await
                .unwrap_or_else(|e| fatal(&e.to_string()));
            let resp = client
                .get_api_info(api_proto::GetApiInfoRequest {})
                .await
                .unwrap_or_else(|e| fatal(&e.to_string()))
                .into_inner();
            println!("productVersion: {}", resp.product_version);
            println!("apiGeneration: {}", resp.api_generation);
            println!("minPeerVersion: {}", resp.min_peer_version);
            println!("maxPeerVersion: {}", resp.max_peer_version);
            println!("features:");
            for f in &resp.features {
                println!("  - {} (since {}, {})", f.id, f.since, f.stability);
            }
            println!("deprecations:");
            for d in &resp.deprecations {
                if d.permanent {
                    println!("  - {} -> {} (permanent)", d.symbol, d.replacement);
                } else {
                    println!(
                        "  - {} -> {} (removed-in {})",
                        d.symbol, d.replacement, d.removed_in
                    );
                }
            }
            println!("kinds:");
            for k in &resp.kinds {
                println!("  - {} [{}]", k.kind, k.api_versions.join(", "));
            }
            Ok(())
        }
        Command::Console { name } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            commands::vm::console(&info, name).await
        }
        Command::Workload { action } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                WorkloadAction::Create {
                    kind,
                    name,
                    image,
                    cpu,
                    memory,
                    network,
                    target_node,
                    storage_backend,
                    storage_size_bytes,
                } => {
                    let memory_bytes = match client::parse_size_bytes(memory) {
                        Ok(v) => v,
                        Err(e) => fatal(&format!("invalid --memory value: {e}")),
                    };
                    let storage_backend = match storage_backend {
                        StorageBackend::Filesystem => {
                            client::controller_proto::StorageBackendType::Filesystem as i32
                        }
                        StorageBackend::Lvm => {
                            client::controller_proto::StorageBackendType::Lvm as i32
                        }
                        StorageBackend::Zfs => {
                            client::controller_proto::StorageBackendType::Zfs as i32
                        }
                        StorageBackend::Ceph => {
                            client::controller_proto::StorageBackendType::Ceph as i32
                        }
                    };
                    commands::workload::create(
                        &info,
                        kind,
                        name,
                        image.as_deref(),
                        *cpu,
                        memory_bytes,
                        network.as_deref(),
                        target_node.as_deref(),
                        storage_backend,
                        *storage_size_bytes,
                    )
                    .await
                }
                WorkloadAction::List { kind, target_node } => {
                    commands::workload::list(&info, kind, target_node.as_deref()).await
                }
                WorkloadAction::Get {
                    kind,
                    id,
                    target_node,
                } => commands::workload::get(&info, kind, id, target_node.as_deref()).await,
                WorkloadAction::Delete {
                    kind,
                    id,
                    target_node,
                } => commands::workload::delete(&info, kind, id, target_node.as_deref()).await,
                WorkloadAction::Start {
                    kind,
                    id,
                    target_node,
                } => {
                    commands::workload::set_state(&info, kind, id, true, target_node.as_deref())
                        .await
                }
                WorkloadAction::Stop {
                    kind,
                    id,
                    target_node,
                } => {
                    commands::workload::set_state(&info, kind, id, false, target_node.as_deref())
                        .await
                }
            }
        }
        Command::SecurityGroup { action } => {
            let info = resolve_controller(&cli).unwrap_or_else(|e| fatal(&e));
            match action {
                SecurityGroupAction::Create { file } => {
                    commands::security_group::create_from_file(&info, file).await
                }
                SecurityGroupAction::Apply { file } => {
                    commands::security_group::apply_from_file(&info, file).await
                }
                SecurityGroupAction::List => commands::security_group::list(&info).await,
                SecurityGroupAction::Get { name } => {
                    commands::security_group::get(&info, name).await
                }
                SecurityGroupAction::Delete { name } => {
                    commands::security_group::delete(&info, name).await
                }
                SecurityGroupAction::Attach {
                    name,
                    kind,
                    target,
                    target_node,
                    interface,
                    allow_lockout,
                } => {
                    commands::security_group::attach(
                        &info,
                        name,
                        kind,
                        target,
                        target_node.as_deref(),
                        interface.as_deref(),
                        *allow_lockout,
                    )
                    .await
                }
                SecurityGroupAction::Detach {
                    name,
                    kind,
                    target,
                    target_node,
                } => {
                    commands::security_group::detach(
                        &info,
                        name,
                        kind,
                        target,
                        target_node.as_deref(),
                    )
                    .await
                }
            }
        }
    };

    if let Err(e) = result {
        eprintln!("Error: {e:#}");
        process::exit(1);
    }
}

fn fatal(msg: &str) -> ! {
    eprintln!("Error: {msg}");
    process::exit(1);
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn kubernetes(args: &[&str]) -> KubernetesAction {
        let argv = ["kctl", "kubernetes"].iter().chain(args).copied();
        match Cli::try_parse_from(argv).expect("parse").command {
            Command::Kubernetes { action } => action,
            _ => panic!("not a kubernetes command"),
        }
    }

    #[test]
    fn kubernetes_apply_and_delete_take_yes() {
        for flag in ["--yes", "-y", "--confirm"] {
            assert!(matches!(
                kubernetes(&["apply", "-f", "c.yaml", flag]),
                KubernetesAction::Apply { yes: true, .. }
            ));
            assert!(matches!(
                kubernetes(&["delete", "c", flag]),
                KubernetesAction::Delete {
                    yes: true,
                    force: false,
                    ..
                }
            ));
        }
        assert!(matches!(
            kubernetes(&["apply", "-f", "c.yaml"]),
            KubernetesAction::Apply { yes: false, .. }
        ));
    }

    #[test]
    fn kubernetes_day_two_commands_parse() {
        assert!(matches!(
            kubernetes(&["certs", "c"]),
            KubernetesAction::Certs { .. }
        ));
        assert!(matches!(
            kubernetes(&["rotate-certs", "c", "--force", "--yes"]),
            KubernetesAction::RotateCerts {
                force: true,
                yes: true,
                ..
            }
        ));
        assert!(matches!(
            kubernetes(&["rotate-encryption", "c", "--yes"]),
            KubernetesAction::RotateEncryption { yes: true, .. }
        ));
        assert!(matches!(
            kubernetes(&[
                "rotate-ca",
                "c",
                "--step",
                "begin",
                "--kubernetes-only",
                "--yes"
            ]),
            KubernetesAction::RotateCa {
                step: commands::kubernetes::CaStep::Begin,
                kubernetes_only: true,
                include_etcd: false,
                skip_backup: false,
                yes: true,
                ..
            }
        ));
        assert!(matches!(
            kubernetes(&["rotate-ca", "c", "--step", "reissue"]),
            KubernetesAction::RotateCa {
                step: commands::kubernetes::CaStep::Reissue,
                yes: false,
                ..
            }
        ));
        assert!(matches!(
            kubernetes(&["rotate-ca", "c", "--step", "retire", "-y"]),
            KubernetesAction::RotateCa {
                step: commands::kubernetes::CaStep::Retire,
                yes: true,
                ..
            }
        ));
        assert!(matches!(
            kubernetes(&[
                "rotate-ca",
                "c",
                "--step",
                "begin",
                "--include-etcd",
                "--skip-backup"
            ]),
            KubernetesAction::RotateCa {
                include_etcd: true,
                skip_backup: true,
                ..
            }
        ));
        for bad in [
            &["rotate-ca", "c"][..],
            &["rotate-ca", "c", "--step", "flip"],
            &[
                "rotate-ca",
                "c",
                "--step",
                "begin",
                "--include-etcd",
                "--kubernetes-only",
            ],
        ] {
            let mut argv = vec!["kctl", "kubernetes"];
            argv.extend_from_slice(bad);
            assert!(Cli::try_parse_from(argv).is_err(), "{bad:?} must not parse");
        }
        assert!(matches!(
            kubernetes(&["rotate-certs", "c"]),
            KubernetesAction::RotateCerts {
                force: false,
                yes: false,
                ..
            }
        ));
        assert!(matches!(
            kubernetes(&["backup", "create", "c"]),
            KubernetesAction::Backup {
                action: KubernetesBackupAction::Create { .. }
            }
        ));
        assert!(matches!(
            kubernetes(&["backup", "list", "c"]),
            KubernetesAction::Backup {
                action: KubernetesBackupAction::List { .. }
            }
        ));
        assert!(matches!(
            kubernetes(&["backup", "delete", "c", "snap-1", "-y"]),
            KubernetesAction::Backup {
                action: KubernetesBackupAction::Delete { yes: true, .. }
            }
        ));
        match kubernetes(&["restore", "c", "--snapshot", "snap-1"]) {
            KubernetesAction::Restore { snapshot, .. } => assert_eq!(snapshot, "snap-1"),
            _ => panic!("not restore"),
        }
        assert!(matches!(
            kubernetes(&["upgrade", "rollback", "c", "--yes"]),
            KubernetesAction::Upgrade {
                action: KubernetesUpgradeAction::Rollback { yes: true, .. }
            }
        ));
        match kubernetes(&["replace-node", "c", "--old", "node-1", "--new", "node-2"]) {
            KubernetesAction::ReplaceNode { old, new, .. } => {
                assert_eq!((old.as_str(), new.as_str()), ("node-1", "node-2"));
            }
            _ => panic!("not replace-node"),
        }
        assert!(Cli::try_parse_from(["kctl", "kubernetes", "restore", "c"]).is_err());
        assert!(
            Cli::try_parse_from(["kctl", "kubernetes", "replace-node", "c", "--old", "a"]).is_err()
        );
    }
}
