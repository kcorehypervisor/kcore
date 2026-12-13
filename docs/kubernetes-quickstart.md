# Kubernetes on kcore - Quick Start

**CNI:** Cilium only. `modules/kcore-kubernetes.nix` fails the build when `cni` is anything else. Use [`examples/kubernetes/prod.yaml`](../examples/kubernetes/prod.yaml). The Calico YAML and `calico-system` commands later in this file are the old design. Do not apply them.

**What the commands below do:** `kctl kubernetes plan` / `apply`, scale, dual-CA rotation (`rotate-ca`), and in-place upgrade by changing `spec.version`. Feature state is summarized in [CHANGELOG.md](../CHANGELOG.md).

## What This Provides

- Kubernetes on kcoreOS nodes, declared as `kind: KubernetesCluster`
- High availability: control plane nodes with stacked etcd and a keepalived VIP, as in the example
- Cilium (`cni: cilium`), native routing or tunnel, installed by the node module
- Apply, scale, CA rotation, and version upgrade through `kctl kubernetes`

## Architecture

```
┌─────────────────────────────────────────────────────────────────┐
│                  Management Network (192.168.40.0/24)           │
└─────────────────────────────────────────────────────────────────┘
                                  │
                    ┌─────────────┴──────────────┐
                    │  VIP: 192.168.40.200:6443  │
                    │  (keepalived managed)      │
                    └─────────────┬──────────────┘
                                  │
        ┌─────────────────────────┼─────────────────────────┐
        │                         │                         │
    ┌───▼────┐               ┌────▼───┐               ┌────▼───┐
    │ CP-1   │               │ CP-2   │               │ CP-3   │
    │ .105   │◄──────etcd────┤ .107   │◄──────etcd────┤ .119   │
    │        │               │        │               │        │
    │ • api  │               │ • api  │               │ • api  │
    │ • etcd │               │ • etcd │               │ • etcd │
    │ • sched│               │ • sched│               │ • sched│
    │ • c-mgr│               │ • c-mgr│               │ • c-mgr│
    └────────┘               └────────┘               └────────┘

        ┌────────────────────────────────────────────────┐
        │              Worker Nodes                      │
        └────────────────────────────────────────────────┘
        │                    │                    │
    ┌───▼────┐          ┌────▼───┐          ┌────▼───┐
    │ W-1    │          │ W-2    │          │ W-3    │
    │ .103   │          │ .104   │          │ .106   │
    │        │          │        │          │        │
    │ kubelet│          │ kubelet│          │ kubelet│
    └────────┘          └────────┘          └────────┘

┌─────────────────────────────────────────────────────────────────┐
│           Pod Network (10.244.0.0/16 - Cilium)                  │
│                   Service CIDR (10.96.0.0/12)                   │
└─────────────────────────────────────────────────────────────────┘
```

## Network Details

| Network | CIDR | Purpose |
|---------|------|---------|
| Management | 192.168.40.0/24 | kcore control, Kubernetes API |
| Ceph | 192.168.47.0/24 | Existing, untouched |
| Pods | 10.244.0.0/16 | Pod CIDR. Routing is Cilium, not Calico. |
| Services | 10.96.0.0/12 | ClusterIP range |
| API VIP | 192.168.40.200 | Highly available API endpoint |

## Example Cluster Declaration

Start from [`examples/kubernetes/prod.yaml`](../examples/kubernetes/prod.yaml). The block that used to sit here set `cni: calico` and `calicoConfig`. The module rejects that. A minimal spec:

```yaml
kind: KubernetesCluster
metadata:
  name: lab-ha
spec:
  clusterCidr: 10.244.0.0/16
  serviceCidr: 10.96.0.0/12
  clusterDns: 10.96.0.10
  apiServerEndpoint: 192.168.40.200:6443
  cni: cilium
  cilium:
    mode: native-routing
    mtu: 1500
    tunnel: disabled
  controlPlaneNodes:
    - nodeId: node-105
      advertiseAddress: 192.168.40.105
      iface: enp6s0
      initialCluster: true
  highAvailability:
    enabled: true
    vipAddress: 192.168.40.200
    vipInterface: enp6s0
```

Where this page still says Calico, or `controlPlane.nodes`, the example file and `modules/kcore-kubernetes.nix` win.

## Operator Workflow

### 1. Plan (Dry-Run)

```bash
kctl kubernetes plan -f lab-cluster.yaml
```

This will:
- Check all nodes are reachable
- Verify interfaces exist
- Verify addresses are configured
- Check ports are available (6443, 2379, 2380, 10250)
- Check CIDRs don't overlap
- Dry-build Nix configuration
- Show what will be deployed

