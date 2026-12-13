# Node resource (`kind: Node`)

`kind: Node` describes one physical node: how it is installed and how it is
configured afterwards. One manifest installs the node from the live ISO, or
reconciles it when it is already installed. Applying the same manifest twice
changes nothing. `kind: NodeInstall` still works for one release. It is
translated to a `Node` with a deprecation warning.

```yaml
kind: Node
metadata:
  name: kcorev1c7xs-waw1
spec:
  installer:                     # used only while the node runs the live ISO
    address: 203.0.113.10:9091
    insecure: true
  hostname: kcorev1c7xs-waw1     # immutable
  dcId: WAW1                     # mutable
  controller:
    run: true                    # immutable
    join: []                     # host:9090 endpoints when run is false
  disks:                         # immutable
    raid:
      level: 1
      osSize: 100G
      disks: [/dev/nvme0n1, /dev/nvme1n1]
  storage:                       # immutable
    backend: zfs
    zfsPoolName: tank0
    zfsDatasetPrefix: kcore-
  management:
    address: 203.0.113.10       # mutable on agent-only nodes; refused on controllers
  ssh:
    listenAddresses: [203.0.113.10, 198.51.100.2]   # mutable
    authorizedKeys: ["ssh-ed25519 AAAA... admin@laptop"]
    passwordAuthentication: false
  network:
    interfaces:                  # mutable
      - name: enp2s0f1np1
        addresses: [198.51.100.2/24]
```

Empty `management.address` means all interfaces, as before.

## Canonical spec

`spec_json` is the spec without `installer`, camelCase, keys sorted. The
controller stores it verbatim and compares it field by field. `kctl` builds it.

Immutable fields (a change is refused with the field name): `hostname`,
`disks`, `storage`, `controller.run`, `controller.join`.

Mutable fields: `dcId`, `management.address` (refused on a node with
`controller.run = true`), `ssh.*`, `network.interfaces`.

## Addresses

Every management or SSH address must belong to the node. It is either the
default-route bridge address `br0` (the public IP, DHCP), or an address listed
in `network.interfaces`. The installer and the node agent check this. The
interface that carries the default route can now host the management plane.

## Node-side file: `/etc/nixos/kcore-node.json`

The installer and `ApplyNodeConfig` write this file. It is the only input the
Nix side reads for the management plane. It is in the host flake root, so
`nixos-rebuild` picks it up. A node without the file keeps the previous
behaviour (all interfaces).

```json
{
  "managementAddress": "203.0.113.10",
  "ssh": {
    "listenAddresses": ["203.0.113.10", "198.51.100.2"],
    "authorizedKeys": ["ssh-ed25519 AAAA... admin@laptop"],
    "passwordAuthentication": false
  },
  "interfaces": [
    { "name": "enp2s0f1np1", "cidrs": ["198.51.100.2/24"] }
  ]
}
```

`modules/kcore-node.nix` turns this into sshd `listenAddresses`, root
`authorizedKeys`, `PasswordAuthentication`, the static interface addresses,
the firewall ports per interface, and the `listenAddr` of the dashboard,
metrics and CRL services. The node agent also rewrites `listenAddr` in
`/etc/kcore/node-agent.yaml` and `/etc/kcore/controller.yaml`, because those
are YAML files the agent reads directly.

## Install flow

```mermaid
flowchart TD
  apply["kctl apply -f node.yaml"] --> registered{"node registered at controller?"}
  registered -->|no| state["GetInstallState on installer.address"]
  state -->|live installer| install["InstallToDisk with management config"]
  state -->|installing| wait["report install log path"]
  install --> seed["wait for registration, ApplyNodeSpec generation 1"]
  registered -->|yes| plan["PlanNodeSpec"]
  plan -->|refused field| refuse["error with field list"]
  plan -->|UNCHANGED| done["unchanged"]
  plan -->|mutable change| store["ApplyNodeSpec: generation + 1"]
  store --> reconcile["node reconciler: ApplyNodeConfig"]
  reconcile --> reach["node re-registers on new address; controller dials it"]
  reach --> confirm["ConfirmNodeConfig(generation)"]
  confirm --> applied["phase applied, observedGeneration = generation"]
  reconcile -->|no confirmation| revert["node reverts itself"]
```

## Day-2 safety

`ApplyNodeConfig` uses the switch guard from `system_update.rs`:

1. Back up `kcore-node.json`, `node-agent.yaml` and `controller.yaml` into
   `/var/lib/kcore/node-config-backup/<generation>/`.
2. Write the new files and run `nixos-rebuild switch` as a transient unit.
3. Arm a revert timer of 300 seconds. `ConfirmNodeConfig` with the same
   generation disarms it.
4. If the timer fires, restore the backup and switch back.

The revert waits for the controller, not for local health. A local health
check cannot see that the new address is unreachable.

## Controller API

`PlanNodeSpec`, `ApplyNodeSpec`, `GetNodeSpec` and `ListNodeSpecs` (ClusterAdmin
for writes). Each returns `action` (CREATED, UPDATED or UNCHANGED), the changed
fields, and any refused fields. `kctl diff -f` calls `PlanNodeSpec`.

Node-agent RPCs: `GetInstallState` (plaintext allowed on the live ISO),
`ApplyNodeConfig` and `ConfirmNodeConfig` (controller only).
