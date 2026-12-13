# Security Groups

Security groups provide ingress policy for NAT networks and for the host
firewall on a node.

## Scope

- Attachment models:
  - VM-level (specific VM id/name)
  - Network-level (network + node)
  - Node-level (host input ports on a node)
- NAT rules can open-and-DNAT in a single rule:
  - host `<protocol>/<hostPort>` exposure
  - optional DNAT to `targetVm:targetPort`
- Node attachments render an `inet kcore-host` table ahead of `nixos-fw`
  (`priority filter - 10`, `policy continue`). Only claimed ports get a
  verdict there; everything else falls through to the NixOS baseline.

## Rule Model

Each rule contains:

- `protocol`: `tcp` or `udp` for NAT; host rules also allow `icmp` and `all`
- `hostPort`: host ingress port (optional for `jump` / `icmp` / `all`)
- `hostPortEnd`: inclusive range end for host rules
- `targetPort`: VM port (defaults to `hostPort` if omitted)
- `sourceCidr`: optional CIDR (defaults to `0.0.0.0/0`)
- `targetVm`: optional VM id/name
- `enableDnat`: if true, adds DNAT to VM private IP (skipped on the host path)
- `chain`: named chain on the group; empty uses the shared `kcore-input` base
- `action`: `accept` (default), `drop`, `reject`, or `jump`
- `jump`: target chain when `action` is `jump`
- `iif`: input interface; empty uses the node attachment interface

## Chains

Chains live on the security group. A chain has `name`, optional `hook`
(`input` / `forward` / `output`), `policy` (`continue` / `accept` / `drop` /
`return`), and `priority` for hook chains. On the host, chain names are
prefixed with the group name so two groups can both define `mgmt`.

A port on an interface is **claimed** when a node rule names it. After the
user rules on that chain, an implicit `drop` for each claimed
`(interface, protocol, port)` is appended. That is what turns
"accept 22 from `192.168.40.0/24`" into a real source restriction in front of
the any-source `nixos-fw` accept.

Apply refuses a node ruleset that claims TCP/22 without an accept, and a hook
`input` chain whose policy is `drop` or `accept`, unless the attachment sets
`allowLockout`.

## YAML Manifest

```yaml
kind: SecurityGroup
metadata:
  name: limburg-mgmt
spec:
  description: source-restrict controller ports on br0
  chains:
    - name: mgmt
      policy: return
  rules:
    - id: enter
      action: jump
      jump: mgmt
      protocol: all
    - id: ssh
      chain: mgmt
      protocol: tcp
      hostPort: 22
      sourceCidr: 192.168.40.0/24
      iif: br0
  attachments:
    - kind: node
      target: node-107
      interface: br0
```

NAT example:

```yaml
kind: SecurityGroup
metadata:
  name: web-ingress
spec:
  description: expose web vm
  rules:
    - id: https
      protocol: tcp
      hostPort: 8443
      targetPort: 443
      sourceCidr: 0.0.0.0/0
      targetVm: web-01
      enableDnat: true
  attachments:
    - kind: network
      target: private
      node: node-1
    - kind: vm
      target: web-01
```

## kctl Commands

- `kctl security-group create -f sg.yaml`
- `kctl security-group apply -f sg.yaml` (reconciles attachments)
- `kctl security-group list`
- `kctl security-group get <name>`
- `kctl security-group delete <name>`
- `kctl security-group attach --name <sg> --kind vm --target <vm>`
- `kctl security-group attach --name <sg> --kind network --target <net> --target-node <node>`
- `kctl security-group attach --name <sg> --kind node --target <node> --interface br0`
- `kctl security-group detach ...`

## Rendering Path

Controller resolves effective SG rules for each network on each node from:

- network attachments
- VM attachments for VMs connected to that network

Resolved NAT rules are rendered into Nix under
`ch-vm.vms.networks.<name>.securityGroupRules`.

Node attachments are rendered as `kcore.hostFirewall.groups` and loaded by
`kcore-host-firewall.service` into `inet kcore-host`.

Host SSH and controller ports stay in `modules/kcore-node.nix`
(`networking.firewall`). A node security group only narrows ports it claims.

## East-west

North-south NAT and DNAT stay as they are. When a network sets
`eastWestFirewall`, rules that name a `targetIp` are also accepted on the
bridge filter before other VM-to-VM traffic on that network is dropped.
Rules without a target IP are not turned into east-west allows. The filter
is off unless the network asks for it. See [networking.md](./networking.md).
