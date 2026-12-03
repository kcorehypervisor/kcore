# Node Install Bootstrap Flow

This document defines the node installation procedure with cluster-scoped PKI material and certificate handoff from `kctl` to the target node.

## Goal

Install a node from live ISO to disk and ensure that, after reboot:
- `kcore-node-agent` can start with valid TLS files in `/etc/kcore/certs`
- the node can join or host the controller as configured
- certificate trust is anchored in the selected cluster CA

The preferred operator path is a declarative `kind: Cluster` (or Terraform
`kcore_cluster`) that lists nodes and a desired `version`. Apply probes the live
ISO, installs missing nodes, and sets the cluster version. `kctl node install`
and `kind: NodeInstall` remain for one-off installs. The agent refuses
`InstallToDisk` unless it is running in live-ISO mode, so an mTLS call cannot
overwrite `/etc/kcore/certs` on an already-installed node.

## Existing Debian or other Linux

On a running systemd Linux server:

```bash
curl -fsSL https://raw.githubusercontent.com/kcorehypervisor/kcore/main/scripts/kcore-infect | sudo bash -s -- --yes --reboot
```

That fetches [`scripts/kcore-infect`](../scripts/kcore-infect) and installs kcoreOS on the filesystem that is already there. The procedure in this document is the one that boots the ISO, wipes a disk, and enrolls LUKS. See [kcore-infect](./kcore-infect.md).

## Cluster-scoped PKI layout

Expected local layout on the operator machine:

- `~/.kcore/config` (contexts with inline base64 cert data)
- `~/.kcore/<cluster-name>/ca.crt` / `ca.key` (root CA)
- `~/.kcore/<cluster-name>/sub-ca.crt` / `sub-ca.key` (intermediate CA)
- `~/.kcore/<cluster-name>/controller.crt` / `controller.key` (first controller cert)
- `~/.kcore/<cluster-name>/kctl.crt` / `kctl.key` (CLI client cert)

`~/.kcore/config` embeds CA, cert, and key as base64-encoded inline data (`ca-data`, `cert-data`, `key-data`). File paths are supported as a fallback but inline data takes precedence. No silent fallback to `~/.kcore/certs/` occurs.

## Procedure

1. Create/select cluster context and PKI.
2. Boot target host from Kcore ISO and confirm `node-agent` API is reachable.
3. Discover target devices (`node disks`, `node nics`).
4. Run `node install` with:
   - OS disk (`--os-disk`), or software RAID1 members (`--raid-disk`, at least two)
   - optional data disks (`--data-disk`; mutually exclusive with `--raid-disk`)
   - optional `--os-partition-size` when using RAID (default `100G`)
   - `--run-controller` for controller nodes, or `--join-controller host:9090` for agent-only nodes
   - optional datacenter id (`dcId`, default `DC1`)
   - multi-document YAML (`kind: Cluster` then `kind: NodeInstall`) via `kctl apply -f` (see `examples/errepi/cluster.yaml`)
5. `kctl` prepares install PKI payload:
   - **Controller node**: loads CA, sub-CA from disk; generates a **fresh controller cert** with CN `kcore-controller-{host}` and a node cert signed by root CA.
   - **Agent-only node**: calls `IssueNodeBootstrapCert` RPC on the target controller, which signs a node cert using its sub-CA. The root CA is loaded from disk.
6. `kctl` sends `InstallToDiskRequest` including cert PEM payload, ordered `controllers`, and `dc_id`.
7. Live `node-agent` writes certs to `/etc/kcore/certs` and starts `install-to-disk`.
8. Installer generates a `disko-config.nix` from install parameters and runs `disko --mode format,mount` to partition, encrypt, format, and mount disks declaratively. The LUKS root device is read from `cryptsetup status cryptroot` after that, not guessed from the disk name.
9. Installer copies `/etc/kcore/*`, binaries, and NixOS config into `/mnt` on target disk. For key-file unlock, the passphrase is stored at `/etc/kcore/recovery/crypto_keyfile.bin` on both the live system (so `nixos-install` can put it in the initrd) and the installed system (so a later rebuild can too). It is not copied onto the unencrypted ESP. Data disks accept the same `nvme0n1` or `/dev/nvme0n1` forms as the OS disk, and must not be that disk.
10. The installer builds the NixOS system in the installer store with substituters left enabled, copies that closure onto the target disk, and installs it with `nixos-install --system`. Evaluating the flake in the target store hits the Nix 2.31 `copyInputToStore` assertion for path inputs that already have a nar hash. Disabling substituters makes the installer build that system from source. The host then reboots from the installed disk.
11. Installed services read `/etc/kcore/certs/*` and start successfully.
12. Installer writes `/etc/kcore/disko-management-mode=installer-only` to enforce safe default ownership split.