**Sample output:**
```
✅ Plan OK

Action: create

Node plans:
  node-105 - ✅ (control-plane, bootstrap)
  node-107 - ✅ (control-plane, join)
  node-119 - ✅ (control-plane, join)
  node-103 - ✅ (worker)
  worker-2 - ✅ (worker)
  worker-3 - ✅ (worker)

Nix preview (first control plane):
{ ... }: {
  kcore.kubernetes = {
    enable = true;
    role = "control-plane";
    advertiseAddress = "192.168.40.105";
    ...
  };
}
```

### 2. Apply (Create Cluster)

```bash
kctl kubernetes apply -f lab-cluster.yaml
```

**What happens:**
1. Bootstrap control plane on node-105 (generates PKI, starts etcd, kube-apiserver)
2. Wait for API server ready
3. Join node-107 and node-119 to control plane (add to etcd cluster)
4. Wait for etcd quorum (3/3 members)
5. Join all 3 workers
6. Install Cilium (the node module runs `cilium install`)
7. Wait for all nodes Ready

**Duration:** ~10-15 minutes (includes image pulls)

### 3. Verify

```bash
# Get cluster status
kctl kubernetes get lab-ha

# Check health
kctl kubernetes health lab-ha

# Access via kubectl (admin kubeconfig on control planes)
ssh node-105 'kubectl get nodes'
```

**Expected output:**
```
NAME        STATUS   ROLES           AGE   VERSION
node-105    Ready    control-plane   5m    v1.28.x
node-107    Ready    control-plane   4m    v1.28.x
node-119    Ready    control-plane   4m    v1.28.x
node-103    Ready    worker          3m    v1.28.x
worker-2    Ready    worker          3m    v1.28.x
worker-3    Ready    worker          3m    v1.28.x
```

### 4. Deploy Test Workload

```bash
ssh node-105
export KUBECONFIG=/var/lib/kubernetes/admin.conf

kubectl create deployment nginx --image=nginx --replicas=6
kubectl get pods -o wide

# Expected: 2 pods per worker node
```

### 5. Test HA Failover

```bash
# On node-107, stop API server
ssh node-107 'sudo systemctl stop kube-apiserver'

# keepalived checks the local API server's /livez every second. After two
# misses the node gives up the VIP and node-105 or node-119 takes it, about
# 2 seconds of failed requests. kubectl keeps working through the VIP.

# Verify
kubectl --kubeconfig=... --server=https://192.168.40.200:6443 get nodes

# Restore
ssh node-107 'sudo systemctl start kube-apiserver'
```

## Common Operations

### Cluster CA expiry (dual-CA)

When status shows `CA expiry: … plan a dual-CA rotation`, replace the CA in three steps. Run each one after the previous roll has finished. Details and rollback are in [kubernetes-dual-ca-rotation.md](./kubernetes-dual-ca-rotation.md).

```bash
kctl kubernetes rotate-ca lab --step begin --yes     # snapshot, new CA, old+new trust
kctl kubernetes certs lab                            # wait until "rolling" is gone
kctl kubernetes rotate-ca lab --step reissue --yes   # every leaf under the new CA
kctl kubernetes rotate-ca lab --step retire --yes    # drop the old CA
```

Leaf renewals (`kctl kubernetes rotate-certs`) do not replace the CA, and are refused while a CA rotation is in progress.

### Scale Cluster (Add Worker)

The worker must already be an approved kcore node. `kctl kubernetes scale` joins it. Applying a manifest whose membership differs from the cluster scales that difference. A node added after the first create uses `initial-cluster-state=existing` and does not bootstrap etcd again. Workers do not join etcd.

```bash
kctl kubernetes scale lab --add-workers node-108:192.168.40.108
kctl kubernetes scale lab --remove node-108
```

`--remove` cordons and drains the node, then deletes it from the API. A control-plane node leaves the etcd member list first. The command refuses a removal that would drop etcd below quorum, and it refuses to remove the last control-plane node.

When a control plane joins or leaves, the control planes that stay are re-rendered one at a time so their keepalived peer lists match the new member set. For a join this happens before the new node is configured; otherwise the new node would not hear the VIP holder and would claim the VIP too. The refresh reloads keepalived and does not restart etcd, because etcd reads its initial member list from `/etc/kubernetes/etcd-bootstrap.env` and only uses it when it creates its data directory. Workers get the `node-role.kubernetes.io/worker` label from the controller when they join.

### Drain Node for Maintenance

A host generation update cordons and drains a Kubernetes member before the new NixOS generation is activated, one member at a time, then uncordons it after the node is Ready on that generation. A drain that does not finish within 300s does not activate the generation. Nodes that are not members of a cluster are updated without a cordon. `drainVms` is only the virtual-machine flag.

