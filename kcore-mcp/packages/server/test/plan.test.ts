import assert from "node:assert/strict";
import test from "node:test";
import { findKind } from "../src/catalog.js";
import { InputError } from "../src/names.js";
import { buildApply, buildDelete, buildOperation, buildPlanCall, buildRead, soakSeconds } from "../src/requests.js";
import { diffSpec } from "../src/plan.js";

const sha = "ab".repeat(32);

test("a PostgreSQL apply is a CreatePostgresql RPC", () => {
  const kind = findKind("postgresql");
  assert.ok(kind);
  const [call] = buildApply(kind, { name: "app", package: "postgresql_16" });
  assert.equal(call.method, "createPostgresql");
  assert.equal(call.request.database, "app");
  assert.equal(call.request.package, "postgresql_16");
  assert.equal(call.request.port, 5432);
});

test("a VM apply is a CreateVm RPC", () => {
  const kind = findKind("vm");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "web-01",
    imageUrl: "https://example.com/debian.qcow2",
    imageSha256: sha,
    network: "default",
    storageBackend: "zfs",
    storageSizeBytes: "40G",
    cpu: "2",
    memoryBytes: "4G",
    sshKeys: ["deploy"],
  });
  assert.equal(call.method, "createVm");
  assert.equal(call.request.storageBackend, "STORAGE_BACKEND_TYPE_ZFS");
  assert.equal(call.request.imageUrl, "https://example.com/debian.qcow2");
  const vm = call.request.spec as { name: string; memoryBytes: string };
  assert.equal(vm.name, "web-01");
  assert.equal(vm.memoryBytes, String(4 * 1024 ** 3));
});

test("a URL image without https is refused", () => {
  const kind = findKind("vm");
  assert.ok(kind);
  assert.throws(
    () =>
      buildApply(kind, {
        name: "web-01",
        imageUrl: "http://example.com/debian.qcow2",
        imageSha256: sha,
        network: "default",
        storageBackend: "filesystem",
        storageSizeBytes: "40G",
        sshKeys: ["deploy"],
      }),
    InputError,
  );
});

test("unsafe resource names are refused", () => {
  const kind = findKind("network");
  assert.ok(kind);
  assert.throws(
    () =>
      buildApply(kind, {
        name: "bad name",
        type: "nat",
        externalIp: "203.0.113.10",
        gatewayIp: "10.0.0.1",
      }),
    InputError,
  );
});

test("volume create is a CreateVolume RPC", () => {
  const kind = findKind("volume");
  assert.ok(kind);
  const [call] = buildApply(kind, { name: "data", sizeBytes: "10737418240", encrypt: "yes" });
  assert.equal(call.method, "createVolume");
  assert.equal(call.request.encrypt, true);
  assert.equal(call.request.sizeBytes, "10737418240");
});

test("node install names the disk and asks the controller for a bootstrap certificate", () => {
  const call = buildOperation("install-node", {
    node: "10.0.0.21:9091",
    osDisk: "/dev/sda",
    joinController: "10.0.0.10:9090",
    dataDisk: "/dev/nvme0n1",
  });
  assert.equal(call.target, "node");
  assert.equal(call.method, "installToDisk");
  assert.equal(call.address, "10.0.0.21:9091");
  assert.equal(call.request.osDisk, "/dev/sda");
  assert.deepEqual(call.request.dataDisks, ["/dev/nvme0n1"]);
  assert.equal(call.request.controller, "10.0.0.10:9090");
});

test("mutable VM fields update and immutable fields replace", () => {
  const kind = findKind("vm");
  assert.ok(kind);
  const current = { cpu: 2, memoryBytes: "2G", network: "default", storageBackend: "filesystem" };
  const update = diffSpec(kind, { ...current, cpu: 4 }, current);
  assert.equal(update.action, "update");
  const replace = diffSpec(kind, { ...current, network: "other" }, current);
  assert.equal(replace.action, "replace");
});

