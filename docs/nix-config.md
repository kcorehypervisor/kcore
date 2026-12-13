# Operator Nix (`kind: NixConfig`)

Status: implemented.

`kind: NixConfig` lets an operator configure a node's NixOS in plain Nix,
through `kctl`, YAML or Terraform. It exists so that kcore does not need an API
field for every NixOS option.

Typed kinds stay for what the controller has to reason about: VMs, Ceph,
Kubernetes, PostgreSQL, Slurm. `NixConfig` is for what it does not need to
understand: NTP, sysctl, users, kernel parameters, monitoring agents, packages.

## What a node had before NixConfig

A flake host has no `imports` list to edit. `/etc/nixos/flake.nix` calls
`kcore.lib.mkNode { root = ./.; }`. `mkNode` imports the files named in
`hostFiles` (`flake.nix`) when they exist, plus `kcore-node.json`. Each file has
one writer.

| File | Writer |
| --- | --- |
| `hardware-configuration.nix`, `node.nix` | installer |
| `kcore-node.json` | `kind: Node`, through `ApplyNodeConfig` |
| `kcore-vms.nix` | controller render, through the node's `ApplyNixConfig` |
| `kcore-ceph.nix`, `kcore-slurm.nix`, `kcore-kubernetes.nix`, `kcore-postgresql-cluster.nix` | node agent, from the typed kinds |
| `flake.nix`, `flake.lock`, `legacy-configuration.nix` | version updates |

There was no slot for operator Nix. Two raw paths existed and neither was one:

- `kctl apply -f` on a file with no `kind` overwrites the controller's
  `/etc/nixos/configuration.nix`. `mkNode` does not import that file.
- `kctl node apply-nix` calls the node's `ApplyNixConfig`, which writes
  `kcore-vms.nix`. The controller renders that file again on the next VM change.

Both kctl paths are removed. Operator fragments now go through the typed
`NixConfig` resource.

## Layout

```
/etc/nixos/
  flake.nix  flake.lock            version updates
  hardware-configuration.nix       installer
  node.nix                         installer
  kcore-node.json                  kind: Node
  kcore-vms.nix  kcore-ceph.nix …  typed kinds
  operator.d/                      kind: NixConfig
    chrony.nix                     the fragment, as written by the operator
    chrony.json                    its resolved parameters
    manifest.json                  name, generation and sha256 of each fragment
```

`mkNode` imports every `*.nix` in `operator.d/`, in name order. That is the only
wiring on the Nix side.

- The node agent is the only writer of `operator.d/`. The typed renderers never
  write there, and a `NixConfig` cannot address a path outside it.
- The file name is the resource name, checked with `validate_safe_segment`.
- A host without `/etc/nixos/flake.nix` is refused, with the same "migrate the
  node first" message PostgreSQL clusters use.
- Version updates need no change. `copy_host_tree` copies `/etc/nixos`
  recursively, so `operator.d/` is part of the staged generation. A fragment
  that does not evaluate on the new nixpkgs fails at prepare, before a reboot.

## The resource

```yaml
kind: NixConfig
metadata:
  name: chrony
spec:
  selector:
    nodeIds: [node-103, node-113]
  nix: |
    { pkgs, ... }:
    {
      services.chrony.enable = true;
      environment.systemPackages = [ pkgs.htop ];
    }
```

`selector` has the fields of the `ClusterUpdate` selector: `nodeIds`, `labels`,
`datacenters`, `allNodes`, `controllersOnly`.

`metadata.name` is immutable. Everything under `spec` is mutable. Deleting the
resource removes the files and rebuilds, so the node goes back to the system it
would have without the fragment.

The same resource in each client:

```bash
kctl apply -f chrony.yaml
kctl create nix-config chrony --file chrony.nix --node node-103 --node node-113
kctl diff -f chrony.yaml
kctl get nix-configs chrony
kctl delete nix-config chrony
```

```hcl
resource "kcore_nix_config" "chrony" {
  name = "chrony"
  nix  = file("${path.module}/chrony.nix")

  selector {
    node_ids = ["node-103", "node-113"]
  }
}
```

MCP gets a `nix-config` catalog kind with plan, apply, read and delete.

`--file` and `file()` keep the fragment in a real `.nix` file, so an editor and
`nixfmt` work on it. The API always carries the text inline.

## Keeping fragments and typed config apart

Separate files are not enough. The NixOS module system merges every module, so a
fragment in `operator.d/` could still set `services.kcore.nodeAgent.enable` or
define a VM. Scanning the text does not help either: Nix can build an attribute
path from strings.

The check is done by the module system. `mkNode` adds a guard module. For each
reserved option it reads where the definitions came from
(`options.<path>.definitionsWithLocations`) and adds an assertion that fails
when one of them is a file under `operator.d/`. The message names the file and
the option.

Reserved:

- Trees: `services.kcore.*`, `kcore.*`, `ch-vm.*`. `kcore.operator.*` is the
  exception; it belongs to fragments.
