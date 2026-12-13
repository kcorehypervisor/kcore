import { parse as parseYaml } from "yaml";
import { findKind, kindIds, type ResourceKind } from "./catalog.js";
import { isBlank } from "./names.js";

export type Question = {
  id: string;
  prompt: string;
  why: string;
  required: boolean;
  choices?: string[];
  example?: string;
};

export type Advice = {
  kind: string | null;
  ready: boolean;
  blocking: Question[];
  recommended: Question[];
  warnings: string[];
  askTheUser: string;
  nextTool: "kcore_advise" | "kcore_plan";
};

export type Desired = {
  kind: ResourceKind;
  name?: string;
  spec: Record<string, unknown>;
  manifest?: string;
};

const INTENT: Array<[RegExp, string]> = [
  [/\bvirtual machines?\b|\bvms?\b/i, "vm"],
  [/\bnetworks?\b|\bvxlan\b|\bbridge\b/i, "network"],
  [/\bssh keys?\b/i, "ssh-key"],
  [/\bpostgres(?:ql)?\s+clusters?\b|\bpatroni\b|\bpg-cluster\b/i, "postgresql-cluster"],
  [/\bpostgres(?:ql)?\b/i, "postgresql"],
  [/\bslurm\b|\bhpc\b/i, "slurm-cluster"],
  [/\bkubernetes\b|\bk8s\b/i, "kubernetes-cluster"],
  [/\bobject users?\b/i, "object-user"],
  [/\boperators?\b/i, "operator"],
  [/\bregistry\s+credentials?\b/i, "registry-credential"],
  [/\bcontainers?\b/i, "container"],
  [/\bvolumes?\b/i, "volume"],
  [/\bsnapshot polic/i, "snapshot-policy"],
  [/\bsnapshots?\b/i, "volume-snapshot"],
  [/\bsecurity groups?\b|\bfirewall\b/i, "security-group"],
  [/\bdisk layouts?\b|\bdisko\b/i, "disk-layout"],
  [/\bceph\b/i, "ceph-cluster"],
  [/\bcephfs\b|\bshared filesystems?\b/i, "shared-filesystem"],
  [/\bobject stores?\b|\brgw\b|\bs3\b/i, "object-store"],
  [/\bwaf polic(?:y|ies)\b/i, "waf-policy"],
  [/\bingress routes?\b/i, "ingress-route"],
  [/\bingress gateways?\b|\bhttps load balancer\b/i, "ingress-gateway"],
  [/\bmail servers?\b|\bstalwart\b|\bsmtp\b|\bimap\b/i, "mail-server"],
  [/\bcluster updates?\b|\brolling update\b/i, "cluster-update"],
  [/\bnix configs?\b|\bnixos fragments?\b|\boperator nix\b/i, "nix-config"],
  [/\bvgpu hosts?\b|\bnode vgpu\b/i, "node-vgpu"],
  [/\bclusters?\b|\bcontext\b|\bbootstrap\b/i, "cluster"],
];

export function inferKind(intent: string | undefined): string | undefined {
  if (!intent) return undefined;
  const hits = new Set<string>();
  for (const [pattern, id] of INTENT) {
    if (pattern.test(intent)) hits.add(id);
  }
  if (hits.size > 1) hits.delete("cluster");
  if (hits.size !== 1) return undefined;
  return [...hits][0];
}

function str(spec: Record<string, unknown>, key: string): string {
  const value = spec[key];
  return typeof value === "string" ? value.trim() : "";
}

function question(
  id: string,
  prompt: string,
  why: string,
  required: boolean,
  extra?: Pick<Question, "choices" | "example">,
): Question {
  return { id, prompt, why, required, ...extra };
}

function missing(spec: Record<string, unknown>, key: string): boolean {
  return isBlank(spec[key]);
}

function everyCardHasCount(spec: Record<string, unknown>): boolean {
  const cards = Array.isArray(spec.hostCards) ? spec.hostCards : typeof spec.hostCards === "string" ? [spec.hostCards] : [];
  return cards.length > 0 && cards.every((card) => /=\s*[1-9]\d*\s*$/.test(String(card)));
}

