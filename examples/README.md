# Examples

Manifests for `kctl apply -f`. Preview a change with `kctl diff -f <file>`.

The kind is the directory name, except where one directory holds several kinds (Ceph, ingress, storage, vGPU).

| Directory | What it declares |
| --- | --- |
| [`ceph/`](ceph/) | `CephCluster` (including external and croit), `SharedFilesystem`, `ObjectStore` |
| [`cluster/`](cluster/) | `Cluster` membership |
| [`cluster-update/`](cluster-update/) | `ClusterUpdate` canary rollout |
| [`container/`](container/) | container workload |
| [`errepi/`](errepi/) | lab cluster manifest |
| [`ingress/`](ingress/) | gateway, routes, WAF policy |
| [`kubernetes/`](kubernetes/) | `KubernetesCluster` with `cni: cilium` |
| [`mail/`](mail/) | `MailServer` |
| [`network/`](network/) | bridge VLAN, NAT, VXLAN |
| [`nix-config/`](nix-config/) | operator Nix fragments |
| [`node/`](node/) | `Node` |
| [`node-install/`](node-install/) | install a controller, HA controller, or agent |
| [`object-user/`](object-user/) | object-store user |
| [`operator/`](operator/) | operator identity |
| [`postgresql/`](postgresql/) | PostgreSQL app |
| [`postgresql-cluster/`](postgresql-cluster/) | Patroni cluster |
| [`security-groups/`](security-groups/) | host firewall rules |
| [`slurm/`](slurm/) | Slurm cluster |
| [`ssh-key/`](ssh-key/) | SSH key to inject into guests |
| [`storage/`](storage/) | disk layout, volume, snapshot policy |
| [`vgpu/`](vgpu/) | vGPU host and VM manifests |
| [`vm/`](vm/) | `VM` |

A field the reconciler does not read yet is called out in the file's own comments, and for Ceph in [`docs/ceph-lifecycle.md`](../docs/ceph-lifecycle.md).