- Options: `networking.hostName`, `system.stateVersion`,
  `nixpkgs.hostPlatform`, `boot.initrd.luks.devices`, `fileSystems` for `/`,
  `/boot` and `/nix`, `networking.bridges.br0`, `networking.interfaces.br0`.
- Unit names: `systemd.services."kcore-*"`.
- `disabledModules` at the top of a fragment.

The list lives in one file that the guard reads and the docs render.

Everything else merges as Nix always does. Lists add up (firewall ports, kernel
modules, system packages). A kcore value set with `mkDefault` can be replaced.
Two plain definitions of the same scalar conflict, and the build says so.

The guard stops mistakes. It is not a security boundary: an operator who may
apply a `NixConfig` is root on the node.

To be proven before anything else is built: an eval test in `tests/` with one
fragment that passes and one fragment per reserved class that is refused.

## Applying

```mermaid
flowchart TD
  apply["PlanNixConfigSpec / ApplyNixConfigSpec"] --> store["controller stores spec, generation + 1"]
  store --> resolve["reconciler: resolve selector and parameters per node"]
  resolve --> check["node: stage a copy of /etc/nixos, write the candidate, build"]
  check -->|build fails| failed["phase failed, Nix error in message; live tree untouched"]
  check -->|builds| write["write operator.d, nixos-rebuild test, then switch"]
  write --> guard["revert timer armed"]
  guard -->|controller confirms| applied["phase applied, observedGeneration = generation"]
  guard -->|no confirmation| reverted["restore operator.d, switch back, phase reverted"]
```

1. The controller sends a node its full set of fragments, not one at a time.
   The agent makes `operator.d/` match the set. Several changes cost one
   rebuild, and a retry is the same request.
2. The agent copies `/etc/nixos` to a staging directory with `copy_host_tree`,
   writes the candidate there and builds the system. A failure leaves the live
   tree as it was.
3. Plan runs step 2 and stops. It reports the units that would restart
   (`switch-to-configuration dry-activate`) and whether the kernel, initrd or
   kernel parameters differ from the booted system, which means a reboot.
4. Activation uses the `ApplyNodeConfig` sequence: back up, `test`, `switch`,
   arm a 300 second revert, wait for the controller to confirm. A fragment that
   takes down the network or the agent is reverted by the node itself.

Rebuilds on a node are already serialized by the agent's apply lock. A VM apply
can supersede a running rebuild. That is safe here: the rebuild that replaces it
builds the same tree, and the reconciler retries until the node reports the
generation.

The revert guard holds one armed generation today, for the `Node` spec. Operator
Nix needs its own slot so the two cannot disarm each other.

### When a fragment breaks a later rebuild

Every VM, Ceph or Kubernetes change rebuilds the whole node, fragments included.
A fragment that built when it was applied can conflict with a later render.

The node fails closed. The operation fails and operator config is never dropped
to make it pass. A dropped fragment could be a firewall rule.

To say who is at fault, the agent builds the staged tree once more without
`operator.d/`. If that builds, the error names the fragment, the `NixConfig`
goes to phase `conflict` on that node, and the node reports the condition.

The cost: a VM cannot land on that node until the fragment is fixed or removed,
and that includes a failover. Placement should skip a node in `conflict` the way
it skips a node that is not ready. The guard keeps the surface small, because a
fragment cannot define the options the typed kinds render.

### Secrets

Nix copies `/etc/nixos` into the store, and the store is world-readable. A
fragment must not contain a secret.

`spec.secretFiles` carries them separately. The agent writes each one to
`/etc/kcore/secrets/<config>/<name>` with mode 0400 before the rebuild, as the
Kubernetes path does with `KubernetesSecretFile`. The fragment refers to the
path. Reads return the names, never the content.

### Who may apply

ClusterAdmin. A fragment is root on every node it selects. Each apply is
recorded with the operator and the sha256 of the fragment.

## Parameters

A fragment can take values from the controller. They are data, not text: the
controller never substitutes into the Nix source, so nothing needs escaping.

```yaml
spec:
  params:
    ntpServer: 192.168.40.1
    seedIp:
      fromNode: { node: node-103, fact: host }
```

The resolved values are written to `<name>.json`. `mkNode` passes them to the
fragment as the module argument `params`.

A value is one of:

- A literal: string, number, boolean, list or map.
- `fromNode`, a fact the controller already has about a node: `host` (the
  registered address without the port), `hostname`, `dcId`, `labels`, and
  `interfaces.<name>.addresses` from the `Node` spec.
- `fromConfig`, an output of another `NixConfig` on a node. See below.

Every fragment also gets `params.self` with the facts of the node it lands on.
One fragment can serve many nodes and still bind to each node's own address.

## Ordering across nodes

The logic stays in Nix. The controller resolves values, orders, waits and rolls.

