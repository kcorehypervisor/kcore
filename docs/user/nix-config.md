# Operator Nix configuration

`NixConfig` installs an operator-owned NixOS module on selected kcoreOS nodes.
Use it for settings that do not have a typed kcore resource, such as NTP,
sysctl values, packages, users, and monitoring agents.

Start with [`examples/nix-config/chrony.yaml`](../../examples/nix-config/chrony.yaml):

```bash
kctl diff -f examples/nix-config/chrony.yaml
kctl apply -f examples/nix-config/chrony.yaml
kctl get nix-configs chrony
kctl delete nix-config chrony
```

For a module kept in its own `.nix` file:

```bash
kctl create nix-config chrony \
  --file chrony.nix \
  --node node-103 \
  --node node-113
```

The command stores the module as `chrony.nix` under
`/etc/nixos/operator.d/` on the selected nodes. The controller builds the
candidate configuration before activation and reports per-node rollout status
through `kctl get nix-configs chrony`.

Every manifest must include `kind: NixConfig`. A kind-less file is rejected;
`kctl apply -f` no longer treats it as raw controller Nix. The old
`kctl node apply-nix` command is also removed.

## Selectors and rollout

`spec.selector` accepts `nodeIds`, `labels`, `datacenters`, `allNodes`, and
`controllersOnly`. A selector is required. `rollout.maxParallel` defaults to
one node at a time.

Use `dependsOn`, `ready`, and `params` when one configuration must wait for
another. [`examples/nix-config/consul.yaml`](../../examples/nix-config/consul.yaml)
shows a seed node followed by joining nodes.

Do not put secrets in `spec.nix`. Nix store content is world-readable. A
fragment is effectively root on every selected node, so applying one requires
the ClusterAdmin role.