test("a VM apply carries vGPU slices and PCI devices", () => {
  const kind = findKind("vm");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "vgpu-01",
    imageUrl: "https://example.com/ubuntu.img",
    imageSha256: sha,
    network: "default",
    storageBackend: "filesystem",
    storageSizeBytes: "40G",
    sshKeys: ["deploy"],
    vgpus: ["A2-4C"],
    pciDevices: ["0000:61:00.1"],
  });
  const vm = call.request.spec as { vgpus: string[]; pciDevices: string[] };
  assert.deepEqual(vm.vgpus, ["A2-4C"]);
  assert.deepEqual(vm.pciDevices, ["0000:61:00.1"]);
});

test("a vGPU host apply stages the manager", () => {
  const kind = findKind("node-vgpu");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    nodeId: "node-193",
    hostCards: ["0000:61:00.0"],
    managerUrl: "http://192.168.40.10:18083/virtual-gpu-manager-8_v8.2/NVIDIA-Linux-x86_64-595.91.04-vgpu-kvm-aie.run",
    managerSha256: sha,
    managerFile: "NVIDIA-Linux-x86_64-595.91.04-vgpu-kvm-aie.run",
  });
  assert.equal(call.method, "configureNodeVgpu");
  assert.equal(call.request.enabled, true);
  assert.equal(call.request.vendor, "nvidia");
  const [amd] = buildApply(kind, { nodeId: "node-7", vendor: "AMD", hostCards: ["0000:c3:00.0"], numVfs: 4 });
  assert.equal(amd.request.vendor, "amd");
  assert.equal(amd.request.manager, undefined);
  assert.throws(() => buildApply(kind, { nodeId: "node-7", vendor: "intel", hostCards: ["0000:03:00.0"] }), /numVfs/);
  const [mixed] = buildApply(kind, { nodeId: "node-7", vendor: "amd", hostCards: ["0000:c3:00.0=4", "0000:c4:00.0=6"] });
  assert.deepEqual(mixed.request.hostCards, ["0000:c3:00.0=4", "0000:c4:00.0=6"]);
  assert.throws(() => buildApply(kind, { nodeId: "node-7", vendor: "amd", hostCards: ["0000:c3:00.0=4", "0000:c4:00.0"] }), /numVfs/);
  const migrate = buildOperation("migrate-vm", { name: "vgpu-01", targetNode: "node-193", vgpus: ["A2-4C"] });
  assert.deepEqual(migrate.request.vgpus, ["A2-4C"]);
  const reboot = buildOperation("reboot-node", { nodeId: "node-193" });
  assert.equal(reboot.method, "rebootNode");
});

test("a cluster update is a CreateClusterUpdate RPC", () => {
  const kind = findKind("cluster-update");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "rel",
    version: "0.3.0",
    flakeRef: "github:kcorehypervisor/kcore/v0.3.0",
  });
  assert.equal(call.method, "createClusterUpdate");
});

test("a SlurmCluster apply is a CreateSlurmCluster RPC", () => {
  const kind = findKind("slurm-cluster");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "hpc-a",
    controller: { nodeId: "node-1", address: "10.0.0.1", iface: "enp6s0" },
    compute: [
      { nodeId: "node-2", address: "10.0.0.2", iface: "enp6s0", partitions: ["batch"], gres: "none" },
    ],
    partitions: [{ name: "batch", default: true }],
  });
  assert.equal(call.method, "createSlurmCluster");
  assert.equal((call.request as { name: string }).name, "hpc-a");
});

test("a SlurmCluster plan refuses missing answers", () => {
  const kind = findKind("slurm-cluster");
  assert.ok(kind);
  assert.throws(() => buildApply(kind, { name: "hpc-a" }), /controller is required/);
});

