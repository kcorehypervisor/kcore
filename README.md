<p align="center">
  <img src="assets/kcore-logo.png" alt="kcore" width="560">
</p>

# kcore

kcore is a control plane for NixOS hosts running Cloud Hypervisor. You declare a VM, a Ceph cluster, or a Kubernetes cluster. The controller stores that intent and renders Nix. The node agent writes the file and applies it with `nixos-rebuild switch`.

The core is Apache-2.0. Build and run it from source with no subscription. Paid tiers cover signed ISOs, a stable update channel, and support. Licensing is [below](#licensing-and-editions), after the commands.

The apply step is generated Nix, not a call into a hypervisor daemon API. The manifest stays the source of truth, and the running host is a NixOS generation you can read and roll back.

```
kctl or YAML  →  controller (SQLite)  →  nixgen  →  node agent  →  nixos-rebuild  →  cloud-hypervisor
```

Components, mTLS, and the longer command list are under [Components](#components). Manifests for the other resource kinds are in [`examples/`](examples/).

## Try it

You need one machine running kcoreOS (controller and node agent), then three actions: install `kctl`, create the cluster PKI, create a VM.

### 1. Get a host

**Existing Debian, Ubuntu, Fedora, or other systemd Linux, without reimaging.** Root stays on the filesystem that is already there. The script refuses software RAID and an existing LUKS root. The ISO installer is the path that wipes a disk.

```bash
# preview only: writes ./kcore-infect-preview, does not install Nix
curl -fsSL https://raw.githubusercontent.com/kcorehypervisor/kcore/main/scripts/kcore-infect | sudo bash -s -- --dry-run

# replace the bootloader and reboot into kcoreOS
curl -fsSL https://raw.githubusercontent.com/kcorehypervisor/kcore/main/scripts/kcore-infect | sudo bash -s -- --yes --reboot
```

On the first machine that command also runs `kctl create cluster`. The CA key stays in `/root/.kcore/kcore` and is not copied to `/etc/kcore/certs`. After reboot:

```bash
systemctl is-active kcore-controller
systemctl is-active kcore-node-agent
```

Copy `/root/.kcore` to the operator machine, then remove the CA key from the node if that host should not keep it. Details, a second node, and the flags: [kcore-infect](docs/kcore-infect.md).

**Or** boot the kcoreOS ISO from the [latest release](https://github.com/kcorehypervisor/kcore/releases/latest) and install with `kctl --node <host>:9091 node install`. See [node install](docs/node-install-bootstrap-flow.md).

### 2. Install `kctl`, `kcore-controller`, and `kcore-node-agent`

On a node, the ISO or `kcore-infect` already installed the controller and the node agent as NixOS services. Do not copy a `cargo` binary onto Debian and expect that to be the agent.

On the operator machine you only need `kctl`.

From a GitHub release (Linux x86_64, Intel macOS, Apple Silicon): download `kctl` from the [latest release](https://github.com/kcorehypervisor/kcore/releases/latest). The Linux binary is the Nix build of `.#kctl`.

From this repo:

```bash
nix develop -c cargo build --release -p kctl -p kcore-controller -p kcore-node-agent
```

The binaries are `target/release/kctl`, `target/release/kcore-controller`, and `target/release/kcore-node-agent`. `nix build .#kctl` builds the same Linux `kctl` the release ships.

If the first host was installed with `kcore-infect`, skip the next block. The cluster PKI is already in `/root/.kcore`. Point `kctl` at that context.

### 3. Create the cluster

From the operator machine, against a controller that does not have PKI yet:

```bash
kctl create cluster --controller <host>:9090
kctl operator create <name>
kctl operator grant-role <name> --role cluster-admin
kctl operator issue-cert <name>
```

`kctl create cluster` refuses to replace an existing context unless you pass `--force`.

### 4. Create a VM

The node agent must be up and the node approved. Download a cloud image, hash it, then create the guest. `--image` requires `--image-sha256` of that file.

```bash
curl -fsSL -o debian-12.qcow2 \
  https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-generic-amd64.qcow2
sha256sum debian-12.qcow2

kctl create vm web \
  --storage-backend filesystem \
  --storage-size-bytes 21474836480 \
  --image https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-generic-amd64.qcow2 \
  --image-sha256 <sha256-from-the-command-above> \
  --wait
```

The same intent as a manifest is [`examples/vm/debian-lvm.yaml`](examples/vm/debian-lvm.yaml):

```bash
kctl apply -f examples/vm/debian-lvm.yaml
```

Replace the placeholder checksum in that file before you apply it. Default guest user on the generated cloud-init seed is `kcore` with password `kcore`.

## Examples

[`examples/`](examples/) is one directory per manifest kind. Each file is a `kctl apply -f` document (`apiVersion: kcore.io/v1` where the kind uses it). The index is [`examples/README.md`](examples/README.md).

| Kind | Example |
| --- | --- |
| VM | [`examples/vm/`](examples/vm/) |
| Cluster, node install | [`examples/cluster/`](examples/cluster/), [`examples/node/`](examples/node/) |
| Ceph | [`examples/ceph/`](examples/ceph/) |
| Kubernetes | [`examples/kubernetes/prod.yaml`](examples/kubernetes/prod.yaml) |
| Cluster update | [`examples/cluster-update/release.yaml`](examples/cluster-update/release.yaml) |
| PostgreSQL, containers, mail, Slurm, ingress | [`examples/postgresql/`](examples/postgresql/), [`examples/container/`](examples/container/), [`examples/mail/`](examples/mail/), [`examples/slurm/`](examples/slurm/), [`examples/ingress/`](examples/ingress/) |

## Components

- `kcore-controller`: gRPC orchestration API, SQLite-backed desired state, scheduler, and Nix config rendering/push.
- `kcore-node-agent`: node-side gRPC service for admin operations, config apply, install flow, and VM runtime visibility.
- `kctl`: operator CLI for cluster PKI setup, VM lifecycle, node install/admin operations, and image operations.
- `kcore-mcp`: MCP server and Cursor / VS Code plugins. Registry and install steps are in [kcore-mcp/README.md](kcore-mcp/README.md).

## Current project state

- Declarative VM lifecycle is implemented end-to-end (`create/delete/set desired state` -> controller DB -> generated Nix -> node apply).
- Runtime transport security uses mTLS between `kctl`, `kcore-controller`, and `kcore-node-agent` when TLS is configured.
- Certificate Common Name (CN)-based authorization is enforced per gRPC method in secure mode.
- Node installation bootstraps cluster PKI material into `/etc/kcore/certs` on installed systems.
- Cloud Hypervisor runtime status is surfaced from node-agent via API sockets under `/run/kcore`.
- Kubernetes on kcoreOS uses Cilium. `modules/kcore-kubernetes.nix` rejects any other CNI. Dual-CA rotation and in-place upgrades by `spec.version` are operator commands. The unchecked phase list in [docs/README.md](docs/README.md) is an old design plan, not the feature list. See [CHANGELOG.md](CHANGELOG.md).

## Architecture snapshot

- `kctl` sends intent to the controller (and can call the node agent directly for node-scoped operations).
- The controller persists desired state, selects target nodes, and renders `ch-vm.vms` with `nixgen`.
- The node agent writes generated config, runs `nixos-rebuild`, and reports runtime state back to the controller.
- VM networking and units are realized by the `ch-vm` module and executed by `cloud-hypervisor`.

See: [Architecture](docs/Architecture.md)

## Security snapshot

- mTLS is the default production posture; insecure mode is opt-in via `--allow-insecure` / `--insecure`.
- Cluster PKI is created by `kctl create cluster`.
- Node install flow sends only required cert/key material to target nodes; private key files are written with restricted permissions.
- **RBAC**: controller APIs enforce flat roles (`read-only`, `vm-admin`, `cluster-admin`) keyed off operator client cert CN `kctl:<name>` (see [mTLS bootstrap and authentication](docs/mtls-bootstrap-and-auth.md)); legacy `CN=kctl` is retired once a cluster-admin operator has its own certificate.
- Node certificate rotation runs in the controller reconciler. `kctl revoke cert` records an RFC 5280 reason, regenerates the CRL, and the OCSP responder answers `revoked`. Enforcement is a gRPC interceptor after the TLS handshake, because the server TLS config cannot install a custom client-certificate verifier. A revoked peer completes the handshake and is then rejected.

See: [Security model](docs/security.md)

## Operator workflows

- Initialize cluster PKI/context: `kctl create cluster --controller <host:9090>`
- **RBAC bootstrap** (after PKI exists): create at least one named operator and grant `cluster-admin`, issue a per-operator cert, then use `kctl --as <name> ...`:
  - `kctl operator create <name>`
  - `kctl operator grant-role <name> --role cluster-admin` (or `vm-admin` / `read-only`)
  - `kctl operator issue-cert <name>` → writes `~/.kcore/operators/<name>/operator.{crt,key}`
  - Optional default in `~/.kcore/config`: set `operator: <name>` on the context so you do not need `--as` every time.
- Install nodes from live ISO: `kctl --node <host:9091> node install ...`
- Install onto a running Debian, Ubuntu, or other systemd Linux. On that server: `curl -fsSL https://raw.githubusercontent.com/kcorehypervisor/kcore/main/scripts/kcore-infect | sudo bash -s -- --yes --reboot`. See [kcore-infect](docs/kcore-infect.md).
- Create VMs with a direct HTTPS image URL + checksum:
  `kctl create vm <name> --storage-backend <filesystem|lvm|zfs> --storage-size-bytes <bytes> --image <https-url> --image-sha256 <sha256>`
- Create VMs from node-local uploaded image path:
  `kctl --node <host:9091> node upload-image -f <local-image.{qcow2,raw}> ...`
  then `kctl create vm <name> --storage-backend <filesystem|lvm|zfs> --storage-size-bytes <bytes> --image-path <node-path> --image-format <qcow2|raw>`
- Wait for VM readiness:
  `kctl create vm <name> ... --wait` or `kctl create vm <name> ... --wait-for-ssh`
- Manage VM desired state declaratively: `kctl set vm <name> --state <running|stopped>`
- Legacy compatibility aliases remain available: `kctl start vm ...`, `kctl stop vm ...`

Cloud Hypervisor console endpoints:

- API socket: `/run/kcore/<vm-name>.sock`
- Serial socket: `/run/kcore/<vm-name>.serial.sock`
- Example attach from node host: `socat -,raw,echo=0,icanon=0 UNIX-CONNECT:/run/kcore/<vm-name>.serial.sock`

Default guest access on generated cloud-init seeds:

- DHCP leases are served by `kcore-dhcp-<network>.service` and written to `/run/kcore/dnsmasq-<network>.leases`.
- Default VM user is `kcore` with password `kcore` (for first-boot/operator debugging).
- Example from node host:
  `ssh kcore@$(awk 'NR==1 {print $3}' /run/kcore/dnsmasq-default.leases)`

See:

- [kctl commands and workflows](docs/kctl-commands-and-workflows.md)
- [VM images workflow](https://kcorehypervisor.com/docs/user/images.html)
- [Networking model](docs/networking.md)
- [Node install bootstrap flow](docs/node-install-bootstrap-flow.md)
- [mTLS bootstrap and authentication](docs/mtls-bootstrap-and-auth.md)
- [Nix VM config generation](docs/nix-vm-config-generation.md)
- [File structure](docs/file-structure.md)
- [kcore SAN (Ceph)](docs/ceph.md)
- [VM migration (cold / live)](docs/vm-migration.md)
- [Backup, snapshots and volume export](docs/backup.md)

## Developer workflow

Use the Nix flake development environment for reproducible toolchains:

```bash
nix develop
```

Common checks:

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace
cargo fmt --check
cargo audit
```

Pull requests target `main`. How to build, what to run, and what the review expects is in [CONTRIBUTING.md](CONTRIBUTING.md).

CI runs `cargo fmt`, clippy, workspace tests, protobuf checks, and `cargo audit`. A separate workflow runs bounded TLC on the specs in [`specs/tla/`](specs/tla/) and three Kani proofs of the path scanners in `kcore-sanitize` (`dot_dot_check_never_panics`, `assert_safe_path_never_panics`, `assert_safe_path_acceptance_implies_safe`). Those proofs do not cover Nix string escaping. That is proptest. The model names and invariants are in [formal methods](docs/formal-methods-and-verification.md).

**Releases** (version bump, Nix build, GitHub Release assets): [docs/release.md](docs/release.md). Per-version notes are the GitHub Releases. A short map of what is shipped, including Kubernetes, is [CHANGELOG.md](CHANGELOG.md).

## Known gaps

1. VM runtime reconciliation and scheduler placement (capacity, affinity, load) are still thinner than the VM create path.
2. Integration and failure-mode coverage across controller and node interactions is still expanding.
3. Ceph pool manifests do not set `stripe_unit` or Ceph pool flags such as `allow_ec_optimizations`. What you can set is in [Ceph pool tuning](docs/ceph.md#pool-tuning-that-is-not-in-the-manifest).

## What to do next

Run the [quick start](#try-it), or open a manifest under [`examples/`](examples/) and apply it. To change the code, start with [CONTRIBUTING.md](CONTRIBUTING.md).

## Licensing and editions

kcore Community Edition is open source under the **Apache License 2.0** (see [`LICENSE`](LICENSE)). The core platform remains open and buildable from source. **Commercial use of that Apache-2.0 code is not restricted by us** beyond what the licence states.

More detail: [Licensing & editions](https://kcorehypervisor.com/docs/user/licensing.html) (product site).

## Commercial subscriptions

Organizations that want the **official supported distribution** of kcore can purchase a subscription. Subscriptions provide access to **official signed ISO images**, the **stable production update channel**, **tested updates**, and **commercial support**.

## Partner program

We run a **partner program** for resellers, integrators, and service providers. Contact **[team@tacconiconsulting.com](mailto:team@tacconiconsulting.com?subject=kcore%20partner%20program)**.

## Community Edition

Community Edition is suitable for **contributors**, **labs**, **homelabs**, and **evaluation** environments. No subscription is required to build or run from source.

## Production use

For **production** environments, **kcore Standard** or **kcore Premium** is **recommended**.

## Pricing

- **Standard** — £249 / year / CPU socket
- **Premium** — £599 / year / CPU socket
- **Enterprise** — £999 / year / CPU socket (min 8 sockets)

Full tier definitions, support limits, and billing rules: **[PRICING.md](PRICING.md)**.

## Pricing model

Pricing is based on **physical CPU sockets**, not CPU cores. Each occupied CPU socket on each subscribed node requires a subscription. For production clusters, **all nodes should be subscribed at the same level** for repository consistency and support eligibility.

## Licensing FAQ

**Is kcore open source?**
Yes. The Community Edition core is under **Apache-2.0**.

**Can I use kcore without a subscription?**
Yes. You can build and use Community Edition from source without a subscription. Subscriptions apply to the official supported distribution, stable production updates, signed ISOs, and support—not to permission to use the open-source core.

**What does a subscription include?**
See [PRICING.md](PRICING.md). In short: the official supported distribution (signed ISOs, stable production channel, tested updates) and commercial support per tier.

**How is pricing calculated?**
Per **physical CPU socket**, not per core (see [PRICING.md](PRICING.md)).