## Detailed flowchart

```mermaid
flowchart TD
  user[Operator] --> createCluster["kctl create cluster<br/>--name clusterName"]
  createCluster --> clusterDir["Create ~/.kcore/clusterName<br/>with CA and certs"]
  clusterDir --> selectCtx["Set current context<br/>in ~/.kcore/config"]

  user --> bootIso["Boot target host<br/>from Kcore ISO"]
  bootIso --> nodeAgentLive["Live node-agent<br/>host:9091"]

  user --> discover["kctl node disks/nics<br/>--node host:9091"]
  discover --> installCmd["kctl node install<br/>os-disk, data-disk,<br/>join-controller, dc-id"]

  installCmd --> loadCtx["Resolve context<br/>and cluster cert dir"]
  loadCtx --> installMode{"--run-controller?"}

  installMode -->|Yes| loadClusterPki["Load CA + sub-CA<br/>from cert dir"]
  loadClusterPki --> genCtrlCert["Generate fresh controller cert<br/>CN=kcore-controller-{host}"]
  genCtrlCert --> genNodeCert["Generate node cert<br/>CN=kcore-node-{host}"]
  genNodeCert --> buildReq["Build InstallToDiskRequest<br/>with PEM payload"]

  installMode -->|"No (agent only)"| bootstrapRpc["IssueNodeBootstrapCert RPC<br/>controller signs with sub-CA"]
  bootstrapRpc --> buildReq

  buildReq --> sendRpc["NodeAdmin.InstallToDisk RPC<br/>controllers + dc_id"]

  sendRpc --> writeBootstrap["node-agent writes<br/>/etc/kcore/certs/*"]
  writeBootstrap --> runInstaller["Spawn install-to-disk<br/>--controller ... --dc-id"]
  runInstaller --> genDisko["Generate disko-config.nix<br/>from install parameters"]
  genDisko --> diskoRun["disko --mode format,mount<br/>OS disk LUKS + data disks"]
  diskoRun --> copyKcore["Copy /etc/kcore<br/>and binaries to /mnt"]
  copyKcore --> writeNixos["Write /mnt/etc/nixos<br/>configuration.nix"]
  writeNixos --> nixosInstall["nixos-install"]
  nixosInstall --> rebootHost["Reboot from<br/>installed disk"]

  rebootHost --> startServices["systemd: node-agent<br/>and optional controller"]
  startServices --> tlsReady["Services load certs<br/>bind 9091 / 9090"]
  tlsReady --> healthy["Node reachable<br/>ready for reconciliation"]
```

## Management listen address (NIC selection)

By default the installed node-agent, controller, dashboard and sshd bind to
all addresses (`0.0.0.0`), and the firewall opens their ports on every NIC.
On a server with a public NIC and a private (vRack) NIC, the management plane
should listen on the private address only. Name the NIC and its static IPv4
CIDR in the NodeInstall spec or on the CLI:

```yaml
kind: NodeInstall
metadata:
  name: pmv1c7xs-waw1
spec:
  node: 57.128.232.65:9091          # live ISO, reached on its public IP for the install
  runController: true
  listen:
    interface: eth1                  # NIC that carries the management plane after install
    address: 10.10.5.2/24            # static IPv4 CIDR on that NIC
  raid:
    level: 1
    disks: [/dev/nvme0n1, /dev/nvme1n1]
```

```bash
kctl --node 57.128.232.65:9091 node install ... \
  --listen-interface eth1 --listen-address 10.10.5.2/24
```

Both fields are required together. Unknown fields are rejected.

What changes on the installed system:

- `networking.interfaces.<interface>` is static with `<address>`. It is not
  bridged into `br0`, so the default-route NIC keeps its role for VMs.
- The node-agent (`listenAddr`, 9091), controller (`listenAddr`, 9090), its
  web listener (`services.kcore.dashboard.listenAddress`, 9443), its CRL/OCSP
  endpoint (`pki.httpListenAddr`, 9092), VictoriaMetrics (8428) and
  node_exporter (9100) bind to `<address>`. The controller dials its own
  node-agent on that address too.
- `sshd` listens on `<address>:22` only.
- `networking.firewall.interfaces.<interface>` opens 22, 9091 and the controller
  ports on that NIC. The global TCP allowlist is empty. VXLAN (UDP 4789) stays
  global, as before.
- The node certificate and the controller certificate are issued for
  `<address>`, the IP the controller dials. Node rotation keeps that SAN.
- `kctl` records `<address>:9090` as the controller in the local context after
  install, so later commands go over the management network.

