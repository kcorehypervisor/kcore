# kctl Commands and Workflows

This guide walks through `kctl` from first-time setup to day-to-day operations, and includes a complete command reference for the current CLI.

## 1) Global flags and connection behavior

These flags are available for most commands:

- `-c, --config <path>`: path to kctl config (default `~/.kcore/config`)
- `-s, --controller <host:port>`: override controller endpoint (repeat to provide ordered fallback endpoints)
- `-k, --insecure`: use plain HTTP and skip TLS client auth
- `--node <host:port>`: target node-agent endpoint for direct node commands

Connection defaults:

- Controller default port: `9090`
- Node-agent default port: `9091`
- Controller PKI HTTP listener (CRL and OCSP, plain HTTP): `9092`
- Host metrics (`node_exporter`) on every node: `9100` (source-restricted firewall)
- VictoriaMetrics on controller nodes: `8428` (PromQL / vmui); see [host-metrics.md](./host-metrics.md)
- Default cert dir: `~/.kcore/certs`

## 2) Initialize cluster PKI and context

Create CA + certificates and write a context:

```bash
kctl create cluster --controller 10.0.0.10:9090
```

Useful options:

- `--certs-dir <path>`: write cert material elsewhere
- `--context <name>`: context name to store
- `--force`: overwrite existing cert files

Result:

- CA and cert/key files are generated
- context is written to config
- mTLS becomes the default transport for that context

## 3) Create and inspect resources

Create a VM from flags (direct URL + SHA256, no manual scp):

```bash
kctl create vm web-01 \
  --cpu 2 \
  --memory 4G \
  --network default \
  --storage-backend filesystem \
  --storage-size-bytes 42949672960 \
  --image https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2 \
  --image-sha256 <sha256>
```

Compliance-first auth (recommended): provide username + SSH public key(s) and keep
`--compliant` at its default `true`:

```bash
kctl create vm web-01 \
  --network default \
  --storage-backend filesystem \
  --storage-size-bytes 42949672960 \
  --image https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2 \
  --image-sha256 <sha256> \
  --username kcore \
  --ssh-public-key "ssh-ed25519 AAAA... user@host"
```

If you explicitly choose password auth, you must acknowledge non-compliance:

```bash
kctl create vm web-01 \
  --network default \
  --storage-backend filesystem \
  --storage-size-bytes 42949672960 \
  --image https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2 \
  --image-sha256 <sha256> \
  --username kcore \
  --password '<temporary-password>' \
  --compliant=false
```

Custom cloud-init user-data is also supported:

```bash
kctl create vm web-01 \
  --network default \
  --storage-backend filesystem \
  --storage-size-bytes 42949672960 \
  --image https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2 \
  --image-sha256 <sha256> \
  --cloud-init-user-data-file ./user-data.yaml
```

Wait until VM is fully ready:

```bash
kctl create vm web-01 \
  --image-path /var/lib/kcore/images/debian12-base.qcow2 \
  --image-format qcow2 \
  --network default \
  --storage-backend filesystem \
  --storage-size-bytes 42949672960 \
  --wait
```

Wait until SSH is reachable from the node host:

```bash
kctl create vm web-01 \
  --image-path /var/lib/kcore/images/debian12-base.qcow2 \
  --image-format qcow2 \
  --network default \
  --storage-backend filesystem \
  --storage-size-bytes 42949672960 \
  --wait-for-ssh \
  --wait-timeout-seconds 300 \
  --ssh-port 22
```

When using `--wait-for-ssh`, failures are surfaced early:

- VM unit crash loops/failures are treated as fatal (wait stops immediately)
- if DHCP lease files are empty, node-agent also attempts ARP/neighbor IP fallback

Create from YAML (idempotent — see §5):

```bash
kctl create vm -f vm.yaml
```

Example VM manifest including `desiredState`:

```yaml
kind: VM
metadata:
  name: web-01
spec:
  cpu: 2
  memoryBytes: 4G
  desiredState: running   # running | stopped (optional; preserves current state if omitted)
  nics:
    - network: default
  disks:
    - image: https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2
      sha256: <sha256>
      format: qcow2
  sshKeys: [deploy-key]
  cloudInitUserData: |
    #cloud-config
    packages: [htop]
```

List and inspect:

```bash
kctl get vms
kctl get vms web-01
kctl get nodes
kctl get nodes node-1
```

Delete:

```bash
kctl delete vm web-01
```

## 4) Declarative VM lifecycle operations

`set vm --state ...` is the canonical declarative lifecycle command. `start` and `stop` are compatibility aliases.

Set desired running state:

```bash
kctl set vm web-01 --state running
```

Set desired stopped state:

```bash
kctl set vm web-01 --state stopped
```

Compatibility aliases:

Start (desired running state):

```bash
kctl start vm web-01
```

Stop (desired stopped state):

```bash
kctl stop vm web-01
```

Both operations update desired state in controller and trigger config apply on the node.

## 5) Declarative apply and idempotency (server-side upsert)

`kctl create -f <manifest>` is **idempotent**: the controller performs a
server-side upsert — it fetches the existing resource (if any), diffs it against
the incoming spec, and then:

- **creates** the resource when no match exists,
- **updates** only mutable fields when the spec drifted,
- **rejects** any change to an immutable field with `InvalidArgument`,
- **does nothing** when stored and desired state already match.

This lets you re-apply the same manifest as often as you want — `kubectl apply`
semantics — so tools like **Terraform** and **Crossplane** can drive kcore with
a single verb (`create`) instead of an imperative mix of `create/update/set`.

The server returns an `ApplyAction` (`CREATED` | `UPDATED` | `UNCHANGED`) and
the list of `changed_fields`, which `kctl` prints as a reconcile summary:

```text
$ kctl create vm -f vm.yaml
updated VM 'web-01' (fields: cpu, memory_bytes, desired_state)
  ID:   vm-…
  Node: node-a
  CPU:  4 cores
  Mem:  8.0 GiB

$ kctl create vm -f vm.yaml
unchanged VM 'web-01'
  …
```

### Mutable vs. immutable fields (v1)

| Kind              | Mutable                                   | Immutable (rejects with `InvalidArgument`)                                                                                 | Notes |
| ----------------- | ----------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- | ----- |
| **VM**            | `cpu`, `memoryBytes`, `desiredState`      | `disks`, `nics`, `storageBackend`, `storageSizeBytes`, `targetNode`*, `sshKeys`, `cloudInitUserData`, `image_*`              | *`targetDc` is not diff-rejected (see below). |
| **Container**     | `desiredState`                            | `image`, `command`, `network`, `env`, `ports`, `storageBackend`, `storageSizeBytes`, `mountTarget`                         | — |
| **Network**       | — (all immutable in v1)                   | all fields                                                                                                                 | — |
| **SshKey**        | — (public key immutable)                  | `publicKey`                                                                                                                | — |
| **SecurityGroup** | `description`, `rules`, attachments       | `name`                                                                                                                     | — |

Rationale: v1 rejects any change that would require rebuilding or recreating
the resource, so reconciliation stays predictable and safe. Future versions can
promote more fields to mutable as controlled rebuild paths are added. Today the
remediation for an immutable change is always `kctl delete … && kctl create -f`.

> Note: `targetDc` is **not** rejected by the diff today (the controller has
> no per-VM DC field to compare against); placement is enforced once at
> create time via the placement preflight. Treat changes to `targetDc` on
> an existing VM as a no-op: the VM stays where it was originally placed.

For **SecurityGroup** specifically, attachments are reconciled as a set:
attachments listed in the manifest are added if missing, and attachments
present on the controller but absent from the manifest are detached. The
reconcile summary aggregates rule/description changes with attachment
deltas, e.g. `updated security group 'web' (fields: rules,
attachments(+1,-2))`.