test("a complete SlurmCluster spec is accepted", () => {
  const kind = findKind("slurm-cluster");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "hpc-a",
    controller: { nodeId: "node-1", address: "10.0.0.1", iface: "enp6s0" },
    compute: [
      { nodeId: "node-2", address: "10.0.0.2", iface: "enp6s0", partitions: ["batch"], gres: "none" },
    ],
    partitions: [{ name: "batch", default: true }],
    users: [{ name: "alice", uid: 2001, sshKeys: ["ssh-ed25519 AAAA"] }],
    storage: { mode: "nfs", exports: ["/home", "/scratch"] },
  });
  const spec = (call.request as { spec: Record<string, unknown> }).spec;
  assert.equal(spec.clusterName, "hpc-a");
  assert.equal((spec.compute as unknown[]).length, 1);
});

test("Slurm day-2 operations map to their RPCs", () => {
  const drain = buildOperation("slurm-drain-node", { name: "hpc-a", nodeId: "node-108", reason: "maintenance" });
  assert.equal(drain.method, "drainSlurmNode");
  assert.deepEqual(drain.request, { name: "hpc-a", nodeId: "node-108", reason: "maintenance" });
  const resume = buildOperation("slurm-resume-node", { name: "hpc-a", nodeId: "node-108" });
  assert.equal(resume.method, "resumeSlurmNode");
  const rotate = buildOperation("slurm-rotate-munge-key", { name: "hpc-a" });
  assert.equal(rotate.method, "rotateSlurmMungeKey");
  assert.throws(() => buildOperation("slurm-drain-node", { name: "hpc-a" }), /node id is required/);
  const kind = findKind("slurm-cluster");
  assert.ok(kind);
  assert.equal(buildDelete(kind, "hpc-a").method, "deleteSlurmCluster");
});

import { serviceClient } from "../src/grpc.js";
import type { RpcCall } from "../src/requests.js";

type MethodDefinition = {
  requestSerialize: (value: unknown) => Buffer;
  requestDeserialize: (value: Buffer) => Record<string, unknown>;
};

function wire(call: RpcCall): Record<string, unknown> {
  const service = serviceClient("controller").service as unknown as Record<string, MethodDefinition>;
  const definition = service[call.method[0].toUpperCase() + call.method.slice(1)];
  assert.ok(definition, `controller has no ${call.method}`);
  return definition.requestDeserialize(definition.requestSerialize(call.request));
}

test("a Kubernetes cluster apply carries the spec the controller reads", () => {
  const kind = findKind("kubernetes-cluster");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "prod",
    clusterCidr: "10.244.0.0/16",
    serviceCidr: "10.96.0.0/12",
    apiServerEndpoint: "192.168.40.200:6443",
    controlPlaneNodes: [
      { nodeId: "node-105", advertiseAddress: "192.168.40.105", iface: "enp6s0", initialCluster: true },
      { nodeId: "node-107", advertiseAddress: "192.168.40.107" },
    ],
    cilium: { loadBalancerIpPools: ["192.168.40.220/29"] },
    highAvailability: { enabled: true, vipAddress: "192.168.40.200", vipInterface: "enp6s0" },
  });
  assert.equal(call.method, "createKubernetesCluster");
  const decoded = wire(call) as { name: string; confirm: boolean; spec: Record<string, any> };
  assert.equal(decoded.name, "prod");
  assert.equal(decoded.confirm, true);
  assert.equal(decoded.spec.clusterDns, "10.96.0.10");
  assert.equal(decoded.spec.cni, "cilium");
  assert.equal(decoded.spec.controlPlaneNodes.length, 2);
  assert.equal(decoded.spec.controlPlaneNodes[0].initialCluster, true);
  assert.equal(decoded.spec.controlPlaneNodes[1].joinExisting, true);
  assert.equal(decoded.spec.controlPlaneNodes[1].role, "control-plane");
  assert.deepEqual(decoded.spec.ciliumConfig.loadBalancerIpPools, ["192.168.40.220/29"]);
  assert.equal(decoded.spec.highAvailability.vipAddress, "192.168.40.200");
  assert.equal(decoded.spec.version, "");
  const plan = buildPlanCall(kind, {
    name: "prod",
    clusterCidr: "a",
    serviceCidr: "b",
    apiServerEndpoint: "c:1",
    controlPlaneNodes: [{ nodeId: "n", advertiseAddress: "1.2.3.4" }],
    version: "1.36.6",
    force: true,
  });
  assert.equal(plan.method, "planKubernetesCluster");
  const planned = wire(plan) as { force: boolean; spec: Record<string, any> };
  assert.equal(planned.spec.version, "1.36.6");
  assert.equal(planned.force, true);
  assert.throws(() => buildApply(kind, { name: "prod", clusterCidr: "a", serviceCidr: "b", apiServerEndpoint: "c:1" }), /controlPlaneNodes/);
  assert.deepEqual(buildDelete(kind, "prod").request, { name: "prod", confirm: true, force: false });
});