The interface must not be the default-route NIC: the installer refuses it
because that NIC is bridged into `br0`. The live ISO keeps listening on all
addresses during the install; the restriction applies after the reboot.

Reaching a node afterwards means reaching its management network (for example
through a vRack-connected host or VPN). Without that route, `kctl` can no
longer reach it.

The installed system boots with systemd-boot from an ESP, so the live ISO must
be booted in UEFI mode (on OVH, the KVM virtual media boot). `install-to-disk`
refuses to touch the disks when the live system came up in legacy BIOS mode.

## Declarative disk layout (disko)

The live ISO's `install-to-disk` script uses [disko](https://github.com/nix-community/disko) for declarative disk partitioning, LUKS encryption, and filesystem creation. Disko replaces imperative `parted` / `cryptsetup` / `mkfs` commands with a single Nix-evaluated device graph. See also [storage](storage.md) for how data disks and VM backends relate.

### Install-time: RPC fields to disko-config.nix to format + mount

The `install-to-disk` script renders `InstallToDiskRequest` fields into a `/tmp/disko-config.nix` that describes the full device graph, then runs `disko --mode format,mount --root-mountpoint /mnt` to apply it.

**OS disk layout** (always present):

| Partition | Type | Content |
|-----------|------|---------|
| ESP | 512 MiB FAT32 | `/boot` (systemd-boot) |
| root | remaining space | LUKS2 ext4 `/` |

LUKS unlock method is auto-detected (TPM2 when `/sys/class/tpm/tpm0` exists, otherwise key-file). TPM2 enrollment happens after `nixos-install`.

When TPM2 is used, the installer now captures the generated recovery key as a root-only artifact:

- installed node: `/etc/kcore/recovery/luks-recovery-key.txt`
- live installer env: `/var/log/kcore/recovery-keys/<nodeId>-<timestamp>.txt` (or explicit `--recovery-key-output /path/file.txt`)

The artifact includes metadata (`nodeId`, disk/root UUID, creation timestamp) and a `recoveryKeySha256` fingerprint for audit/escrow workflows.

**Data disk layout** (when `--data-disk` is passed):

| Backend | disko content |
|---------|---------------|
| filesystem | GPT, single ext4 partition mounted at `/var/lib/kcore/volumes` |
| lvm | GPT, LVM PV, VG (named per `--lvm-vg-name`, default `vg_kcore`) |
| zfs | GPT, ZFS partition, zpool (named per `--zfs-pool-name`, default `tank0`) |

VGs and zpools are **created at install time** by disko. LVs / zvols are created later by `node-agent` on demand.

```mermaid
flowchart TD
  intent["InstallToDiskRequest fields<br/>os-disk, data-disks,<br/>storage-backend, lvm/zfs names"]
  render["install-to-disk renders<br/>disko-config.nix"]
  diskoRun["disko --mode format,mount<br/>--root-mountpoint /mnt"]
  hwcfg["nixos-generate-config<br/>--root /mnt"]
  copyBin["Copy binaries, certs,<br/>kcore YAML configs"]
  cfg["Write configuration.nix<br/>with LUKS boot config"]
  build["nix build in the installer store<br/>substituters enabled"]
  copyClosure["nix copy closure to /mnt"]
  install["nixos-install --system"]
  tpmEnroll["TPM2 enrollment<br/>if tpm2 method"]
  reboot["Reboot from<br/>installed disk"]
  match["node-agent.yaml storage<br/>matches VG / pool in layout"]

  intent --> render
  render --> diskoRun
  diskoRun --> hwcfg
  hwcfg --> copyBin
  copyBin --> cfg
  cfg --> build
  build --> copyClosure
  copyClosure --> install
  install --> tpmEnroll
  tpmEnroll --> reboot
  reboot --> match
```

### Files on the installed system

After install, the following disko-related files are saved on the node:

- `/etc/nixos/disko-config.nix` -- the exact device graph used at format time (reference and day-2 use)
- `/etc/nixos/modules/kcore-disko.nix` -- NixOS module with `kcore.disko.*` options for generating disko layouts
- `/etc/kcore/disko-management-mode` -- disko ownership mode (`installer-only` by default)

### NixOS module: `modules/kcore-disko.nix`

A NixOS module that generates `disko.devices` from high-level options:

- `kcore.disko.osDisk` -- block device path (e.g. `/dev/sda`); ignored when `raidDisks` is set
- `kcore.disko.luksPasswordFile` -- path to LUKS passphrase file (format-time only)
- `kcore.disko.dataDisks` -- list of data disk device paths (mutually exclusive with `raidDisks`)
- `kcore.disko.raidDisks` -- software RAID1 members; each gets ESP + os + data partitions
- `kcore.disko.osPartitionSize` -- size of the OS RAID partition (default `"100G"`)
- `kcore.disko.storageBackend` -- `"filesystem"`, `"lvm"`, or `"zfs"`
- `kcore.disko.lvm.vgName` / `kcore.disko.zfs.poolName` -- backend-specific names