**SlurmCluster** is also a server-side upsert. `metadata.name`, `clusterName`
and `controller.nodeId` are immutable; plan reports `replace` for those and
the remedy is delete and create. Ready-made manifests are in `examples/slurm/`
and the workflow is in `docs/user/slurm.md`.

`kctl apply -f` accepts several YAML documents in one file, separated by `---`.
Every document is checked first, so a typo in the last one stops the run before
anything is applied. The documents are then applied in order, which lets one file
hold a `NodeVgpu` host and the `VM` that uses its slices. The first failure stops
the run and names the document. Documents applied before it stay applied, and a
re-run is safe because every apply is an upsert. `--dry-run` lists the documents
and their kinds. A file that is not YAML, such as a Nix configuration, is still
sent as a single configuration.

`kctl apply -f` refuses a manifest whose `kind` it does not route, and the error
lists the supported kinds. It no longer sends an unknown kind to the controller
as a NixOS configuration; only a manifest with no `kind:` at all is treated that
way. The routed kinds are VM, Container, Network, SshKey, SecurityGroup,
PostgreSQL, DiskLayout, CephCluster, SharedFilesystem, ObjectStore, ObjectUser,
KubernetesCluster, ClusterUpdate, SlurmCluster, IngressGateway, IngressRoute,
WafPolicy, NodeVgpu, Cluster, Node, NodeInstall (deprecated; use `Node`),
Volume, SnapshotPolicy and Operator. Each has a parsed example under
`examples/`.

A `kind: Node` manifest installs a node from the live ISO when it is not yet
registered, or reconciles mutable configuration (`dcId`, `management.address` on
agent-only nodes, `ssh.*`, `network.interfaces`) when it is already installed.
`kctl diff -f` calls `PlanNodeSpec` and refuses changes to immutable fields
(`hostname`, `disks`, `storage`, `controller.run`, `controller.join`, and
`management.address` on controllers). `kctl apply -f` stores a new generation
via `ApplyNodeSpec`, and the controller reconciles it to the node with a 300 s
revert guard. See [node-resource.md](./node-resource.md) for the full contract.

```yaml
kind: Node
metadata:
  name: node-01
spec:
  installer:
    address: 192.168.40.105:9091
    insecure: true
  hostname: node-01
  dcId: DC1
  controller:
    run: false
    join: [192.168.40.100:9090]
  disks:
    osDisk: /dev/sda
  ssh:
    listenAddresses: [192.168.40.105]
    authorizedKeys: ["ssh-ed25519 AAAA... admin@laptop"]
    passwordAuthentication: false
```

```bash
kctl diff  -f node.yaml   # PlanNodeSpec: reports changes or refused immutable fields
kctl apply -f node.yaml   # installs from live ISO, or stores a new generation
```

A `kind: Cluster` manifest can declare `spec.version`, `spec.update` (including
`reboot`), and `spec.nodes`. Apply creates PKI when needed, installs live-ISO
nodes, skips registered ones, and calls `SetClusterVersion`. `--dry-run` prints
the per-node plan. Prefer that over separate `kctl create cluster` plus
`Node` plus `kctl update version set`. `kind: NodeInstall` remains as a
deprecated alias for `Node` for one release.

`Volume`, `SnapshotPolicy` and `Operator` follow the controller's own rules.
A volume is immutable, so applying one that exists reports it and changes
nothing. A snapshot policy is an upsert. An operator is created when missing,
and when `spec.roles` is present its roles are reconciled: missing roles are
granted and roles not listed are revoked. Without `spec.roles` the roles are left
alone. `spec.sizeBytes` of a volume takes a number or a size such as `40G`.

An `ObjectUser` has no stored spec to reconcile. `kctl apply -f` and
`kctl create object-user NAME --store STORE` both create the user and print the
access key and secret once. `kctl delete object-user NAME --store STORE` removes it.

### Terraform / Crossplane integration