export function questionsFor(kind: ResourceKind, spec: Record<string, unknown>): Question[] {
  switch (kind.id) {
    case "cluster":
      return [
        question(
          "controller",
          "What is the controller address (host:port)?",
          "The MCP generates a CA and a client certificate for this address, then dials it over mTLS.",
          missing(spec, "controller"),
          { example: "10.0.0.10:9090" },
        ),
        question(
          "name",
          "What should the local context be called?",
          "The context name selects this cluster in ~/.kcore/config. 'default' is fine for a single cluster.",
          false,
          { example: "default" },
        ),
        question(
          "force",
          "Overwrite existing certificates for this context?",
          "Overwriting replaces the trust root. Existing controllers and nodes that use the current certificates will need new material.",
          false,
          { choices: ["no", "yes"] },
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "vm":
      return vmQuestions(spec);
    case "gpus":
      return [
        question(
          "name",
          "Which node should the GPU inventory come from?",
          "Leave it empty to list every node. The rows include vGPU slices and the profiles each card can create.",
          false,
          { example: "node-193" },
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "node-vgpu": {
      const vendor = String(spec.vendor ?? "nvidia").toLowerCase();
      const nvidia = vendor === "nvidia";
      return [
        question(
          "nodeId",
          "Which node should become the vGPU host?",
          nvidia ? "The node must already report the vgpuManagerRun feature." : "The node must already report the vgpuVendor feature.",
          missing(spec, "nodeId") && missing(spec, "name"),
          { example: "node-193" },
        ),
        question(
          "vendor",
          "Which card vendor: nvidia, intel, or amd?",
          "nvidia uses the licensed Virtual GPU Manager. intel (xe driver, for example Arc Pro B50/B70) and amd (GIM driver, for example Radeon Pro V710) split the card with SR-IOV and hand each virtual function to a VM through vfio-pci.",
          false,
          { example: "nvidia" },
        ),
        question(
          "hostCards",
          "Which physical functions stay on the host driver?",
          "Use the PCI address from kcore_read kind gpus, for example 0000:61:00.0.",
          missing(spec, "hostCards"),
          { example: "0000:61:00.0" },
        ),
        question(
          "numVfs",
          "How many virtual functions should each card expose?",
          "Every slice of a card gets an equal share. An Arc Pro B50 supports 2, a B70 supports 4, and a V710 supports 1 to 12. Give one card its own count as ADDRESS=N in hostCards. NVIDIA accepts 0 for every function the card supports.",
          !nvidia && missing(spec, "numVfs") && !everyCardHasCount(spec),
          { example: nvidia ? "0" : "2" },
        ),
        ...(nvidia
          ? [
              question(
                "managerUrl",
                "Where can the node download the Virtual GPU Manager .run file?",
                "An http or https URL. The node checks the SHA256 before adding the file to the Nix store.",
                missing(spec, "managerUrl"),
              ),
              question("managerSha256", "What is the SHA256 of that .run file?", "A mismatch refuses the stage.", missing(spec, "managerSha256")),
              question(
                "managerFile",
                "What is the installer filename?",
                "The filename must end in .run and must not contain a slash.",
                missing(spec, "managerFile"),
                { example: "NVIDIA-Linux-x86_64-595.91.04-vgpu-kvm-aie.run" },
              ),
            ]
          : []),
      ].filter((item) => item.required || missing(spec, item.id));
    }
    case "network":
      return [
        question("name", "What should the network be called?", "VMs attach to this name.", missing(spec, "name"), {
          example: "frontend",
        }),
        question(
          "type",
          "Which network type: nat, bridge, or vxlan?",
          "nat hides guests behind one address. bridge puts them on a physical LAN. vxlan is the cross-host overlay.",
          missing(spec, "type"),
          { choices: ["nat", "bridge", "vxlan"] },
        ),
        question(
          "externalIp",
          "Which external IP should this network use?",
          "NAT and DNAT use this address. Bridge networks use an address on the LAN.",
          missing(spec, "externalIp"),
          { example: "203.0.113.10" },
        ),
        question(
          "gatewayIp",
          "Which gateway IP should the bridge use?",
          "This is the address guests use as their default gateway.",
          missing(spec, "gatewayIp"),
          { example: "10.240.10.1" },
        ),
        question(
          "internalNetmask",
          "What is the internal netmask?",
          "Defaults to 255.255.255.0 when you accept defaults.",
          false,
          { example: "255.255.255.0" },
        ),
        question(
          "eastWestFirewall",
          "Drop VM-to-VM traffic on this bridge?",
          "Leaves the gateway and DHCP reachable and drops the rest unless a security group allows it.",
          false,
          { choices: ["no", "yes"] },
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "ssh-key":
      return [
        question("name", "What should this SSH key be called?", "VMs refer to the key by this name.", missing(spec, "name")),
        question(
          "publicKey",
          "Paste the SSH public key.",
          "The controller stores the public key and can inject it into cloud-init. The private key stays with the operator.",
          missing(spec, "publicKey"),
          { example: "ssh-ed25519 AAAA... operator@host" },
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "slurm-cluster":
      return [
        question(
          "controller",
          "Which node runs slurmctld, and what are its management address and interface?",
          "The controller host stays out of compute unless the operator explicitly opts in.",
          !spec.controller,
          { example: "{ nodeId: node-101, address: 10.0.0.11, iface: enp6s0 }" },
        ),
        question(
          "compute",
          "Which nodes become compute members?",
          "Give each node id, management address, and interface. They will be cordoned and must not host guests.",
          !Array.isArray(spec.compute) || spec.compute.length === 0,
          { example: "[{ nodeId: node-102, address: 10.0.0.12, iface: enp6s0, partitions: [batch] }]" },
        ),
        question(
          "cordon",
          "May those compute nodes be cordoned and emptied of guests before apply?",
          "Slurm owns the compute nodes; the VM scheduler must leave them alone.",
          missing(spec, "cordonConfirmed"),
        ),
        question(
          "partitions",
          "Which partitions should exist?",
          "Example: batch (default), gpu. Every compute member must reference an existing partition.",
          !Array.isArray(spec.partitions) || spec.partitions.length === 0,
          { example: "[{ name: batch, default: true, maxTime: INFINITE, state: UP }]" },
        ),
        question(
          "users",
          "Who are the first users?",
          "Give name, fixed uid, and SSH public keys so uid/gid match on every member.",
          !Array.isArray(spec.users) || spec.users.length === 0,
        ),
        question(
          "storage",
          "Should /home and /scratch use nfs, shared-filesystem, or none?",
          "nfs is the default and is a single point of failure on the controller.",
          missing(spec, "storage"),
          { choices: ["nfs", "shared-filesystem", "none"] },
        ),
        question(
          "accounting",
          "Turn Slurm accounting on or off?",
          "Accounting runs MariaDB and slurmdbd on the dbd role.",
          spec.accounting == null,
          { choices: ["off", "on"] },
        ),
        question(
          "gres",
          "Is gres none or auto on compute?",
          "auto requires gpuDriver: true and a reported GPU inventory.",
          !Array.isArray(spec.compute) ||
            spec.compute.some((c) => !c || typeof c !== "object" || !("gres" in c)),
          { choices: ["none", "auto"] },
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "postgresql":
      return [
        question(
          "name",
          "What should this PostgreSQL instance be called?",
          "The name identifies the resource. It is also the database name when you leave database empty and the name is a PostgreSQL identifier.",
          missing(spec, "name"),
          { example: "app" },
        ),
        question(
          "database",
          "What is the single database name?",
          "NixOS ensureDatabases creates this database. Use letters, digits, and underscores. Defaults to the instance name.",
          false,
          { example: "app" },
        ),
        question(
          "package",
          "Which NixOS PostgreSQL package should it use?",
          "postgresql tracks the nixpkgs default. Pin postgresql_16 when the major version must stay put. This choice is immutable.",
          false,
          { choices: ["postgresql", "postgresql_14", "postgresql_15", "postgresql_16", "postgresql_17"] },
        ),
        question(
          "port",
          "Which port should PostgreSQL use?",
          "Defaults to 5432. v1 still serves clients on the local Unix socket.",
          false,
          { example: "5432" },
        ),
        question(
          "targetNode",
          "Pin it to a node, or let the scheduler choose a free one?",
          "v1 runs one PostgreSQL database on a node. targetNode is immutable.",
          false,
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "postgresql-cluster":
      return [
        question(
          "name",
          "What should the PostgreSQL cluster be called?",
          "kctl, the dashboard, and credentials use this name.",
          missing(spec, "name"),
          { example: "orders" },
        ),
        question(
          "members",
          "Which three nodes (Dell lab: dell-20, dell-21, node-118), advertise addresses, and interfaces?",
          "Each member needs nodeId, advertiseAddress, and iface. One member may set role: primary for bootstrap. Lab example: examples/postgresql-cluster/dell-lab.yaml.",
          !Array.isArray(spec.members) || spec.members.length === 0,
          { example: "dell-20 at 192.168.40.103 on enp6s0" },
        ),
        question(
          "vip",
          "Which writer VIP and VRRP router id?",
          "Held only by the Patroni leader. Must not collide with the Kubernetes API VIP or ingress keepalived.",
          spec.vip == null,
          { example: "192.168.40.160/24, virtualRouterId 61" },
        ),
        question(
          "clientNetworks",
          "Which client networks may connect to 5432?",
          "Empty means member addresses only. Lab default is 192.168.40.0/24.",
          false,
          { example: "192.168.40.0/24" },
        ),
      ].filter((item) => item.required);
    case "container":
      return [
        question("name", "What should the container be called?", "This is the workload name.", missing(spec, "name")),
        question(
          "image",
          "Which OCI image should it run?",
          "Example: nginx:alpine. Changing the image later re-creates the container while keeping its volumes.",
          missing(spec, "image"),
          { example: "nginx:alpine" },
        ),
        question(
          "registryCredential",
          "Does this image require a RegistryCredential?",
          "Optional. Name of a RegistryCredential resource for private registries.",
          false,
        ),
        question(
          "restartPolicy",
          "What restart policy should it use?",
          "One of: always (default), unless-stopped, on-failure, no.",
          false,
          { example: "always" },
        ),
        question(
          "network",
          "Which kcore network should it join?",
          "Optional. Leave empty only if the container should use the runtime default.",
          false,
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "registry-credential":
      return [
        question("name", "What should the registry credential be called?", "Referenced by Container.spec.registryCredential.", missing(spec, "name")),
        question("server", "Which registry host is this credential for?", "Example: registry.example.com or ghcr.io.", missing(spec, "server"), { example: "registry.example.com" }),
        question("username", "What is the registry username?", "Example: robot$deploy.", missing(spec, "username")),
        question("password", "What is the registry password or token?", "Encrypted with the cluster secrets key; never returned by read APIs.", missing(spec, "password")),
      ].filter((item) => item.required || missing(spec, item.id));
    case "volume":
      return [
        question("name", "What should the volume be called?", "The name is how VMs and snapshots refer to it.", missing(spec, "name")),
        question(
          "sizeBytes",
          "How large should the volume be, in bytes?",
          "Ceph data volume size. This size is fixed at create.",
          missing(spec, "sizeBytes"),
          { example: "10737418240" },
        ),
        question(
          "encrypt",
          "Encrypt the volume with host-side LUKS?",
          "Encryption at rest wraps the data key with the cluster master key. Say yes for data volumes.",
          false,
          { choices: ["yes", "no"] },
        ),
        question(
          "vm",
          "Attach it to a stopped VM now, or leave it detached?",
          "Attach only works while that VM is stopped.",
          false,
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "volume-snapshot":
      return [
        question("volume", "Which volume should be snapshotted?", "Name or id of an existing volume.", missing(spec, "volume")),
        question("name", "What should the snapshot be called?", "A name makes later restore unambiguous.", missing(spec, "name")),
      ].filter((item) => item.required);
    case "snapshot-policy":
      return [
        question("name", "What should the snapshot policy be called?", "Policies are reconciled by name.", missing(spec, "name")),
        question(
          "target",
          "Should this policy cover a VM or a single volume?",
          "Provide vm or volume. One selector is enough.",
          missing(spec, "vm") && missing(spec, "volume"),
          { choices: ["vm", "volume"] },
        ),
        question(
          "schedule",
          "How often should it snapshot?",
          "@hourly, @daily, or every:<seconds>.",
          missing(spec, "schedule"),
          { choices: ["@hourly", "@daily"], example: "@daily" },
        ),
        question(
          "keep",
          "How many snapshots should each volume retain?",
          "Older snapshots beyond this count are removed.",
          missing(spec, "keep"),
          { example: "7" },
        ),
      ].filter((item) => item.required);
    case "security-group":
      return [
        question("name", "What should the security group be called?", "Attachments refer to this name.", missing(spec, "name")),
        question(
          "rules",
          "Which ports and protocols should it allow?",
          "Each rule needs protocol and hostPort. sourceCidr limits who can connect.",
          missing(spec, "rules"),
          { example: "tcp/443 from 0.0.0.0/0" },
        ),
      ].filter((item) => item.required);
    case "disk-layout":
      return [
        question("name", "What should the disk layout be called?", "The controller stores the layout under this name.", missing(spec, "name")),
        question("nodeId", "Which node id should receive this layout?", "The reconciler pushes the layout only to that node.", missing(spec, "nodeId")),
        question(
          "layout",
          "Paste the layout: layoutNix, layoutNixFile, or diskLayout.",
          "Exactly one of those three. Run plan first so the classifier can refuse a disk that still backs a VM.",
          missing(spec, "layoutNix") && missing(spec, "layoutNixFile") && missing(spec, "diskLayout"),
        ),
      ].filter((item) => item.required);
    case "ceph-cluster":
      return [
        question("name", "What should the Ceph cluster be called?", "Volumes and filesystems refer to this name.", missing(spec, "name")),
        question(
          "publicNetwork",
          "What is the Ceph public network CIDR?",
          "Clients and monitors use this network.",
          missing(spec, "publicNetwork"),
          { example: "10.0.0.0/24" },
        ),
        question(
          "clusterNetwork",
          "What is the Ceph cluster network CIDR?",
          "Replication traffic uses this network. It can match the public network on a small cluster.",
          missing(spec, "clusterNetwork"),
          { example: "10.0.0.0/24" },
        ),
      ].filter((item) => item.required);
    case "shared-filesystem":
      return [
        question("name", "What should the shared filesystem be called?", "Clients mount it by this name.", missing(spec, "name")),
        question(
          "cephCluster",
          "Which Ceph cluster should back it?",
          "The filesystem is created inside that cluster.",
          missing(spec, "cephCluster"),
        ),
        question(
          "quotaBytes",
          "What quota, in bytes, should the filesystem have?",
          "0 means no quota. A positive quota caps the filesystem.",
          missing(spec, "quotaBytes"),
          { example: "0" },
        ),
      ].filter((item) => item.required);
    case "ingress-gateway":
      return [
        question("name", "What should the ingress gateway be called?", "Routes refer to the gateway by this name.", missing(spec, "name")),
        question(
          "nodes",
          "Which node (or two nodes, for a shared VIP) should run it?",
          "Applying the gateway rebuilds those nodes' NixOS configuration. Two nodes also need highAvailability.",
          missing(spec, "nodes"),
          { example: "node-105" },
        ),
        question(
          "listeners",
          "Which public address and ports should it listen on?",
          "The address must exist on the node (or be the VIP). HTTP-01 certificates need port 80 reachable from the internet.",
          missing(spec, "listeners"),
          { example: "203.0.113.10 ports 80 and 443" },
        ),
        question(
          "tls",
          "What email should ACME use, and should it start on Let's Encrypt staging?",
          "The email receives expiry notices. Staging has no rate limits while the setup is tested.",
          missing(spec, "tls"),
          { example: "ops@example.com, letsencrypt-staging" },
        ),
      ].filter((item) => item.required);
    case "ingress-route":
      return [
        question("name", "What should the route be called?", "It is the handle for status, WAF events and changes.", missing(spec, "name")),
        question("gateway", "Which ingress gateway serves it?", "A route belongs to exactly one gateway.", missing(spec, "gateway")),
        question(
          "hosts",
          "Which hostnames should it serve?",
          "Each hostname belongs to one route. A wildcard needs a DNS-01 provider on the gateway. DNS must point at the gateway address.",
          missing(spec, "hosts") && spec.kind !== "tcp",
          { example: "shop.example.com" },
        ),
        question(
          "backends",
          "Where should traffic go (VM, external address, or a Kubernetes Service)?",
          "A NAT VM must be on a gateway node. Otherwise use a vxlan network, an external address, or a Kubernetes Service.",
          missing(spec, "paths") && missing(spec, "backends"),
          { example: "vm shop-web-1 port 8080" },
        ),
        question(
          "waf",
          "Should the WAF start in detect mode?",
          "detect logs what CRS would block and lets traffic through. Read kctl get waf-events, then switch to block.",
          false,
          { choices: ["detect", "block", "off"] },
        ),
      ].filter((item) => item.required || (item.id === "waf" && missing(spec, "waf")));
    case "waf-policy":
      return [
        question("name", "What should the WAF policy be called?", "Gateways and routes refer to it by name.", missing(spec, "name")),
        question(
          "engine",
          "Should it start in detect or block mode?",
          "detect only logs. A new policy should start there so false positives show up before they block real traffic.",
          false,
          { choices: ["detect", "block"] },
        ),
        question(
          "crs",
          "Which CRS paranoia level (1 to 4)?",
          "Level 1 has the fewest false positives. Higher levels block more and need more exclusions.",
          false,
          { choices: ["1", "2", "3", "4"] },
        ),
      ].filter((item) => item.required || (item.id !== "name" && missing(spec, item.id)));
    case "mail-server":
      return [
        question("name", "What should the mail server be called?", "kctl and Terraform refer to it by this name.", missing(spec, "name")),
        question(
          "node",
          "Which kcoreOS node should run Stalwart?",
          "Prefer a node with its own public IP and PTR record, not a busy hypervisor.",
          missing(spec, "node"),
          { example: "node-a" },
        ),
        question(
          "hostname",
          "What is the public mail hostname?",
          "It becomes the SMTP banner, the TLS certificate name, and the web admin URL. PTR must match.",
          missing(spec, "hostname"),
          { example: "mail.example.com" },
        ),
        question(
          "acme",
          "What email should Let's Encrypt use, and should the first deploy use staging?",
          "Staging avoids production rate limits until the certificate path works.",
          missing(spec, "acme"),
          { example: "postmaster@example.com, staging true" },
        ),
        question(
          "adminSecret",
          "What password (or hash) should the fallback admin account use?",
          "Written to /etc/kcore/mail/admin-secret on the node. Never stored in the controller database.",
          missing(spec, "adminSecret"),
        ),
      ].filter((item) => item.required);
    case "object-store":
      return [
        question("name", "What should the object store be called?", "The RGW service is reconciled under this name.", missing(spec, "name")),
        question("cephCluster", "Which Ceph cluster should back it?", "RGW stores buckets in that cluster.", missing(spec, "cephCluster")),
        question(
          "members",
          "Which node ids should run the gateway?",
          "At least one node id.",
          missing(spec, "members"),
          { example: "node-a" },
        ),
      ].filter((item) => item.required);
    case "kubernetes-cluster":
      return [
        question("name", "What should the Kubernetes cluster be called?", "Scale, health, and delete use this name.", missing(spec, "name")),
        question("clusterCidr", "Which pod CIDR?", "Must not overlap the node network or the service CIDR.", missing(spec, "clusterCidr"), {
          example: "10.244.0.0/16",
        }),
        question("serviceCidr", "Which service CIDR?", "Must not overlap the pod CIDR.", missing(spec, "serviceCidr"), {
          example: "10.96.0.0/12",
        }),
        question(
          "apiServerEndpoint",
          "Which address and port serves the Kubernetes API?",
          "With highAvailability this is the virtual IP and port 6443.",
          missing(spec, "apiServerEndpoint"),
          { example: "192.168.40.200:6443" },
        ),
        question(
          "controlPlaneNodes",
          "Which nodes run the control plane, with their advertise address and interface?",
          "One entry must set initialCluster true. Use one or three entries.",
          missing(spec, "controlPlaneNodes"),
          { example: "node-105 192.168.40.105 enp6s0" },
        ),
      ].filter((item) => item.required);
    case "object-user":
      return [
        question("name", "What should the object user be called?", "It becomes the RGW uid.", missing(spec, "name")),
        question("store", "Which object store does it belong to?", "Name of an existing ObjectStore.", missing(spec, "store")),
      ].filter((item) => item.required);
    case "operator":
      return [
        question("name", "What is the operator called?", "The client certificate CN is derived from this name.", missing(spec, "name")),
        question(
          "roles",
          "Which roles should the operator hold?",
          "read-only, vm-admin, cluster-admin, or backup-operator.",
          missing(spec, "roles"),
          { choices: ["read-only", "vm-admin", "cluster-admin", "backup-operator"], example: "vm-admin" },
        ),
      ].filter((item) => item.required);
    case "cluster-update":
      return [
        question("name", "What should the cluster update be called?", "Approve, cancel, and rollback use this name.", missing(spec, "name")),
        question("version", "Which kcore version is the target?", "The rolling update converges nodes to this version.", missing(spec, "version"), {
          example: "0.3.0",
        }),
        question(
          "flakeRef",
          "Which Nix flake ref should nodes build?",
          "Plan resolves this ref before any node reboots.",
          missing(spec, "flakeRef"),
        ),
        question(
          "strategy",
          "Soak a canary node first, or update one node at a time without one?",
          "canary updates one worker first and soaks it while the controllers, still on the old version, compare it with the other nodes; the rest then follow one at a time.",
          missing(spec, "strategy"),
          { choices: ["canary", "one-at-a-time"], example: "canary" },
        ),
      ].filter((item) => item.required || missing(spec, item.id));
    case "nix-config": {
      const selector = spec.selector && typeof spec.selector === "object" && !Array.isArray(spec.selector)
        ? spec.selector as Record<string, unknown>
        : {};
      const hasSelector =
        selector.allNodes === true ||
        selector.controllersOnly === true ||
        (Array.isArray(selector.nodeIds) && selector.nodeIds.length > 0) ||
        (Array.isArray(selector.labels) && selector.labels.length > 0) ||
        (Array.isArray(selector.datacenters) && selector.datacenters.length > 0);
      return [
        question("name", "What should this Nix configuration be called?", "The immutable name becomes its fragment filename.", missing(spec, "name")),
        question(
          "selector",
          "Which nodes should receive this Nix configuration?",
          "Set nodeIds, labels, datacenters, allNodes, or controllersOnly.",
          !hasSelector,
          { example: "{ nodeIds: [node-103] }" },
        ),
        question(
          "nix",
          "What NixOS module fragment should be applied?",
          "The fragment runs as root on every selected node and must not contain secrets.",
          missing(spec, "nix"),
        ),
      ].filter((item) => item.required);
    }
    default:
      return [];
  }
}

function vmQuestions(spec: Record<string, unknown>): Question[] {
  const hasUrl = !missing(spec, "imageUrl");
  const hasPath = !missing(spec, "imagePath");
  const hasKeyName = !missing(spec, "sshKeys");
  const hasPublicKey = !missing(spec, "sshPublicKeys");
  const hasCloudInit = !missing(spec, "cloudInitUserData");
  const password = str(spec, "password");
  const compliant = spec.compliant !== false && spec.compliant !== "false";
  const authed = hasKeyName || hasPublicKey || hasCloudInit || (password.length > 0 && !compliant);

  const items: Question[] = [
    question("name", "What should the VM be called?", "The name is the resource id you will start, stop, and migrate.", missing(spec, "name"), {
      example: "web-01",
    }),
    question(
      "image",
      "Which boot image should it use: an https URL plus SHA256, or a qcow2/raw path already on the node?",
      "kcore checks the SHA256 for URL images. ISO uploads are unsupported.",
      !hasUrl && !hasPath,
      { example: "https://cloud.debian.org/.../debian-12-genericcloud-amd64.qcow2" },
    ),
  ];
  if (hasUrl && missing(spec, "imageSha256")) {
    items.push(
      question(
        "imageSha256",
        "What is the SHA256 of that image URL?",
        "The controller refuses a URL image without a 64-character checksum.",
        true,
      ),
    );
  }
  if (hasPath && missing(spec, "imageFormat")) {
    items.push(
      question("imageFormat", "Is the node-local image raw or qcow2?", "The node boots the path with this format.", true, {
        choices: ["qcow2", "raw"],
      }),
    );
  }
  items.push(
    question(
      "network",
      "Which network should the first NIC join?",
      "Create the network first if it does not exist yet.",
      missing(spec, "network"),
      { example: "default" },
    ),
    question(
      "storageBackend",
      "Which storage backend: filesystem, lvm, zfs, or ceph?",
      "The backend is fixed for the life of the VM. ceph is what live migration uses.",
      missing(spec, "storageBackend"),
      { choices: ["filesystem", "lvm", "zfs", "ceph"] },
    ),
    question(
      "storageSizeBytes",
      "How large should the VM disk be?",
      "Bytes, or a size such as 40G. The size is fixed after create.",
      missing(spec, "storageSizeBytes"),
      { example: "40G" },
    ),
    question(
      "auth",
      "Which SSH public key should log in, or which stored ssh-key name should the VM use?",
      "Key login is the compliant default. Password login requires an explicit acknowledgement that it is non-compliant.",
      !authed,
      { example: "ssh-ed25519 AAAA... operator@host" },
    ),
    question("cpu", "How many vCPUs?", "Mutable later. 2 is a reasonable lab default if you accept defaults.", false, {
      example: "2",
    }),
    question("memory", "How much memory?", "Mutable later. A size such as 4G.", false, { example: "4G" }),
    question(
      "desiredState",
      "Should the VM be running or stopped after apply?",
      "This is the desired power state. Omit it to leave an existing VM's power state alone.",
      false,
      { choices: ["running", "stopped"] },
    ),
    question(
      "placement",
      "Pin it to a node or datacenter, or let the scheduler choose?",
      "A vGPU slice can be placed automatically. A whole GPU still needs a node that owns that card.",
      false,
    ),
    question(
      "gpu",
      "Does this VM need a whole GPU, a vGPU slice, or no accelerator?",
      "Set gpus for a whole card, vgpus for a slice such as A2-4C, or pciDevices for a raw function. Leave them empty for no accelerator.",
      false,
      { example: "vgpus: [A2-4C]" },
    ),
    question(
      "vgpuProfile",
      "Which vGPU profile should the slice use?",
      "A2-4C is one quarter of a 16 GB Tesla A2. The VM must be stopped before the slice can change.",
      false,
      { example: "A2-4C" },
    ),
  );
  return items.filter((item) => {
    if (item.required) return true;
    if (item.id === "cpu") return missing(spec, "cpu");
    if (item.id === "memory") return missing(spec, "memory") && missing(spec, "memoryBytes");
    if (item.id === "desiredState") return missing(spec, "desiredState");
    if (item.id === "placement") return missing(spec, "targetNode") && missing(spec, "dc");
    if (item.id === "gpu" || item.id === "vgpuProfile") {
      return missing(spec, "gpus") && missing(spec, "vgpus") && missing(spec, "pciDevices");
    }
    return true;
  });
}

export function warningsFor(kind: ResourceKind, spec: Record<string, unknown>): string[] {
  const warnings: string[] = [];
  if (kind.id === "vm") {
    const password = str(spec, "password");
    const compliant = spec.compliant !== false && spec.compliant !== "false";
    if (password && compliant) {
      warnings.push(
        "Password login is non-compliant. Apply will be refused until compliant is false and the operator has accepted that risk.",
      );
    }
    if (password && !compliant) {
      warnings.push("This VM will allow password login. Prefer an SSH key for anything beyond a lab.");
    }
    if (str(spec, "storageBackend") === "ceph") {
      warnings.push("Ceph-backed VMs can live-migrate. Confirm the Ceph cluster is healthy before relying on that.");
    }
  }
  if (kind.id === "cluster" && (spec.force === true || spec.force === "yes")) {
    warnings.push("force replaces the local trust root for this context.");
  }
  if (kind.id === "disk-layout") {
    warnings.push("Plan this layout before apply. The node refuses a disk that still backs a VM, an LVM PV, or a ZFS pool member.");
  }
  if (kind.id === "slurm-cluster") {
    warnings.push(
      "Compute members are cordoned so the VM scheduler leaves them to slurmd. NFS exports live on the controller and are a single point of failure. Members of one Slurm cluster must be in the same cluster-update run because Slurm requires dbd >= ctld >= slurmd.",
    );
  }
  if (kind.id === "postgresql") {
    warnings.push(
      "v1 is one database per node, from the NixOS postgresql package, on the local Unix socket. Deleting the resource removes it from the node config and leaves /var/lib/postgresql on disk.",
    );
  }
  if (kind.id === "postgresql-cluster") {
    warnings.push(
      "Patroni decides automatic failover through etcd. A ClusterUpdate reboots after switching the leader off the node. There is no backup feature yet; take one by hand before a major upgrade. Lab target: the three Dells via examples/postgresql-cluster/dell-lab.yaml.",
    );
  }
  if (kind.id === "kubernetes-cluster") {
    warnings.push("Applying a Kubernetes cluster rebuilds the member nodes through NixOS. Read the plan's blocking issues and preflight results first.");
  }
  if (kind.id === "ceph-cluster") {
    if (Array.isArray(spec.lostMembers) && spec.lostMembers.length > 0) {
      warnings.push(
        "lostMembers tells the controller those hosts will never answer: a survivor drains, then purges their OSDs and removes their mons. Use it only for a host that is gone. Check docs/ceph-lifecycle.md for whether this build acts on it.",
      );
    }
    if (spec.external && typeof spec.external === "object") {
      warnings.push("An external cluster is not bootstrapped or reconciled by kcore; VMs map the named pool with the given client key.");
    }
    if (str(spec, "cachePolicy") === "writeback") {
      warnings.push("writeback keeps acknowledged writes in the client cache; a hard kill of the node loses them. writethrough is safer for failover-eligible VMs.");
    }
  }
  if (kind.id === "object-user") {
    warnings.push("Creation runs through kctl create object-user, which prints the secret once. This server cannot show it.");
  }
  if (kind.id === "cluster-update") {
    warnings.push("A cluster update can reboot nodes. Plan it, read the blockers, and apply only after the operator agrees.");
    warnings.push(
      "To move every node to a release tag, prefer kcore_operation set-version (kctl update version set): it soaks a canary by default. A canary held in awaiting_promotion continues with kcore_operation promote-update.",
    );
  }
  if (kind.id === "nix-config") {
    warnings.push(
      "A NixConfig fragment runs as root on every selected node. Do not put secrets in Nix source; use kctl for secret file content.",
    );
  }
  if (kind.immutable.length > 0) {
    warnings.push(
      `Immutable after create: ${kind.immutable.join(", ")}. Changing those later means delete and create, which the operator must agree to.`,
    );
  }
  return warnings;
}

export function normalizeDesired(input: {
  kind?: string;
  intent?: string;
  spec?: Record<string, unknown>;
  manifest?: string;
}): { desired?: Desired; kindError?: string } {
  let doc: Record<string, unknown> | undefined;
  if (input.manifest && input.manifest.trim()) {
    const parsed = parseYaml(input.manifest);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      return { kindError: "manifest must be a YAML mapping" };
    }
    doc = parsed as Record<string, unknown>;
  }

  if (doc && "apiVersion" in doc) {
    const apiVersion = typeof doc.apiVersion === "string" ? doc.apiVersion.trim() : "";
    if (apiVersion !== "kcore.io/v1" && apiVersion !== "kcore.io/v1beta1") {
      return {
        kindError: `unsupported apiVersion '${apiVersion || "(empty)"}'. Use kcore.io/v1.`,
      };
    }
  }

  const yamlKind = typeof doc?.kind === "string" ? doc.kind : undefined;
  const kind = findKind(input.kind) ?? findKind(yamlKind) ?? findKind(inferKind(input.intent));
  if (!kind) {
    return {
      kindError: `Which resource? One of: ${kindIds().join(", ")}.`,
    };
  }

  const metadata =
    doc?.metadata && typeof doc.metadata === "object" && !Array.isArray(doc.metadata)
      ? (doc.metadata as Record<string, unknown>)
      : {};
  const manifestSpec =
    doc?.spec && typeof doc.spec === "object" && !Array.isArray(doc.spec)
      ? (doc.spec as Record<string, unknown>)
      : {};
  const spec: Record<string, unknown> = {
    ...manifestSpec,
    ...(input.spec ?? {}),
  };
  if (typeof metadata.name === "string" && isBlank(spec.name)) spec.name = metadata.name;
  if (typeof doc?.metadata === "object" && spec.name === undefined && typeof metadata.name === "string") {
    spec.name = metadata.name;
  }

  flattenManifest(kind.id, spec);
  const name = typeof spec.name === "string" ? spec.name : undefined;
  return {
    desired: {
      kind,
      name,
      spec,
      manifest: input.manifest,
    },
  };
}

function flattenManifest(kindId: string, spec: Record<string, unknown>): void {
  if (kindId !== "vm") return;
  const disks = spec.disks;
  if (Array.isArray(disks) && disks[0] && typeof disks[0] === "object") {
    const disk = disks[0] as Record<string, unknown>;
    if (typeof disk.image === "string" && isBlank(spec.imageUrl)) spec.imageUrl = disk.image;
    if (typeof disk.sha256 === "string" && isBlank(spec.imageSha256)) spec.imageSha256 = disk.sha256;
    if (typeof disk.path === "string" && isBlank(spec.imagePath)) spec.imagePath = disk.path;
    if (typeof disk.format === "string" && isBlank(spec.imageFormat)) spec.imageFormat = disk.format;
  }
  const nics = spec.nics;
  if (Array.isArray(nics)) {
    const networks = nics
      .map((nic) => (nic && typeof nic === "object" ? (nic as Record<string, unknown>).network : undefined))
      .filter((network): network is string => typeof network === "string" && network.trim().length > 0);
    if (networks[0] && isBlank(spec.network)) spec.network = networks[0];
    if (networks.length > 1 && isBlank(spec.extraNetworks)) spec.extraNetworks = networks.slice(1);
  }
}

export function advise(input: {
  kind?: string;
  intent?: string;
  spec?: Record<string, unknown>;
  manifest?: string;
  acceptDefaults?: boolean;
}): Advice {
  const normalized = normalizeDesired(input);
  if (!normalized.desired) {
    const prompt = normalized.kindError ?? "Which kcore resource should this be?";
    const blocking = [
      question("kind", prompt, "Each resource has its own required questions and immutable fields.", true, {
        choices: kindIds(),
      }),
    ];
    return {
      kind: null,
      ready: false,
      blocking,
      recommended: [],
      warnings: [],
      askTheUser: formatAsk(blocking, []),
      nextTool: "kcore_advise",
    };
  }

  const { kind, spec } = normalized.desired;
  const all = questionsFor(kind, spec);
  const blocking = all.filter((item) => item.required);
  const recommended = input.acceptDefaults ? [] : all.filter((item) => !item.required);
  const ready = blocking.length === 0;
  return {
    kind: kind.id,
    ready,
    blocking,
    recommended,
    warnings: warningsFor(kind, spec),
    askTheUser: formatAsk(blocking, recommended),
    nextTool: ready ? "kcore_plan" : "kcore_advise",
  };
}

function formatAsk(blocking: Question[], recommended: Question[]): string {
  const lines: string[] = [];
  if (blocking.length === 0 && recommended.length === 0) {
    return "The required answers are present. Show the plan and wait for an explicit yes before apply.";
  }
  if (blocking.length > 0) {
    lines.push("Ask the operator these questions and wait for the answers before planning:");
    for (const item of blocking) lines.push(`- ${item.prompt} (${item.why})`);
  }
  if (recommended.length > 0) {
    lines.push("Also ask these, unless the operator already said to use defaults:");
    for (const item of recommended) lines.push(`- ${item.prompt} (${item.why})`);
  }
  return lines.join("\n");
}

export function mergeAnswers(
  spec: Record<string, unknown>,
  answers: Record<string, unknown>,
): Record<string, unknown> {
  const next = { ...spec };
  for (const [key, value] of Object.entries(answers)) {
    if (key === "kind" || key === "image" || key === "auth" || key === "placement" || key === "target" || key === "layout") {
      continue;
    }
    if (isBlank(value)) continue;
    next[key] = value;
  }
  const image = answers.image;
  if (typeof image === "string" && image.trim().startsWith("https://") && isBlank(next.imageUrl)) {
    next.imageUrl = image.trim();
  }
  if (typeof image === "string" && image.trim().startsWith("/") && isBlank(next.imagePath)) {
    next.imagePath = image.trim();
  }
  const auth = answers.auth;
  if (typeof auth === "string" && auth.trim().startsWith("ssh-") && isBlank(next.sshPublicKeys)) {
    next.sshPublicKeys = [auth.trim()];
  } else if (typeof auth === "string" && auth.trim() && isBlank(next.sshKeys) && !auth.trim().startsWith("ssh-")) {
    next.sshKeys = [auth.trim()];
  }
  const placement = answers.placement;
  if (typeof placement === "string" && placement.includes(":") && isBlank(next.targetNode)) {
    next.targetNode = placement.trim();
  }
  const memory = answers.memory;
  if (typeof memory === "string" && memory.trim() && isBlank(next.memoryBytes)) {
    next.memoryBytes = memory.trim();
  }
  if (answers.target === "vm" && typeof answers.vm === "string") next.vm = answers.vm;
  if (answers.target === "volume" && typeof answers.volume === "string") next.volume = answers.volume;
  return next;
}