This module can be imported on any system that has the disko NixOS module available.

### Day-2: evolving layout on a running node

Formatting is never implicit on every boot. Day-2 changes follow these rules:

- **Add data disks only**: write a new disko config for the new devices, run `disko --mode format,mount`, then `nixos-rebuild switch` or `ApplyNixConfig` to update `fileSystems`.
- **Reshape OS root / repartition system disk**: this is a **reinstall-class** event requiring rescue ISO or node replacement.

The installed node has `disko` available in `environment.systemPackages` for day-2 formatting of new data devices.

Safe ownership split:

- `installer-only` mode blocks controller/kctl apply actions.
- `controller-managed` mode allows `ApplyDiskoLayout` / `kctl node apply-disko --apply`.
- promotion from installer-only to controller-managed is explicit operator action.

```mermaid
flowchart TD
  run["Installed node<br/>running kcore"]
  publish["Operator or controller<br/>publishes updated disko config"]
  scope{"What changes?"}
  data["Add / reshape<br/>data disks only"]
  oneshot["disko --mode format,mount<br/>new devices only"]
  apply["nixos-rebuild switch<br/>or ApplyNixConfig"]
  os["Reshape OS root<br/>repartition system disk"]
  maint["Maintenance:<br/>rescue ISO or reinstall"]
  run --> publish
  publish --> scope
  scope --> data
  data --> oneshot
  oneshot --> apply
  apply --> run
  scope --> os
  os --> maint
  maint --> run
```

## Verification checklist

- On live ISO (before install):
  - `kctl --node <host:9091> --insecure node disks`
  - `kctl --node <host:9091> --insecure node nics`
- During install:
  - install response includes accepted status and log path
  - logs show disko format+mount success and full installer progression
- After reboot:
  - `findmnt /` shows root on installed disk
  - `/etc/kcore/certs` exists with expected files
  - `/etc/nixos/disko-config.nix` exists with the device graph
  - `/etc/kcore/disko-management-mode` exists and is `installer-only` by default
  - if TPM2 was used: `/etc/kcore/recovery/luks-recovery-key.txt` exists and is mode `0400`
  - `systemctl is-active kcore-node-agent` is `active`
  - if same-host controller mode, `systemctl is-active kcore-controller` is `active`
  - if LVM data disks: `vgs` shows expected VG
  - if ZFS data disks: `zpool status` shows expected pool

## Day-2 apply checklist (controller-managed mode)

1. Confirm ownership mode:
   - `cat /etc/kcore/disko-management-mode`
2. If still installer-only, explicitly promote:
   - `echo controller-managed | sudo tee /etc/kcore/disko-management-mode`
3. Validate layout first:
   - `kctl --node <host:9091> node apply-disko -f ./day2-disko.nix`
4. Apply with bounded timeout:
   - `kctl --node <host:9091> node apply-disko -f ./day2-disko.nix --apply --timeout-seconds 600`
5. Reconcile Nix mounts/services:
   - `kctl --node <host:9091> node apply-nix -f ./node-config.nix`

## ISO-to-VM acceptance checklist (regression guard)

Run this sequence on every new ISO candidate:

1. Install first node from live ISO with controller mode:
   - `kctl --node <host:9091> --insecure node install --os-disk <disk> --data-disk <disk> --run-controller`
2. After reboot, verify first-node services:
   - `systemctl is-active kcore-controller kcore-node-agent`
3. Verify disko layout:
   - `lsblk` shows expected partition layout (ESP + LUKS root)
   - `/etc/nixos/disko-config.nix` exists and describes the installed layout
4. Verify image contract:
   - `kctl create vm smoke-no-image` must fail with URL/SHA-required error.
5. Create VM with Debian 12 direct URL + SHA256:
   - `kctl create vm smoke --image https://cloud.debian.org/images/cloud/bookworm/latest/debian-12-genericcloud-amd64.qcow2 --image-sha256 <sha256>`
6. Verify runtime realization (not just DB intent):
   - `systemctl status kcore-vm-smoke`
   - `ls /run/kcore/smoke.sock /run/kcore/smoke.serial.sock`
   - `ls /var/lib/kcore/images/` contains controller-derived cached image path
7. Verify console attach path:
   - `socat -,raw,echo=0,icanon=0 UNIX-CONNECT:/run/kcore/smoke.serial.sock`