Because every `create*` RPC is already a declarative upsert, a Terraform
provider or Crossplane composition needs only **one** verb per resource:

- `Create` (in Terraform) / reconcile loop (in Crossplane) → gRPC `CreateX`
  with the desired spec.
- `Update` (Terraform) / reconcile on drift (Crossplane) → same gRPC
  `CreateX`. The controller handles the diff server-side and either applies
  mutable fields or returns `InvalidArgument`, which the provider surfaces as
  a diagnostic telling the user to destroy + recreate.
- `Delete` → existing gRPC `DeleteX`.

No client-side diff, no client-side state of mutable/immutable fields — the
controller is the single source of truth.

## 6) Node operations

Direct node inspection:

```bash
kctl --node 10.0.0.21:9091 node disks
kctl --node 10.0.0.21:9091 node nics
```

Install KcoreOS to disk:

```bash
kctl --node 10.0.0.21:9091 node install \
  --os-disk /dev/sda \
  --data-disk /dev/nvme0n1 \
  --join-controller 10.0.0.10:9090 \
  --storage-backend filesystem
```

Install with VXLAN disabled (simple networking only):

```bash
kctl --node 10.0.0.21:9091 node install \
  --os-disk /dev/sda \
  --join-controller 10.0.0.10:9090 \
  --join-controller 10.0.0.11:9090 \
  --dc-id DC1 \
  --storage-backend filesystem \
  --disable-vxlan
```

`--join-controller` is repeatable; the first endpoint is treated as primary and the rest are stored in node-agent config for fallback order.

Enable an NVIDIA vGPU host (stages the manager, pushes Nix, reboots when the kernel needs it):

```bash
kctl node vgpu enable node-193 \
  --host-card 0000:61:00.0 \
  --url http://192.168.40.10:18083/manager.run \
  --sha256 <sha256> \
  --file NVIDIA-Linux-x86_64-595.91.04-vgpu-kvm-aie.run
kctl node vgpu show node-193
kctl node reboot node-193
kctl update vm vgpu-01 --vgpu A2-4C
```

Intel (`xe`) and AMD (GIM) cards split with SR-IOV and need no manager:

```bash
kctl node vgpu enable node-7 --vendor intel --host-card 0000:03:00.0 --num-vfs 2
kctl update vm vgpu-02 --vgpu intel-2vf
```

`kctl describe node` prints the stored vGPU host record. `kind: NodeVgpu` is applied with `kctl apply -f`. See `docs/nvidia-ai-enterprise-vgpu.md` and the Intel and AMD section of `docs/gpu-passthrough.md`.

Apply an operator Nix module to selected nodes:

```bash
kctl create nix-config node-config -f ./node-config.nix --node node-21
```

Validate a day-2 disk layout on a node (no writes, structural + classifier check only):

```bash
kctl --node 10.0.0.21:9091 node apply-disk -f ./day2-disk.nix
```

Apply a day-2 disk layout to a single node (requires `controller-managed`
disk-management mode on the node). The node-agent persists the layout to
`/etc/kcore/disk/current.nix` and chains `nixos-rebuild test` then
`nixos-rebuild switch` automatically; pass `--no-rebuild` to skip:

```bash
kctl --node 10.0.0.21:9091 node apply-disk \
  -f ./day2-disk.nix \
  --apply \
  --timeout-seconds 600
```

The legacy `node apply-disko` spelling stays as an alias for one release.

### Declarative DiskLayout via the controller (preferred)

Submit the same Nix body as a controller-managed `DiskLayout` resource so it
is replicated across controllers and reconciled to the target node:

```yaml
kind: DiskLayout
metadata:
  name: prod-data-pool
spec:
  nodeId: node-prod-01
  layoutNixFile: ./day2-disk.nix
```

```bash
kctl diff   -f day2-disk-layout.yaml
kctl apply  -f day2-disk-layout.yaml
kctl get    disk-layouts
kctl describe disk-layout prod-data-pool
kctl delete disk-layout prod-data-pool   # removes it from the controller; does NOT touch the node
```