test("object users are created through kctl, and deleted here", () => {
  const kind = findKind("object-user");
  assert.ok(kind);
  assert.throws(() => buildApply(kind, { name: "app", store: "s3" }), /kctl create object-user/);
  const call = buildOperation("delete-object-user", { name: "app", store: "s3" });
  assert.equal(call.method, "deleteObjectUser");
  assert.deepEqual(wire(call), { name: "app", store: "s3" });
});

test("an operator apply creates it and grants each role", () => {
  const kind = findKind("operator");
  assert.ok(kind);
  const calls = buildApply(kind, { name: "alice", roles: ["vm-admin", "read-only"] });
  assert.deepEqual(calls.map((call) => call.method), ["createOperator", "grantOperatorRole", "grantOperatorRole"]);
  assert.equal(wire(calls[1]).role, "OPERATOR_ROLE_KIND_VM_ADMIN");
  assert.throws(() => buildApply(kind, { name: "alice", roles: ["root"] }), /role must be/);
  assert.equal(buildOperation("revoke-operator-role", { name: "alice", role: "vm-admin" }).method, "revokeOperatorRole");
});

test("nodes are readable, deletable, and appliable via ApplyNodeSpec", () => {
  const kind = findKind("node");
  assert.ok(kind);
  assert.equal(buildRead(kind).method, "listNodes");
  assert.deepEqual(buildRead(kind, "node-1").request, { nodeId: "node-1" });
  assert.equal(buildDelete(kind, "node-1").method, "deleteNode");
  assert.equal(buildApply(kind, { name: "node-1", dcId: "WAW1" })[0].method, "applyNodeSpec");
});

test("volume operations map to their RPCs and keep the destructive guards", () => {
  const resize = buildOperation("resize-volume", { name: "data", sizeBytes: "20G", growFilesystem: true });
  assert.equal(resize.method, "resizeVolume");
  const decoded = wire(resize);
  assert.equal(decoded.sizeBytes, String(20 * 1024 ** 3));
  assert.equal(decoded.growFilesystem, true);
  assert.equal(decoded.allowShrink, false);
  assert.deepEqual(wire(buildOperation("attach-volume", { name: "data", vm: "web" })), { name: "data", vm: "web" });
  assert.equal(buildOperation("detach-volume", { name: "data" }).method, "detachVolume");
  assert.deepEqual(wire(buildOperation("restore-volume", { volume: "data", snapshot: "nightly" })), { volume: "data", snapshot: "nightly" });
  assert.equal(buildOperation("flatten-volume", { name: "data" }).method, "flattenVolume");
  assert.equal(wire(buildOperation("format-volume", { name: "data" })).fsType, "ext4");
  assert.throws(() => buildOperation("format-volume", { name: "data", fsType: "ntfs" }), /ext4 or xfs/);
  assert.equal(wire(buildOperation("mount-volume", { name: "data", mountPoint: "/mnt/kcore/data", persistent: true })).persistent, true);
  assert.throws(() => buildOperation("mount-volume", { name: "data", mountPoint: "/etc" }), /mount point/);
  assert.throws(() => buildOperation("mount-volume", { name: "data", mountPoint: "/mnt/kcore/../../etc" }), /mount point/);
  assert.equal(buildOperation("unmount-volume", { name: "data" }).method, "unmountVolume");
  assert.throws(() => buildOperation("encrypt-volume", { name: "data" }), /destroyData/);
  assert.equal(wire(buildOperation("encrypt-volume", { name: "data", destroyData: true })).destroyData, true);
});