```bash
kctl update cluster apply -f cluster-update.yaml
```

### Update Cluster (e.g., Change MTU)

Edit the manifest. The field the module reads is Cilium's MTU:

```yaml
  cilium:
    mtu: 1400
```

Then:
```bash
kctl kubernetes plan -f lab-cluster.yaml   # Shows "update" action
kctl kubernetes apply -f lab-cluster.yaml  # Rolling update
```

The cluster goes to phase `reconfiguring` and the controller pushes the configuration one node at a time, control planes first. Each node's rebuild has to finish, and a control plane's etcd has to be whole again, before the next node starts, so a change that restarts etcd or the API server never takes them down on two control planes at once. `kctl kubernetes get` shows which node is being applied. If a rebuild fails the cluster goes `degraded` with a message starting `configuration rollout stopped` and the Nix error line; fix the cause and apply again.

Applying the same manifest again is also how a ready cluster picks up a newer kcore Kubernetes module after the node agents were upgraded: a ready cluster is not re-rendered on its own.

A cluster that has lost etcd quorum gets the configuration on every node at once instead, since one node at a time could never bring etcd back.

### Upgrade Kubernetes

The Kubernetes version lives in the same manifest. Change `spec.version` and apply it again:

```yaml
spec:
  version: 1.36.6   # empty or absent means the version in the host nixpkgs pin
```

```bash
kctl kubernetes apply -f lab-cluster.yaml   # plan shows "upgrade"
kctl kubernetes get lab                      # phase, progress, and each node's version
```

The controller upgrades one node at a time. Control-plane nodes go first, then workers, because a kubelet must not be newer than the API servers it talks to. Before each node it waits until every etcd member is healthy and the API answers. Each node, control planes included, is cordoned and drained first, because a tainted control plane can still run pods that tolerate the taint. The next node starts only after this one's kubelet reports the new version and is Ready; then it is uncordoned. The cluster stays in phase `upgrading` until the last node is done, then returns to `ready`.

Versions come from [`modules/kubernetes-releases.json`](../modules/kubernetes-releases.json). The host pin uses `pkgs.kubernetes`; any other listed version uses the upstream release binaries from `dl.k8s.io`, checked against the hashes in that file, so nodes download them instead of compiling Kubernetes. Adding a release means adding its five binary hashes there.

Rules:

- One minor version per apply (1.35 to 1.36, then 1.36 to 1.37). A skip, a downgrade, or changing the target while an upgrade is running needs `--force`. A forced downgrade still goes control planes first, which Kubernetes does not support; use it only to recover.
- Do not change the node list in the same apply as the version. A version change is refused while the cluster is bootstrapping or scaling.
- If a drain times out or a rebuild fails, the node is uncordoned, the cluster goes `degraded` with a message starting `Kubernetes upgrade stopped`, and the remaining nodes are left alone. Fix the node and apply the same manifest again to resume.
- The controller keeps each node's progress, so a controller restart resumes the rollout.

### Delete Cluster

```bash
kctl kubernetes delete lab-ha --yes
```

The cluster goes to phase `deleting` and each member is re-rendered without it: a node in no other cluster gets `enable = false`, which stops all Kubernetes services. The record is removed only after every member took the change. An unreachable member fails the delete; `--force` removes the record anyway and leaves that node to be cleaned up. etcd data the node no longer serves is moved aside to `member.retired-<time>`, and an etcd data directory created under a different CA is moved to `member.stale-<time>` before etcd starts, so a cluster recreated with the same name starts clean.

## Cluster services

Each control plane applies Cilium and CoreDNS. CoreDNS runs two replicas spread across hosts behind the `kube-dns` service on `clusterDns`, forwards other names to the node's resolvers, and its image is `kcore.kubernetes.coreDnsImage`. `crictl` is installed on every node and pointed at containerd.

## Troubleshooting

### Check Service Status

```bash
ssh node-105 'systemctl status kube-apiserver etcd kubelet'
ssh node-103 'systemctl status kubelet'
```

### Check Logs

```bash
# API server logs
ssh node-105 'journalctl -u kube-apiserver -f'

# etcd logs
ssh node-105 'journalctl -u etcd -f'

# kubelet logs
ssh node-103 'journalctl -u kubelet -f'

# Cilium
ssh node-105 'kubectl -n kube-system logs ds/cilium'
```

### Check etcd Health

```bash
ssh node-105
export ETCDCTL_API=3
etcdctl --endpoints=https://192.168.40.105:2379 \
  --cacert=/var/lib/kubernetes/ca.crt \
  --cert=/var/lib/kubernetes/etcd-client.crt \
  --key=/var/lib/kubernetes/etcd-client.key \
  member list

# Should show 3 members
```