The controller never touches VMs. If the node-agent's classifier refuses the
layout (the targeted disk currently backs an active kcore volume, an active
LVM PV, or a ZFS pool member), the refusal code surfaces on
`status.refusalReason`. Drain the affected VMs and resubmit the same
manifest — the reconciler retries until the node accepts.

## 7) Image operations

There are two supported VM image flows:

1. URL-backed flow (controller-managed download):
   - `kctl create vm ... --image <https-url> --image-sha256 <sha256>`
2. Node-local upload flow (two-step):
   - `kctl --node <node:9091> node upload-image -f ./disk.qcow2`
   - `kctl create vm ... --image-path /var/lib/kcore/images/<uploaded-name> --image-format qcow2`

Upload flow details:

- `node upload-image` accepts only `raw` and `qcow2`.
- You can force format with `--format raw|qcow2`; if omitted, kctl infers from filename.
- Optional integrity check: `--image-sha256 <hex>`.
- Upload uses chunked gRPC streaming, so large images (for example multi-GB raw disks) are supported.
- Response includes final node-local path, format, size, and computed SHA256.
- ISO uploads are not supported in this workflow.

Example:

```bash
kctl --node 10.0.0.21:9091 node upload-image \
  -f ./debian-12-genericcloud-amd64.qcow2 \
  --name debian12-base.qcow2

kctl create vm web-01 \
  --cpu 2 \
  --memory 4G \
  --network default \
  --storage-backend filesystem \
  --storage-size-bytes 42949672960 \
  --image-path /var/lib/kcore/images/debian12-base.qcow2 \
  --image-format qcow2
```

For a full image-centric guide (including large raw upload and wait-for-ssh flow), see:

- `docs/images.md`

Windows Server uses the same upload and `kctl create vm` flow. The image is
built outside the cluster, and the node boots it with Hyper-V CPU enlightenments.
See [windows-guests.md](./windows-guests.md).

## 8) Network operations

### Create a network

```bash
kctl create network <name> \
  --external-ip <ip> \
  --gateway-ip <ip> \
  [--type <nat|bridge|vxlan>] \
  [--internal-netmask <mask>] \
  [--vlan-id <id>] \
  [--no-outbound-nat] \
  [--ipv6-prefix <prefix/64>] \
  [--ipv6-gateway <prefix::1>] \
  [--east-west-firewall] \
  [--target-node <node-addr-or-id>]
```

| Flag | Required | Default | Description |
|------|----------|---------|-------------|
| `<name>` | yes | — | Network name |
| `--external-ip` | yes | — | Public IP for NAT/DNAT |
| `--gateway-ip` | yes | — | Bridge gateway IP |
| `--type` | no | `nat` | Network type: `nat`, `bridge`, or `vxlan` |
| `--internal-netmask` | no | `255.255.255.0` | Subnet mask |
| `--vlan-id` | no | `0` | 802.1Q VLAN tag |
| `--no-outbound-nat` | no | `false` | Disable masquerade (vxlan only) |
| `--ipv6-prefix` | no | empty | Optional IPv6 /64. Set together with `--ipv6-gateway` |
| `--ipv6-gateway` | no | empty | Bridge gateway, the first address of the prefix |
| `--east-west-firewall` | no | off | Drop VM-to-VM traffic on this bridge |
| `--target-node` | no | auto | Target node |

Examples:

```bash
# NAT network (default)
kctl create network frontend \
  --external-ip 203.0.113.10 \
  --gateway-ip 10.240.10.1

# Bridge network (VMs on physical LAN)
kctl create network lan \
  --type bridge \
  --external-ip 192.168.1.100 \
  --gateway-ip 192.168.1.1

# VXLAN overlay (cross-host L2)
kctl create network cluster \
  --type vxlan \
  --external-ip 203.0.113.10 \
  --gateway-ip 10.250.0.1

# VXLAN without outbound NAT
kctl create network internal \
  --type vxlan \
  --external-ip 203.0.113.10 \
  --gateway-ip 10.251.0.1 \
  --no-outbound-nat

# VXLAN with IPv6 and an east-west filter
kctl create network overlay \
  --type vxlan \
  --external-ip 0.0.0.0 \
  --gateway-ip 10.240.0.1 \
  --ipv6-prefix fd00:10:240::/64 \
  --ipv6-gateway fd00:10:240::1 \
  --east-west-firewall
```

### List and delete networks

```bash
kctl get networks [--target-node <node>]
kctl delete network <name> [--target-node <node>]
```

The list output includes a `TYPE` column showing the network type.

For detailed networking documentation, see `docs/networking.md`.

## 9) Declarative manifest apply

Plan and apply an operator Nix configuration:

```bash
kctl diff -f ./node-config.yaml
kctl apply -f ./node-config.yaml
```

Targeting behavior:

- `kctl apply` sends typed resources to the **controller endpoint**, selected by:
  - `--controller <host:port>`, or
  - current context in `~/.kcore/config`.
- A `NixConfig` selects nodes with `spec.selector`, including `nodeIds`.

Preview only:

```bash
kctl apply -f ./node-config.yaml --dry-run
```

## 10) Complete command reference

Top-level commands:

- `kctl create vm ... --storage-backend <filesystem|lvm|zfs|ceph> --storage-size-bytes <bytes>`
- `kctl create cluster ...`
- `kctl write-node-pki --certs-dir DIR --host HOST --out DIR [--run-controller]` writes node certs from a local cluster CA. `kcore-infect` uses this so the first boot has mTLS material. It does not contact a controller.
- `kctl create vm ... [--extra-network <name>]... [--label key=value]... [--vm-label key=value]... [--anti-affinity <group>]`
- `kctl label vm <name> --label key=value` merges VM labels. `--label` on create is still a node selector.
- `kctl create network <name> --external-ip ... --gateway-ip ... [--type nat|bridge|vxlan] [--no-outbound-nat] [--ipv6-prefix ...] [--ipv6-gateway ...] [--east-west-firewall] [--vlan-id ...] [--target-node ...]`
- `kctl create ssh-key <name> --public-key "ssh-rsa ..."`
- `kctl delete vm ...`
- `kctl delete network <name> [--target-node ...]`
- `kctl delete image ...`
- `kctl delete ssh-key <name>`
- `kctl set vm ... --state <running|stopped>`
- `kctl start vm ...`
- `kctl stop vm ...`
- `kctl migrate vm <id|name> --target-node <node> [--allow-cold-fallback]` (Ceph live migrate, or LVM/ZFS disk mirror then live migrate)
- `kctl migrate reset-session <id|name> --node <node> [--force]` (clear a stranded live-migrate receive session; reports only without `--force`)
- `kctl drain node <node-id> [--target-node <node>]` (cold-reassign all VMs off a node)
- `kctl get migrate-session <id|name> [--node <node>]` (read-only live-migrate receive session state)
- `kctl get vms [name]`
- `kctl get nodes [name]`
- `kctl get networks [--target-node ...]`
- `kctl get ssh-keys`
- `kctl get ceph-cluster` / `kctl describe ceph-cluster <name>`
- `kctl get compliance-report` (full compliance report with per-node breakdown)
- `kctl node disks`
- `kctl node nics`
- `kctl node install --os-disk ... --join-controller ... [--data-disk ...] [--storage-backend filesystem|lvm|zfs] [--disable-vxlan]`
- `kctl create nix-config <name> -f <module.nix> --node <node-id> [--node ...]`
- `kctl diff -f <NixConfig>.yaml`, `kctl apply -f <NixConfig>.yaml`, `kctl get nix-configs [name]`, `kctl delete nix-config <name>`
- `kctl node apply-disk -f ... [--apply] [--timeout-seconds N] [--no-rebuild]` (alias `apply-disko`)
- `kctl apply -f <DiskLayout>.yaml`, `kctl diff -f <DiskLayout>.yaml`, `kctl get disk-layouts`, `kctl describe disk-layout <name>`, `kctl delete disk-layout <name>`
- `kctl pull image <uri>` (legacy/manual path)
- `kctl node approve <NODE_ID>`
- `kctl node reject <NODE_ID>`
- `kctl node cordon <NODE_ID>` — stop placing new VMs here; VMs already on the node stay
- `kctl node uncordon <NODE_ID>` — make a cordoned node schedulable again
- `kctl node delete <NODE_ID>` — remove an empty node and revoke its certificates
- `kctl node vgpu enable <NODE_ID> --host-card <bdf> --url <url> --sha256 <sha256> --file <name.run> [--num-vfs N] [--no-reboot]`
- `kctl node vgpu enable <NODE_ID> --vendor intel|amd --host-card <bdf>[=N] [--num-vfs N] [--no-reboot]` — `=N` gives one card its own virtual function count
- `kctl node vgpu show <NODE_ID>`
- `kctl node vgpu disable <NODE_ID>`
- `kctl node reboot <NODE_ID> [--force]`
- `kctl update vm <name> [--cpu N] [--memory 4G] [--gpu <name>] [--vgpu <profile>]` — GPU changes require a stopped VM
- `kctl apply -f <NodeVgpu>.yaml`
- `kctl create object-user NAME --store STORE` (or `-f <ObjectUser>.yaml`), `kctl delete object-user NAME --store STORE`
- `kctl slurm plan -f <SlurmCluster>.yaml` (or `kctl diff -f`) — action, blocking issues, and per-node roles without changing anything
- `kctl apply -f <SlurmCluster>.yaml`, `kctl get slurm-cluster [NAME]`, `kctl delete slurm-cluster NAME [--force]`
- `kctl slurm drain-node NAME NODE_ID [--reason TEXT]`, `kctl slurm resume-node NAME NODE_ID`, `kctl slurm rotate-munge-key NAME`
- `kctl get cluster-health` — ready nodes, VMs still on not-ready nodes, certificate expiry, replication conflicts
- `kctl backup -o snapshot.sqlite` — consistent copy of the controller database
- `kctl restore controller -f snapshot.sqlite --confirm` — replace the controller database from that snapshot
- `kctl rotate certs --controller <host:port>` (rotate controller cert and push to controller)
- `kctl rotate sub-ca` (generate and push new sub-CA to controller)
- `kctl rotate node-certs --node <NODE_ID> | --all` (force CSR-based node cert rotation; the node keypair never leaves the node)
- `kctl get certificates [--node <id>] [--status active|rotated|revoked|all] [--expiring-within-days N]` (aliases `certs`, `certificate`)
- `kctl get pki-status` (alias `pki`; inventory counts, rotation thresholds, CRL number and window, revocation fail mode, soonest expiries)
- `kctl get crl [-o <file>]` (`.der` writes DER, any other name writes PEM)
- `kctl revoke cert --serial <hex> | --node <id> | --subject <cn> [--reason <rfc5280-reason>]`
- `kctl apply -f ... [--dry-run]`
- `kctl version`

## 11) Common operator patterns

### RBAC bootstrap (per-operator certificates)

After `kctl create cluster`, the context still uses the legacy **`CN=kctl`** client material. That identity is accepted as **cluster-admin only until a `cluster-admin` operator has an issued certificate** (or forever if the controller sets `auth.bootstrap_kctl: true` — not recommended for production).

Day-0 on a fresh cluster:

1. `kctl operator create <name>`
2. `kctl operator grant-role <name> --role cluster-admin` (or `vm-admin` / `read-only` as needed)
3. `kctl operator issue-cert <name>` — writes `~/.kcore/operators/<name>/operator.crt` and `operator.key`
4. Use `kctl --as <name> ...` for later commands, or add `operator: <name>` to the context in `~/.kcore/config`.