test("certificate rotation, update reboot, and route WAF mode are operations", () => {
  assert.deepEqual(wire(buildOperation("rotate-node-certs", { nodeId: "node-1" })), { nodeId: "node-1", allNodes: false });
  assert.deepEqual(wire(buildOperation("rotate-node-certs", { allNodes: true })), { nodeId: "", allNodes: true });
  assert.throws(() => buildOperation("rotate-node-certs", {}), /nodeId or allNodes/);
  assert.throws(() => buildOperation("rotate-node-certs", { nodeId: "node-1", allNodes: true }), /nodeId or allNodes/);
  assert.deepEqual(wire(buildOperation("reboot-update-node", { name: "rel", nodeId: "node-1" })), { name: "rel", nodeId: "node-1" });
  assert.deepEqual(wire(buildOperation("set-route-waf-mode", { name: "shop", mode: "block" })), { name: "shop", mode: "block" });
  assert.throws(() => buildOperation("set-route-waf-mode", { name: "shop", mode: "strict" }), /detect, block, or off/);
  assert.equal(buildOperation("cancel-vm-operation", { id: "op-1" }).method, "cancelVmOperation");
});

test("a cluster update takes the shape of the release YAML", () => {
  const kind = findKind("cluster-update");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "release-0-3-0",
    target: { version: "0.3.0", flakeRef: "github:kcorehypervisor/kcore", flakeRev: "a".repeat(40), nixpkgsRev: "b".repeat(40) },
    selector: { allNodes: true },
    strategy: { strategyType: "one-at-a-time", maxUnavailable: 1, batchSize: 1 },
    drainVms: false,
    activation: { mode: "auto" },
    approvalPolicy: "manual",
    updateKind: "kcore",
    schemaVersion: 3,
    testedOsPins: [{ nixpkgsRev: "b".repeat(40), cephRev: "c", cephSha256: "d", kubernetesVersion: "1.33" }],
  });
  const decoded = wire(call) as { spec: Record<string, any> };
  assert.equal(decoded.spec.selector.allNodes, true);
  assert.equal(decoded.spec.target.flakeRev, "a".repeat(40));
  assert.equal(decoded.spec.target.nixpkgsRev, "b".repeat(40));
  assert.equal(decoded.spec.strategy.type, "CLUSTER_UPDATE_STRATEGY_ONE_AT_A_TIME");
  assert.equal(decoded.spec.activationMode, "CLUSTER_UPDATE_ACTIVATION_AUTO");
  assert.equal(decoded.spec.approvalPolicy, "CLUSTER_UPDATE_APPROVAL_MANUAL");
  assert.equal(decoded.spec.drainVms, false);
  assert.equal(decoded.spec.updateKind, "kcore");
  assert.equal(decoded.spec.schemaVersion, 3);
  assert.equal(decoded.spec.testedOsPins[0].kubernetesVersion, "1.33");
  assert.throws(() => buildApply(kind, { name: "x", version: "1", flakeRef: "f", strategy: "batch" }), /one-at-a-time or canary/);
  assert.throws(
    () => buildApply(kind, { name: "x", version: "1", flakeRef: "f", strategy: { strategyType: "one-at-a-time", canaryNode: "n" } }),
    /need strategyType canary/,
  );
  assert.throws(() => buildApply(kind, { name: "x", version: "1", flakeRef: "f", approvalPolicy: "yolo" }), /approvalPolicy/);
});

