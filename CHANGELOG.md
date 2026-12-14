# Changelog

GitHub Releases hold the notes for each tag. This file says what an operator can rely on when a doc and a release note disagree.

## Kubernetes on kcoreOS

The CNI that ships is Cilium. `proto/controller.proto` documents `cni` as `"cilium"`. `modules/kcore-kubernetes.nix` defaults to Cilium and refuses any other value (`Only 'cilium' CNI is currently supported`). The manifest that matches the code is [`examples/kubernetes/prod.yaml`](examples/kubernetes/prod.yaml).

Docs that still say Calico VXLAN, including the unchecked 11-phase list in [`docs/README.md`](docs/README.md) and parts of [`docs/kubernetes-quickstart.md`](docs/kubernetes-quickstart.md), are the earlier design. They are not the install path. Copying `cni: calico` into a manifest fails that assertion.

Commands that exist on current `main`:

- `kctl kubernetes plan` and `kctl kubernetes apply`
- dual-CA rotation: `kctl kubernetes rotate-ca <cluster> --step begin|reissue|retire` ([docs/kubernetes-dual-ca-rotation.md](docs/kubernetes-dual-ca-rotation.md))
- in-place upgrade: set `spec.version` and apply again. One minor version per apply. Control planes first, then workers
- scale and delete, as documented in the quick start

CSI, etcd backups, and the volume guide are in [`docs/kubernetes-volumes.md`](docs/kubernetes-volumes.md). Nothing here is a claim that every design-doc phase has been run on hardware.

## Ceph erasure profiles

`CephCluster.spec.erasureProfiles` sets `stripe_unit` (0 leaves 4096; 16384 is the Tentacle value). `ecOptimizationsDefault` sets `osd_pool_default_flag_ec_optimizations`. An erasure pool can set `allowEcOptimizations` and `allowEcOverwrites`. See [docs/ceph.md](docs/ceph.md#erasure-stripe-unit-and-fastec). They ship in 1.0.1. The 1.0.0 tag does not include them.

## Releases

Notes for 1.0.1 are in [RELEASE_NOTES.md](./RELEASE_NOTES.md) and on the GitHub release. Schema 88. 1.0.1 adds erasure profile `stripeUnit` and the FastEC pool flags. A 1.0.0 peer stays inside the window.

- [v1.0.1](https://github.com/kcorehypervisor/kcore/releases/tag/v1.0.1)
- [v1.0.0](https://github.com/kcorehypervisor/kcore/releases/tag/v1.0.0)
- [v0.9.1](https://github.com/kcorehypervisor/kcore/releases/tag/v0.9.1)
- [v0.8.3](https://github.com/kcorehypervisor/kcore/releases/tag/v0.8.3)
- [v0.8.2](https://github.com/kcorehypervisor/kcore/releases/tag/v0.8.2)
- [v0.8.0](https://github.com/kcorehypervisor/kcore/releases/tag/v0.8.0)
- [v0.7.0](https://github.com/kcorehypervisor/kcore/releases/tag/v0.7.0)
- [v0.6.1](https://github.com/kcorehypervisor/kcore/releases/tag/v0.6.1)
- [v0.5.0](https://github.com/kcorehypervisor/kcore/releases/tag/v0.5.0)
- [v0.3.0](https://github.com/kcorehypervisor/kcore/releases/tag/v0.3.0)
- [v0.2.0](https://github.com/kcorehypervisor/kcore/releases/tag/v0.2.0)