Other subcommands: `kctl operator list`, `kctl operator get <name>`, `kctl operator delete <name>`, `kctl operator revoke-role <name> --role <role>`.

Dashboard sign-in: `kctl operator set-password <name>` sets the web password. On a terminal it prompts twice without echo. Otherwise it reads one line from stdin. `kctl operator reset-2fa <name>` clears TOTP and the recovery codes, so the next web login enrolls again. Both commands need cluster-admin and end the operator's web sessions. See [Web listener and dashboard sign-in](./mtls-bootstrap-and-auth.md#4b-web-listener-and-dashboard-sign-in).

See [mTLS bootstrap and authentication](./mtls-bootstrap-and-auth.md) for the role lattice and compliance reporting.

New environment:

1. `kctl create cluster --controller <controller:9090>`
2. Install each node with `kctl --node ... node install ...`
3. Create VMs with `kctl create vm ... --storage-backend ... --storage-size-bytes ... --image <https-url> --image-sha256 <sha256>`

Day-2 operations:

1. inspect with `kctl get ...` (the nodes table includes `CERT EXPIRY` and `LUKS` columns)
2. review compliance posture with `kctl get compliance-report` (crypto, mTLS, access control, encryption at rest, per-node cert and LUKS status)
3. adjust desired VM running state with `kctl set vm ... --state ...` (or `kctl start/stop vm ...`)
4. update operator Nix with `kctl create nix-config ...` or `kctl apply -f <NixConfig>.yaml`
5. for day-2 disk layout changes, prefer declarative `kctl apply -f <DiskLayout>.yaml` (use `kctl diff -f` first); for one-off pushes, `kctl node apply-disk ...` (validate first, then `--apply`)
6. rotate controller cert with `kctl rotate certs --controller <host:port>`
7. rotate sub-CA with `kctl rotate sub-ca`
8. audit the certificate inventory with `kctl get pki-status` and
   `kctl get certificates --expiring-within-days 45`; node certificates rotate
   on their own, so this should normally report nothing to do
9. revoke a compromised identity with `kctl revoke cert --node <id> --reason
   key-compromise` (or `--serial` / `--subject`), then confirm it landed on the
   CRL with `kctl get crl`

## 12) Storage backend examples

Install node with LVM data disk mode:

```bash
kctl --node 192.168.40.105:9091 node install \
  --os-disk /dev/sda \
  --data-disk /dev/nvme0n1 \
  --join-controller 192.168.40.105:9090 \
  --data-disk-mode lvm
```

Create VM with ZFS storage settings:

```bash
kctl create vm app-zfs-01 \
  --image-path /var/lib/kcore/images/ubuntu-24.04.raw \
  --image-format raw \
  --cpu 2 \
  --memory 4G \
  --network default \
  --storage-backend zfs \
  --storage-size-bytes 42949672960 \
  --target-node 192.168.40.105:9091
```

### Ceph VM + migration

After a healthy `CephCluster` (see [`ceph.md`](./ceph.md)):

```bash
kctl create vm app-ceph-01 \
  --storage-backend ceph \
  --storage-size-bytes 42949672960 \
  --image <https-url> \
  --image-sha256 <sha256>

kctl migrate vm app-ceph-01 --target-node node-b
kctl drain node node-a --target-node node-b
```

If a retried migration fails with `ALREADY_EXISTS`, the destination is holding a stranded
receive session. Inspect it before clearing it — clearing one whose receive VMM is still
alive kills an in-flight migration:

```bash
kctl get migrate-session app-ceph-01
kctl migrate reset-session app-ceph-01 --node node-b --force
```

Details: [`vm-migration.md`](./vm-migration.md), including the
[stranded receive session runbook](./vm-migration.md#runbook-a-stranded-receive-session).