test("a canary cluster update carries its soak and node", () => {
  const kind = findKind("cluster-update");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "release-0-7-0",
    target: { version: "0.7.0", flakeRef: "github:kcorehypervisor/kcore" },
    selector: { allNodes: true },
    strategy: { strategyType: "canary", maxUnavailable: 1, canarySoakSeconds: 1800, canaryNode: "node-b" },
  });
  const decoded = wire(call) as { spec: Record<string, any> };
  assert.equal(decoded.spec.strategy.type, "CLUSTER_UPDATE_STRATEGY_CANARY");
  assert.equal(decoded.spec.strategy.canarySoakSeconds, 1800);
  assert.equal(decoded.spec.strategy.canaryNodeId, "node-b");
});

test("set-version and promote-update reach the release RPCs", () => {
  const set = buildOperation("set-version", { version: "0.7.0", soak: "4h", canaryNode: "node-b", drainVms: true });
  assert.equal(set.method, "setClusterVersion");
  assert.deepEqual(wire(set), {
    version: "v0.7.0",
    flakeRef: "",
    drainVms: true,
    dryRun: false,
    canarySoakSeconds: 14400,
    noCanary: false,
    canaryNodeId: "node-b",
    channel: "",
    reboot: false,
  });
  assert.equal(wire(buildOperation("set-version", { version: "0.7.0", channel: "enterprise" })).channel, "enterprise");
  assert.throws(() => buildOperation("set-version", { version: "0.7.0", channel: "beta" }), /channel/);
  const plain = buildOperation("set-version", { version: "v0.7.0", noCanary: true, dryRun: true, reboot: true });
  const decoded = wire(plain);
  assert.equal(decoded.version, "v0.7.0");
  assert.equal(decoded.dryRun, true);
  assert.equal(decoded.noCanary, true);
  assert.equal(decoded.canarySoakSeconds, 0);
  assert.equal(decoded.reboot, true);
  assert.throws(() => buildOperation("set-version", { version: "0.7.0", noCanary: true, soak: 60 }), /noCanary/);
  assert.throws(() => buildOperation("set-version", { version: "0.7.0", soak: "8d" }), /between/);
  assert.throws(() => buildOperation("set-version", { version: "0.7.0", soak: "soon" }), /duration/);
  assert.equal(soakSeconds(90), 90);
  assert.equal(soakSeconds("45m"), 2700);
  assert.equal(soakSeconds("1d"), 86400);
  const promote = buildOperation("promote-update", { name: "version-v0-7-0" });
  assert.equal(promote.method, "promoteClusterUpdate");
  assert.equal(wire(promote).name, "version-v0-7-0");
});

test("an old CephCluster manifest builds the same request as before", () => {
  const kind = findKind("ceph-cluster");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "lab-san",
    publicNetwork: "10.10.0.0/24",
    clusterNetwork: "10.20.0.0/24",
    replication: { size: 3, minSize: 2 },
    nodes: [{ nodeId: "node-1", monAddr: "10.10.0.11:6789", clusterAddr: "10.20.0.11", publicIface: "eth1", clusterIface: "eth2", osdDevice: "/dev/sdb" }],
  });
  const decoded = wire(call) as { cephCluster: { spec: Record<string, any> } };
  const spec = decoded.cephCluster.spec;
  assert.equal(spec.size, 3);
  assert.equal(spec.minSize, 2);
  assert.equal(spec.encryptOsds, true);
  assert.equal(spec.nodes[0].osdDevice, "/dev/sdb");
  assert.equal(spec.recovery ?? null, null);
  assert.equal(spec.external ?? null, null);
  assert.deepEqual(spec.pools ?? [], []);
});