```yaml
kind: NixConfig
metadata:
  name: consul-seed
spec:
  selector:
    nodeIds: [node-103]
  nix: |
    { params, ... }:
    {
      services.consul = {
        enable = true;
        extraConfig = {
          server = true;
          bootstrap_expect = 1;
          bind_addr = params.self.host;
        };
      };
    }
  ready:
    units: [consul.service]
    tcp: [8301]
    timeoutSeconds: 300
---
kind: NixConfig
metadata:
  name: consul-join
spec:
  selector:
    nodeIds: [node-113, node-118]
  dependsOn: [consul-seed]
  rollout:
    maxParallel: 1
  params:
    seedIp:
      fromNode: { node: node-103, fact: host }
  nix: |
    { params, ... }:
    {
      services.consul = {
        enable = true;
        extraConfig = {
          server = true;
          bind_addr = params.self.host;
          retry_join = [ params.seedIp ];
        };
      };
    }
```

`kctl apply -f` already takes several documents in one file and checks all of
them before it applies the first. A group of fragments is one file. There is no
"stack" kind.

- `dependsOn` names other `NixConfig` resources. The fragment is not sent to any
  node until each dependency is ready on all of its nodes. A `fromConfig`
  reference adds the dependency by itself. A cycle is refused at plan.
- `ready` is checked by the node agent after the switch is confirmed: every
  unit active and up for 20 seconds, every local TCP port accepting. Without
  `ready`, a confirmed switch is ready.
- `rollout.maxParallel` defaults to 1. The rollout stops at the first node that
  fails or reverts.
- A fragment that waits has phase `waiting` and a message that names what it
  waits for.
- The reconciler is level-triggered. When a referenced fact or output changes,
  the dependents resolve again and roll again.

Outputs are the second stage. A fragment sets
`kcore.operator.outputs.<name> = <string>`. After the switch is confirmed the
agent reads the set with `nix eval --json` and reports it in the status. Another
fragment reads it with `fromConfig: { name, node, output }`.

Terraform has the same fields. It can also use its own graph: `depends_on`, and
literal `params` computed from other resources. For that to order correctly,
creating a `kcore_nix_config` returns when the fragment is ready on its nodes.

## Status

Per resource: `generation`. Per node:

| Field | Meaning |
| --- | --- |
| `observedGeneration` | generation the node confirmed |
| `phase` | `pending`, `waiting`, `building`, `applied`, `failed`, `reverted`, `conflict` |
| `message` | tail of the Nix error, or what the fragment waits for |
| `sha256` | hash of the fragment on the node |
| `toplevel` | store path of the system that includes it |
| `outputs` | `kcore.operator.outputs` |

The agent compares `operator.d/` with `manifest.json` when it reports. A file
edited by hand shows as drift and is written again on the next reconcile.

## API

The names `ApplyNixConfig` are taken by the two raw RPCs, so the controller
methods follow `PlanNodeSpec`:

- Controller: `PlanNixConfigSpec`, `ApplyNixConfigSpec`, `GetNixConfigSpec`,
  `ListNixConfigSpecs`, `DeleteNixConfigSpec`.
- Node agent, controller only: `CheckOperatorNix`, `ApplyOperatorNix`,
  `ConfirmOperatorNix`, `GetOperatorNixStatus`.

Proto, controller plan and apply, kctl manifest, Terraform schema, MCP catalog,
`examples/nix-config/` and the site docs change together.

## Order of work

1. Nix: the `operator.d` import in `mkNode`, the `params` argument, the guard,
   the eval test.
2. Node agent: check, apply the full set, confirm, status.
3. Controller: table, the five methods, reconciler, per-node status.
4. kctl, Terraform, MCP catalog, examples, site docs.
5. Parameters with `fromNode` and `params.self`, `dependsOn`, `ready`, rollout.
6. Outputs and `fromConfig`. `secretFiles`.
7. Remove the two raw `ApplyNixConfig` paths: `kctl apply -f` without a `kind`
   and `kctl node apply-nix`. Done.

Steps 1 to 4 are useful without the rest.

## Not in this design

- Outputs that only exist at run time, such as a generated join token. They are
  usually secrets and need `secretFiles` in both directions first.
- A way to let one fragment define a reserved option.
- Extra flake inputs. A fragment gets `pkgs`, `lib`, `config`, `kcore` and
  `params`. Packages come from the nixpkgs the release pins, so an air-gapped
  node needs them in its cache.
- Nodes that are not flake hosts.

## Sketch of the Nix side

Not evaluated yet. The eval test in step 1 decides the final form.

```nix
operatorDir = root + "/operator.d";

operatorModule =
  name:
  let
    file = operatorDir + "/${name}";
    json = operatorDir + "/${lib.removeSuffix ".nix" name}.json";
    params = if builtins.pathExists json then builtins.fromJSON (builtins.readFile json) else { };
    fragment = import file;
  in
  {
    # Definitions keep this location, which is what the guard matches on.
    _file = toString file;
    imports = [
      (
        if builtins.isFunction fragment then
          lib.setFunctionArgs (args: fragment (args // { inherit params; })) (
            removeAttrs (lib.functionArgs fragment) [ "params" ]
          )
        else
          fragment
      )
    ];
  };

operatorModules = lib.optionals (builtins.pathExists operatorDir) (
  map operatorModule (
    builtins.filter (lib.hasSuffix ".nix") (builtins.attrNames (builtins.readDir operatorDir))
  )
);
```