### Check Cilium

```bash
ssh node-105
kubectl -n kube-system get ds/cilium
kubectl -n kube-system get pods -l k8s-app=cilium
```

### Port Not Free

**Error:** "Port 6443 already in use"

**Fix:** Something else is using the port. Check:
```bash
ssh node-105 'sudo ss -tulpn | grep 6443'
```

### CIDR Overlap

**Error:** "Pod CIDR overlaps with existing network"

**Fix:** Change `clusterCidr` in manifest to avoid 192.168.x.x ranges.

### Node Not Ready

**Error:** Node shows NotReady in `kubectl get nodes`

**Check:**
```bash
# Kubelet status
ssh <node> 'systemctl status kubelet'

# Cilium running on this node?
kubectl -n kube-system get pods -l k8s-app=cilium -o wide | grep <node>

# CNI config present?
ssh <node> 'ls -la /etc/cni/net.d/'
```

## Pre-Deployment Checklist

Before running `kctl kubernetes apply`:

- [ ] All 6 nodes are approved in `kctl get nodes`
- [ ] Static IP addresses confirmed on management network
- [ ] VIP address (192.168.40.200) is not in use
- [ ] All NICs have MTU ≥ 1500
- [ ] No existing Kubernetes running on these nodes
- [ ] All nodes have at least 4 CPU cores, 8 GB RAM
- [ ] OS disk has at least 50 GB free (for etcd + container images)
- [ ] Nodes can reach each other on management network
- [ ] Nodes can reach internet for image pulls (or configure registry mirror)
- [ ] VMs on these nodes have been drained (if needed)
- [ ] Operator has confirmed node assignments

## Performance Considerations

### Recommended Resources

**Control Plane Nodes:**
- CPU: 4+ cores
- RAM: 8+ GB
- Disk: 100+ GB (etcd data + container images)

**Worker Nodes:**
- CPU: 8+ cores
- RAM: 16+ GB
- Disk: 100+ GB (container images, ephemeral storage)

### Networking

- **Management NIC:** 1 Gbps minimum (API traffic)
- **MTU:** 1500 on physical NICs (VXLAN subtracts 50 bytes)
- **Latency:** <5ms between control plane nodes for etcd

### etcd Performance

- **Disk:** SSD strongly recommended (etcd is latency-sensitive)
- **IOPS:** 100+ sequential write IOPS
- **Latency:** <10ms fsync

## Security Notes

- **PKI:** NixOS easyCerts generates CA and certificates on bootstrap node
- **Service Accounts:** Kubernetes RBAC enabled by default
- **NetworkPolicy:** Cilium is the CNI that enforces policies
- **API Access:** Only accessible on management network (192.168.40.0/24)
- **Pod Security:** Consider Pod Security Standards (restricted/baseline/privileged)

## Integration with kcore

### Running VMs Alongside Kubernetes

- kcore VMs continue using `ch-vm` and cloud-hypervisor
- Kubernetes pods run in separate network namespace
- Both can coexist on the same node
- Resource limits should account for both (e.g., reserve 50% for VMs)

### When NOT to Run Kubernetes on a Node

- **kcore controller node (node-107):** Keep controller isolated unless explicitly needed
- **High-density VM hosts:** Kubernetes overhead reduces VM capacity
- **Ceph OSD-only nodes:** Leave dedicated to storage

### Scheduling Preference

Control-plane nodes are tainted `node-role.kubernetes.io/control-plane:NoSchedule`, so workloads land on workers. Set `scheduleOnControlPlane: true` in the cluster spec to remove the taint. A cluster with no workers never taints its control planes.

Tag worker nodes for specific workloads:
```bash
kubectl label nodes node-103 workload=compute-heavy
kubectl label nodes worker-2 workload=storage
```

Then use node selectors in pod specs:
```yaml
nodeSelector:
  workload: compute-heavy
```

## Next Steps After Deployment

1. **Install CSI driver** for persistent volumes
   - Ceph RBD (if SAN cluster exists)
   - Local hostPath provisioner

2. **Install Ingress controller**
   - nginx-ingress
   - traefik

3. **Setup monitoring**
   - Prometheus operator
   - Grafana
   - kube-state-metrics

4. **Setup logging**
   - Loki
   - Promtail

5. **Configure backups**
   - etcd snapshots (to kcore controller or S3)
   - Velero for application backups

---

**Need Help?**
- Full implementation: [kubernetes-ha-calico-implementation.md](./kubernetes-ha-calico-implementation.md)
- Security model: [security-k8s-vs-kcore.md](./security-k8s-vs-kcore.md)
- Bare-metal context: [bare-metal-kubernetes.md](./bare-metal-kubernetes.md)