test("a CephCluster apply carries pools, recovery, roles, and lost members", () => {
  const kind = findKind("ceph-cluster");
  assert.ok(kind);
  const [call] = buildApply(kind, {
    name: "lab-san",
    publicNetwork: "10.10.0.0/24",
    clusterNetwork: "10.20.0.0/24",
    size: 3,
    minSize: 2,
    msMode: "secure",
    imageFeatures: ["layering", "exclusive-lock"],
    cachePolicy: "writethrough",
    lostMembers: ["node-4"],
    ecOptimizationsDefault: true,
    erasureProfiles: [{ name: "archive", plugin: "isa", k: 4, m: 2, stripeUnit: 16384, crushFailureDomain: "host" }],
    pools: [
      { name: "kcore-vms", application: "rbd", size: 3, minSize: 2, crushRule: "ssd", compressionMode: "passive", quotaBytes: "1T" },
      {
        name: "archive",
        poolType: "erasure",
        erasureProfile: "archive",
        allowEcOptimizations: true,
        allowEcOverwrites: false,
        bulk: true,
        pgAutoscaleMode: "on",
        compressionAlgorithm: "zstd",
        targetSizeRatioBp: 4000,
      },
    ],
    recovery: { maxBackfills: 1, recoveryMaxActive: 1, scrubBeginHour: 1, nearfullRatio: 0.85 },
    nodes: [
      { nodeId: "node-1", monAddr: "a", osdDevice: "/dev/sdb", role: "full", weight: 1.5, deviceClass: "ssd" },
      { nodeId: "node-2", monAddr: "b", role: "mon" },
    ],
  });
  const spec = (wire(call) as { cephCluster: { spec: Record<string, any> } }).cephCluster.spec;
  assert.equal(spec.msMode, "secure");
  assert.equal(spec.imageFeatures, "layering,exclusive-lock");
  assert.equal(spec.cachePolicy, "writethrough");
  assert.deepEqual(spec.lostMembers, ["node-4"]);
  assert.equal(spec.pools[0].crushRule, "ssd");
  assert.equal(spec.pools[0].quotaBytes, String(1024 ** 4));
  assert.equal(spec.ecOptimizationsDefault, true);
  assert.equal(spec.erasureProfiles[0].stripeUnit, 16384);
  assert.equal(spec.erasureProfiles[0].plugin, "isa");
  assert.equal(spec.pools[1].poolType, "erasure");
  assert.equal(spec.pools[1].allowEcOptimizations, true);
  assert.equal(spec.pools[1].allowEcOverwrites, false);
  assert.equal(spec.pools[1].bulk, true);
  assert.equal(spec.pools[1].targetSizeRatioBp, 4000);
  assert.equal(spec.recovery.maxBackfills, 1);
  assert.equal(spec.recovery.scrubBeginHour, 1);
  assert.equal(spec.recovery.scrubEndHour, -1);
  assert.equal(spec.recovery.nearfullRatioBp, 8500);
  assert.equal(spec.nodes[0].weight, 1.5);
  assert.equal(spec.nodes[0].deviceClass, "ssd");
  assert.equal(spec.nodes[1].role, "mon");
});

