export type ResourceKind = {
  id: string;
  yamlKind: string;
  title: string;
  summary: string;
  mutable: string[];
  immutable: string[];
};

export const KINDS: ResourceKind[] = [
  {
    id: "cluster",
    yamlKind: "Cluster",
    title: "Cluster context",
    summary:
      "Creates a cluster CA, a controller certificate, and a client certificate, then saves the context. Later calls dial the controller with that material.",
    mutable: [],
    immutable: ["controller"],
  },
  {
    id: "vm",
    yamlKind: "VM",
    title: "Virtual machine",
    summary: "Declarative VM. Re-applying updates cpu, memory, and desired power state. Disk, NIC, image, and SSH key changes require a replacement.",
    mutable: ["cpu", "memoryBytes", "desiredState", "gpus", "vgpus"],
    immutable: [
      "pciDevices",
      "network",
      "extraNetworks",
      "imageUrl",
      "imageSha256",
      "imagePath",
      "imageFormat",
      "storageBackend",
      "storageSizeBytes",
      "targetNode",
      "sshKeys",
      "sshPublicKeys",
      "cloudInitUserData",
    ],
  },
  {
    id: "network",
    yamlKind: "Network",
    title: "Network",
    summary: "NAT, bridge, or VXLAN network. Every field is immutable in v1, so a change means delete and create.",
    mutable: [],
    immutable: ["type", "externalIp", "gatewayIp", "internalNetmask", "vlanId", "targetNode"],
  },
  {
    id: "ssh-key",
    yamlKind: "SshKey",
    title: "SSH key",
    summary: "Named SSH public key the controller can inject into a VM.",
    mutable: [],
    immutable: ["publicKey"],
  },
  {
    id: "slurm-cluster",
    yamlKind: "SlurmCluster",
    title: "Slurm cluster",
    summary:
      "Slurm host services on disjoint kcoreOS nodes: slurmctld, slurmdbd, slurmd, and login roles. Compute members are cordoned so the VM scheduler leaves them to slurmd. One node belongs to at most one cluster.",
    mutable: ["compute", "partitions", "users", "storage", "extraConfig", "accounting", "backupController", "gres", "reserve"],
    immutable: ["clusterName", "controller.nodeId"],
  },
  {
    id: "postgresql",
    yamlKind: "Postgresql",
    title: "PostgreSQL database",
    summary:
      "One database from the NixOS postgresql package (services.postgresql). v1 is a single database per node, reached through the local Unix socket. port can change; package, database, and targetNode cannot.",
    mutable: ["port"],
    immutable: ["database", "package", "targetNode"],
  },
  {
    id: "postgresql-cluster",
    yamlKind: "PostgresqlCluster",
    title: "PostgreSQL cluster",
    summary:
      "One PostgreSQL primary and streaming standbys on kcoreOS nodes, each with an etcd voter. Patroni decides automatic failover. Apply confirms the rollout. Package major, members, VIP, and replication mode stay fixed after create except through the dedicated scale/replace/upgrade RPCs.",
    mutable: ["parameters", "roles", "databases", "clientNetworks"],
    immutable: ["package", "members", "replication.mode", "vip"],
  },
  {
    id: "container",
    yamlKind: "Container",
    title: "Container",
    summary: "OCI container workload managed by kcore-containerd. Image, command, env, ports, volumes, restartPolicy, resources, labels, registryCredential, and desiredState are mutable (applied by re-creating while keeping volumes).",
    mutable: ["desiredState", "image", "command", "env", "ports", "restartPolicy", "maxRetries", "volumes", "cpus", "memoryBytes", "labels", "registryCredential"],
    immutable: ["network"],
  },
  {
    id: "registry-credential",
    yamlKind: "RegistryCredential",
    title: "Registry credential",
    summary: "Encrypted OCI registry credential stored on the controller and replicated across HA controllers. Never returned by read APIs.",
    mutable: ["server", "username", "password"],
    immutable: [],
  },
  {
    id: "volume",
    yamlKind: "Volume",
    title: "Volume",
    summary: "Detached Ceph data volume. Attach only to a stopped VM.",
    mutable: [],
    immutable: ["sizeBytes", "encrypt", "fromSnapshot"],
  },
  {
    id: "volume-snapshot",
    yamlKind: "VolumeSnapshot",
    title: "Volume snapshot",
    summary: "Crash-consistent snapshot of a volume.",
    mutable: [],
    immutable: ["volume"],
  },
  {
    id: "snapshot-policy",
    yamlKind: "SnapshotPolicy",
    title: "Snapshot policy",
    summary: "Scheduled snapshots and retention for a VM or a single volume.",
    mutable: ["schedule", "keep", "disabled"],
    immutable: ["vm", "volume"],
  },
  {
    id: "security-group",
    yamlKind: "SecurityGroup",
    title: "Security group",
    summary: "Firewall rules and attachments. Re-applying reconciles the attachment set.",
    mutable: ["description", "rules", "chains", "attachments"],
    immutable: ["name"],
  },
  {
    id: "disk-layout",
    yamlKind: "DiskLayout",
    title: "Disk layout",
    summary: "Day-2 disk layout reconciled by the controller. Plan runs ClassifyDiskLayout before apply. Deleting the resource leaves the node disks alone.",
    mutable: ["layoutNix", "diskLayout"],
    immutable: ["nodeId"],
  },
  {
    id: "ceph-cluster",
    yamlKind: "CephCluster",
    title: "Ceph cluster",
    summary:
      "Ceph cluster spec. publicNetwork and clusterNetwork are required for managed clusters. Optional: pools, erasureProfiles (k, m, plugin, stripeUnit), ecOptimizationsDefault, recovery, msMode, imageFeatures, cachePolicy, lostMembers, and per-node role/weight/deviceClass. Pool flags: allowEcOptimizations, allowEcOverwrites, bulk, pgAutoscaleMode, compressionAlgorithm, targetSizeBytes, targetSizeRatioBp. external supports generic Ceph or provider=croit with uiUrl, clients, and croit apiUrl/tokenFile/access. Status carries typed health (quorum, OSDs, PG states, flags). See docs/ceph-lifecycle.md for which fields the reconciler acts on.",
    mutable: [
      "size",
      "minSize",
      "nodes",
      "pools",
      "erasureProfiles",
      "ecOptimizationsDefault",
      "recovery",
      "msMode",
      "imageFeatures",
      "cachePolicy",
      "lostMembers",
      "external.uiUrl",
      "external.clients",
      "external.monHosts",
      "external.pool",
      "external.clientName",
      "external.croit.apiUrl",
      "external.croit.tokenFile",
      "external.croit.access",
    ],
    immutable: ["publicNetwork", "clusterNetwork", "fsid", "encryptOsds", "external.mode", "external.provider"],
  },
  {
    id: "shared-filesystem",
    yamlKind: "SharedFilesystem",
    title: "Shared filesystem",
    summary: "CephFS filesystem. Requires an existing Ceph cluster.",
    mutable: ["quotaBytes", "clients"],
    immutable: ["cephCluster"],
  },
  {
    id: "object-store",
    yamlKind: "ObjectStore",
    title: "Object store",
    summary: "RGW object store on a Ceph cluster. members is the list of node ids that run the gateway.",
    mutable: ["port", "tls", "members"],
    immutable: ["cephCluster"],
  },
  {
    id: "ingress-gateway",
    yamlKind: "IngressGateway",
    title: "Ingress gateway",
    summary:
      "HTTPS gateway (Caddy + Coraza WAF) on one or two nodes. Applying it enables the service on those nodes through a NixOS rebuild. Needs a public listener address, an ACME email, and port 80 for HTTP-01.",
    mutable: ["nodes", "listeners", "highAvailability", "tls", "defaultWafPolicy", "rateLimit", "accessLog", "kubernetes"],
    immutable: ["name"],
  },
  {
    id: "ingress-route",
    yamlKind: "IngressRoute",
    title: "Ingress route",
    summary:
      "Hostnames and paths mapped to VM, external, or Kubernetes backends, or a TCP/SNI route. Plan validates against the cluster and renders the gateway configuration. Start with the WAF in detect mode.",
    mutable: ["hosts", "paths", "port", "backends", "proxyProtocol", "rateLimit", "waf", "headers", "redirectHttp", "tls"],
    immutable: ["name", "gateway", "kind"],
  },
  {
    id: "waf-policy",
    yamlKind: "WafPolicy",
    title: "WAF policy",
    summary: "OWASP Core Rule Set through Coraza: paranoia level, thresholds, IP lists, custom rules. New policies should start with engine detect.",
    mutable: ["engine", "crs", "requestBodyLimitBytes", "responseBodyInspection", "ipAllowList", "ipDenyList", "customRules", "audit"],
    immutable: ["name"],
  },
  {
    id: "mail-server",
    yamlKind: "MailServer",
    title: "Mail server",
    summary:
      "Stalwart mail server on one kcoreOS node. Spec covers hostname, ACME, ManageSieve and the loopback HTTP port. Domains and accounts live in Stalwart. Pass adminSecret once; it is written outside the Nix store and never stored in the controller database.",
    mutable: ["hostname", "extraHostnames", "acme", "httpPort", "manageSieve", "adminSecret"],
    immutable: ["name", "node"],
  },
  {
    id: "image",
    yamlKind: "Image",
    title: "Node image",
    summary: "Boot image cached on a node. Read lists ListImages on each ready node. Images are not created through the controller.",
    mutable: [],
    immutable: ["name", "path"],
  },
  {
    id: "cluster-update",
    yamlKind: "ClusterUpdate",
    title: "Cluster update",
    summary:
      "Rolling NixOS update. Plan resolves nodes and blockers. Apply creates the update. Destroy cancels a non-terminal update and keeps history. Strategy canary updates one worker first and soaks it (canarySoakSeconds, canaryNode) while the controllers compare it with its peers; kcore_operation promote-update ends the soak early. To move the whole cluster to a release, use kcore_operation set-version.",
    mutable: [],
    immutable: ["version", "flakeRef", "flakeRev"],
  },
  {
    id: "kubernetes-cluster",
    yamlKind: "KubernetesCluster",
    title: "Kubernetes cluster",
    summary:
      "Kubernetes on kcoreOS nodes with Cilium. Apply creates the cluster, or updates it when it exists: adding or removing nodes changes membership, and changing version upgrades it in place one node at a time. An empty version means the release's pinned Kubernetes. Skipping a minor version or downgrading needs force: true. Plan runs node preflight checks and lists blocking issues before any node is rebuilt.",
    mutable: ["workerNodes", "controlPlaneNodes", "cilium", "highAvailability", "localProvisioner", "scheduleOnControlPlane", "version"],
    immutable: ["clusterCidr", "serviceCidr", "clusterDns", "apiServerEndpoint", "cni"],
  },
  {
    id: "object-user",
    yamlKind: "ObjectUser",
    title: "Object store user",
    summary:
      "RGW user on an ObjectStore. Creation is not available here: the secret is returned once and this server redacts secrets, so run kctl create object-user NAME --store STORE. Remove a user with the delete-object-user operation.",
    mutable: [],
    immutable: ["name", "store"],
  },
  {
    id: "operator",
    yamlKind: "Operator",
    title: "Operator",
    summary:
      "Named human operator with RBAC roles (read-only, vm-admin, cluster-admin, backup-operator). Apply creates the operator and grants the listed roles. Issuing the client certificate stays in kctl so the private key never passes through the model.",
    mutable: ["roles"],
    immutable: ["name"],
  },
  {
    id: "node",
    yamlKind: "Node",
    title: "Node",
    summary:
      "Physical node inventory and day-2 management configuration (kind: Node). Plan and apply update mutable fields (dcId, management.address on agent-only nodes, ssh, network.interfaces) via PlanNodeSpec/ApplyNodeSpec. Use install-node to install a controller or agent from the live ISO, or approve-node, reject-node, cordon-node, drain-node, reboot-node, and rotate-node-certs operations. Delete removes an empty node and revokes its certificates.",
    mutable: ["dcId", "management.address", "ssh", "network.interfaces"],
    immutable: ["nodeId", "hostname", "disks", "storage", "controller"],
  },
  {
    id: "nix-config",
    yamlKind: "NixConfig",
    title: "Nix configuration",
    summary:
      "Operator-owned NixOS fragment applied to selected nodes. The fragment, selector, parameters, dependencies, readiness checks, rollout, and secret file names are mutable. Secret file content must be applied with kctl and is never returned.",
    mutable: ["selector", "nix", "params", "dependsOn", "ready", "rollout", "secretFiles"],
    immutable: ["name"],
  },
  {
    id: "gpus",
    yamlKind: "Gpus",
    title: "GPUs and PCI devices",
    summary: "Read-only inventory. A name filters to one node. Rows include vGPU slices, the bound profile, and the profiles the card can create.",
    mutable: [],
    immutable: ["nodeId"],
  },
  {
    id: "node-vgpu",
    yamlKind: "NodeVgpu",
    title: "vGPU host",
    summary:
      "Turns one node into a vGPU host. vendor is nvidia (default), intel, or amd. NVIDIA stages the Virtual GPU Manager; Intel (xe) and AMD (GIM) split the card into numVfs SR-IOV slices named like intel-2vf or radeon-4vf. Apply pushes the Nix configuration and reports when a reboot is required. Delete disables the host.",
    mutable: ["vendor", "hostCards", "numVfs", "managerUrl", "managerSha256", "managerFile", "managerVersion"],
    immutable: ["nodeId"],
  },
];

const BY_ID = new Map(KINDS.map((kind) => [kind.id, kind]));
const BY_YAML = new Map(KINDS.map((kind) => [kind.yamlKind.toLowerCase(), kind]));

export function findKind(value: string | undefined | null): ResourceKind | undefined {
  if (!value) return undefined;
  const key = value.trim().toLowerCase().replaceAll("_", "-");
  return BY_ID.get(key) ?? BY_YAML.get(key.replaceAll("-", ""));
}

export function kindIds(): string[] {
  return KINDS.map((kind) => kind.id);
}