test("a CephCluster apply refuses bad lifecycle fields", () => {
  const kind = findKind("ceph-cluster");
  assert.ok(kind);
  const base = { name: "c", publicNetwork: "10.0.0.0/24", clusterNetwork: "10.0.0.0/24" };
  assert.throws(() => buildApply(kind, { ...base, msMode: "plain" }), /msMode/);
  assert.throws(() => buildApply(kind, { ...base, cachePolicy: "none" }), /cachePolicy/);
  assert.throws(() => buildApply(kind, { ...base, nodes: [{ nodeId: "n", role: "mgr" }] }), /node role/);
  assert.throws(() => buildApply(kind, { ...base, pools: [{ name: "p", poolType: "erasure" }] }), /erasureProfile/);
  assert.throws(
    () => buildApply(kind, { ...base, pools: [{ name: "p", allowEcOptimizations: true }] }),
    /erasure pool/,
  );
  assert.throws(
    () => buildApply(kind, { ...base, erasureProfiles: [{ name: "bad", k: 4, m: 2, stripeUnit: 1000 }] }),
    /stripeUnit/,
  );
  assert.throws(() => buildApply(kind, { ...base, recovery: { scrubEndHour: 24 } }), /scrubEndHour/);
  assert.throws(
    () => buildApply(kind, { ...base, external: { monHosts: "10.0.0.1", pool: "rbd" }, nodes: [{ nodeId: "n" }] }),
    /cannot also list nodes/,
  );
  const [call] = buildApply(kind, { ...base, external: { monHosts: ["10.0.0.1", "10.0.0.2"], pool: "rbd", clientName: "client.kcore" } });
  const spec = (wire(call) as { cephCluster: { spec: Record<string, any> } }).cephCluster.spec;
  assert.equal(spec.external.monHosts, "10.0.0.1,10.0.0.2");
  assert.equal(spec.external.clientName, "client.kcore");
});

test("install-node supports controller installs and NodeManagementConfig", () => {
  const call = buildOperation("install-node", {
    node: "203.0.113.10:9091",
    hostname: "kcorev1c7xs-waw1",
    dcId: "WAW1",
    runController: true,
    raidDisks: ["/dev/nvme0n1", "/dev/nvme1n1"],
    osPartitionSize: "100G",
    storageBackend: "zfs",
    management: { address: "203.0.113.10" },
    ssh: {
      listenAddresses: ["203.0.113.10", "198.51.100.2"],
      authorizedKeys: ["ssh-ed25519 AAAA admin@laptop"],
      passwordAuthentication: false,
    },
    network: {
      interfaces: [{ name: "enp2s0f1np1", addresses: ["198.51.100.2/24"] }],
    },
  });
  assert.equal(call.target, "node");
  assert.equal(call.method, "installToDisk");
  assert.equal(call.request.runController, true);
  assert.equal(call.request.controller, "");
  assert.deepEqual(call.request.raidDisks, ["/dev/nvme0n1", "/dev/nvme1n1"]);
  assert.equal(call.request.osPartitionSize, "100G");
  assert.deepEqual(call.request.management, {
    managementAddress: "203.0.113.10",
    sshListenAddresses: ["203.0.113.10", "198.51.100.2"],
    sshAuthorizedKeys: ["ssh-ed25519 AAAA admin@laptop"],
    sshPasswordAuthentication: false,
    interfaces: [{ name: "enp2s0f1np1", cidrs: ["198.51.100.2/24"] }],
  });

  assert.throws(
    () => buildOperation("install-node", { node: "10.0.0.21:9091", osDisk: "/dev/sda" }),
    InputError,
  );
});

test("kind: Node plan and apply call PlanNodeSpec and ApplyNodeSpec", () => {
  const kind = findKind("node");
  assert.ok(kind);
  const spec = {
    name: "kcorev1c7xs-waw1",
    installer: { address: "203.0.113.10:9091", insecure: true },
    dcId: "WAW1",
    management: { address: "203.0.113.10" },
    ssh: { listenAddresses: ["203.0.113.10"], passwordAuthentication: false },
  };
  const plan = buildPlanCall(kind, spec);
  assert.equal(plan.target, "controller");
  assert.equal(plan.method, "planNodeSpec");
  assert.equal(plan.request.nodeId, "kcorev1c7xs-waw1");
  const parsed = JSON.parse(plan.request.specJson as string) as Record<string, unknown>;
  assert.equal(parsed.installer, undefined);
  assert.equal(parsed.dcId, "WAW1");

  const [apply] = buildApply(kind, spec);
  assert.equal(apply.target, "controller");
  assert.equal(apply.method, "applyNodeSpec");
  assert.equal(apply.request.nodeId, "kcorev1c7xs-waw1");
  assert.equal(apply.request.specJson, plan.request.specJson);
});
