import { readFileSync } from "node:fs";
import type { ResourceKind } from "./catalog.js";
import {
  InputError,
  assertAddress,
  assertArg,
  assertDisk,
  assertHttpsUrl,
  assertName,
  assertSha256,
  assertSshPublicKey,
} from "./names.js";

export type RpcCall = {
  target: "controller" | "node";
  method: string;
  request: Record<string, unknown>;
  /** Set when target is the node-agent. */
  address?: string;
};

const BACKEND: Record<string, string> = {
  filesystem: "STORAGE_BACKEND_TYPE_FILESYSTEM",
  lvm: "STORAGE_BACKEND_TYPE_LVM",
  zfs: "STORAGE_BACKEND_TYPE_ZFS",
  ceph: "STORAGE_BACKEND_TYPE_CEPH",
};

export function buildApply(kind: ResourceKind, spec: Record<string, unknown>): RpcCall[] {
  switch (kind.id) {
    case "cluster":
      throw new InputError("cluster creation writes local certificates and is handled before any controller RPC");
    case "vm":
      return [{ target: "controller", method: "createVm", request: vmRequest(spec) }];
    case "network":
      return [{ target: "controller", method: "createNetwork", request: networkRequest(spec) }];
    case "ssh-key":
      return [{ target: "controller", method: "createSshKey", request: sshKeyRequest(spec) }];
    case "container":
      return [{ target: "controller", method: "createWorkload", request: containerRequest(spec) }];
    case "registry-credential":
      return [{ target: "controller", method: "createRegistryCredential", request: registryCredentialRequest(spec) }];
    case "postgresql":
      return [{ target: "controller", method: "createPostgresql", request: postgresqlRequest(spec) }];
    case "postgresql-cluster":
      return [
        {
          target: "controller",
          method: "createPostgresqlCluster",
          request: { ...postgresqlClusterPlan(spec), confirm: true },
        },
      ];
    case "slurm-cluster": {
      const request = slurmClusterRequest(spec);
      return [{ target: "controller", method: "createSlurmCluster", request }];
    }
    case "kubernetes-cluster": {
      const request = kubernetesRequest(spec);
      return [{ target: "controller", method: "createKubernetesCluster", request: { ...request, confirm: true } }];
    }
    case "object-user":
      throw new InputError(
        "An object user's secret is returned once and this server redacts secrets, so it would be lost. Run kctl create object-user NAME --store STORE instead.",
      );
    case "operator":
      return [
        {
          target: "controller",
          method: "createOperator",
          request: { name: assertName(required(spec, "name", "operator name"), "operator name") },
        },
        ...stringList(spec.roles).map((role) => ({
          target: "controller" as const,
          method: "grantOperatorRole",
          request: {
            operatorName: assertName(required(spec, "name", "operator name"), "operator name"),
            role: operatorRole(role),
          },
        })),
      ];
    case "node":
      return [{ target: "controller", method: "applyNodeSpec", request: nodeSpecRequest(spec) }];
    case "nix-config":
      return [{ target: "controller", method: "applyNixConfigSpec", request: { ...nixConfigRequest(spec), secrets: [] } }];
    case "volume":
      return [{ target: "controller", method: "createVolume", request: volumeRequest(spec) }];
    case "volume-snapshot":
      return [{ target: "controller", method: "createVolumeSnapshot", request: snapshotRequest(spec) }];
    case "snapshot-policy":
      return [{ target: "controller", method: "createSnapshotPolicy", request: { policy: policyMessage(spec) } }];
    case "security-group":
      return securityGroupCalls(spec);
    case "disk-layout":
      return [{ target: "controller", method: "createDiskLayout", request: { diskLayout: diskLayoutMessage(spec) } }];
    case "ceph-cluster":
      return [{ target: "controller", method: "createCephCluster", request: { cephCluster: cephMessage(spec) } }];
    case "shared-filesystem":
      return [{ target: "controller", method: "createSharedFilesystem", request: { sharedFilesystem: filesystemMessage(spec) } }];
    case "ingress-gateway":
      return [{ target: "controller", method: "createIngressGateway", request: ingressRequest(spec) }];
    case "ingress-route":
      return [{ target: "controller", method: "createIngressRoute", request: ingressRequest(spec) }];
    case "waf-policy":
      return [{ target: "controller", method: "createWafPolicy", request: ingressRequest(spec) }];
    case "mail-server":
      return [{ target: "controller", method: "createMailServer", request: mailServerRequest(spec) }];
    case "object-store":
      return [{ target: "controller", method: "createObjectStore", request: { objectStore: objectStoreMessage(spec) } }];
    case "cluster-update":
      return [{ target: "controller", method: "createClusterUpdate", request: { spec: clusterUpdateMessage(spec) } }];
    case "gpus":
      throw new InputError("gpus is read-only; use kcore_read");
    case "node-vgpu":
      return [{ target: "controller", method: "configureNodeVgpu", request: nodeVgpuRequest(spec, true) }];
    default:
      throw new InputError(`unsupported kind ${kind.id}`);
  }
}

export function buildRead(kind: ResourceKind, name?: string): RpcCall {
  const named = name?.trim() ? assertName(name, "name") : "";
  switch (kind.id) {
    case "cluster":
      return { target: "controller", method: "getClusterHealth", request: {} };
    case "vm":
      return named
        ? { target: "controller", method: "getVm", request: { vmId: named } }
        : { target: "controller", method: "listVms", request: {} };
    case "network":
      return { target: "controller", method: "listNetworks", request: {} };
    case "ssh-key":
      return named
        ? { target: "controller", method: "getSshKey", request: { name: named } }
        : { target: "controller", method: "listSshKeys", request: {} };
    case "container":
      return named
        ? { target: "controller", method: "getWorkload", request: { kind: "WORKLOAD_KIND_CONTAINER", workloadId: named } }
        : { target: "controller", method: "listWorkloads", request: { kind: "WORKLOAD_KIND_CONTAINER" } };
    case "registry-credential":
      return { target: "controller", method: "listRegistryCredentials", request: {} };
    case "postgresql":
      return named
        ? { target: "controller", method: "getPostgresql", request: { name: named } }
        : { target: "controller", method: "listPostgresqls", request: {} };
    case "postgresql-cluster":
      return named
        ? { target: "controller", method: "getPostgresqlCluster", request: { name: named } }
        : { target: "controller", method: "listPostgresqlClusters", request: {} };
    case "slurm-cluster":
      return named
        ? { target: "controller", method: "getSlurmCluster", request: { name: named } }
        : { target: "controller", method: "listSlurmClusters", request: {} };
    case "kubernetes-cluster":
      return named
        ? { target: "controller", method: "getKubernetesCluster", request: { name: named } }
        : { target: "controller", method: "listKubernetesClusters", request: {} };
    case "operator":
      return named
        ? { target: "controller", method: "getOperator", request: { name: named } }
        : { target: "controller", method: "listOperators", request: {} };
    case "node":
      return named
        ? { target: "controller", method: "getNode", request: { nodeId: named } }
        : { target: "controller", method: "listNodes", request: {} };
    case "nix-config":
      return named
        ? { target: "controller", method: "getNixConfigSpec", request: { name: named } }
        : { target: "controller", method: "listNixConfigSpecs", request: {} };
    case "object-user":
      throw new InputError("object users are not stored for readback; the secret is shown once at creation");
    case "volume":
      return named
        ? { target: "controller", method: "getVolume", request: { name: named } }
        : { target: "controller", method: "listVolumes", request: {} };
    case "volume-snapshot":
      return { target: "controller", method: "listVolumeSnapshots", request: named ? { volume: named } : {} };
    case "snapshot-policy":
      return named
        ? { target: "controller", method: "getSnapshotPolicy", request: { name: named } }
        : { target: "controller", method: "listSnapshotPolicies", request: {} };
    case "security-group":
      return named
        ? { target: "controller", method: "getSecurityGroup", request: { name: named } }
        : { target: "controller", method: "listSecurityGroups", request: {} };
    case "disk-layout":
      return named
        ? { target: "controller", method: "getDiskLayout", request: { name: named } }
        : { target: "controller", method: "listDiskLayouts", request: {} };
    case "ceph-cluster":
      return named
        ? { target: "controller", method: "getCephCluster", request: { name: named } }
        : { target: "controller", method: "listCephClusters", request: {} };
    case "shared-filesystem":
      return named
        ? { target: "controller", method: "getSharedFilesystem", request: { name: named } }
        : { target: "controller", method: "listSharedFilesystems", request: {} };
    case "ingress-gateway":
      return named
        ? { target: "controller", method: "getIngressGateway", request: { name: named } }
        : { target: "controller", method: "listIngressGateways", request: {} };
    case "ingress-route":
      return named
        ? { target: "controller", method: "getIngressRoute", request: { name: named } }
        : { target: "controller", method: "listIngressRoutes", request: { gateway: "" } };
    case "waf-policy":
      return named
        ? { target: "controller", method: "getWafPolicy", request: { name: named } }
        : { target: "controller", method: "listWafPolicies", request: {} };
    case "mail-server":
      return named
        ? { target: "controller", method: "getMailServer", request: { name: named } }
        : { target: "controller", method: "listMailServers", request: {} };
    case "object-store":
      return named
        ? { target: "controller", method: "getObjectStore", request: { name: named } }
        : { target: "controller", method: "listObjectStores", request: {} };
    case "cluster-update":
      return named
        ? { target: "controller", method: "getClusterUpdate", request: { name: named } }
        : { target: "controller", method: "listClusterUpdates", request: {} };
    case "image":
      throw new InputError("image reads are collected from each node");
    case "gpus":
      return { target: "controller", method: "listPciDevices", request: { nodeId: named } };
    case "node-vgpu":
      if (!named) throw new InputError("node id is required");
      return { target: "controller", method: "getNodeVgpu", request: { nodeId: named } };
    default:
      throw new InputError(`unsupported kind ${kind.id}`);
  }
}

export function buildDelete(kind: ResourceKind, name: string): RpcCall {
  const id = assertName(name, "name");
  switch (kind.id) {
    case "cluster":
      throw new InputError("This server does not delete local certificates. Remove the context from ~/.kcore/config by hand.");
    case "vm":
      return { target: "controller", method: "deleteVm", request: { vmId: id } };
    case "network":
      return { target: "controller", method: "deleteNetwork", request: { name: id } };
    case "ssh-key":
      return { target: "controller", method: "deleteSshKey", request: { name: id } };
    case "container":
      return { target: "controller", method: "deleteWorkload", request: { kind: "WORKLOAD_KIND_CONTAINER", workloadId: id } };
    case "registry-credential":
      return { target: "controller", method: "deleteRegistryCredential", request: { name: id } };
    case "postgresql":
      return { target: "controller", method: "deletePostgresql", request: { name: id } };
    case "postgresql-cluster":
      return {
        target: "controller",
        method: "deletePostgresqlCluster",
        request: { name: id, confirm: true, force: false },
      };
    case "kubernetes-cluster":
      return { target: "controller", method: "deleteKubernetesCluster", request: { name: id, confirm: true, force: false } };
    case "operator":
      return { target: "controller", method: "deleteOperator", request: { name: id } };
    case "node":
      return { target: "controller", method: "deleteNode", request: { nodeId: id } };
    case "nix-config":
      return { target: "controller", method: "deleteNixConfigSpec", request: { name: id } };
    case "object-user":
      throw new InputError("deleting an object user needs its store; use the delete-object-user operation");
    case "volume":
      return { target: "controller", method: "deleteVolume", request: { name: id } };
    case "volume-snapshot":
      return { target: "controller", method: "deleteVolumeSnapshot", request: { name: id } };
    case "snapshot-policy":
      return { target: "controller", method: "deleteSnapshotPolicy", request: { name: id } };
    case "security-group":
      return { target: "controller", method: "deleteSecurityGroup", request: { name: id } };
    case "disk-layout":
      return { target: "controller", method: "deleteDiskLayout", request: { name: id } };
    case "ceph-cluster":
      return { target: "controller", method: "deleteCephCluster", request: { name: id } };
    case "shared-filesystem":
      return { target: "controller", method: "deleteSharedFilesystem", request: { name: id } };
    case "ingress-gateway":
      return { target: "controller", method: "deleteIngressGateway", request: { name: id } };
    case "ingress-route":
      return { target: "controller", method: "deleteIngressRoute", request: { name: id } };
    case "waf-policy":
      return { target: "controller", method: "deleteWafPolicy", request: { name: id } };
    case "mail-server":
      return { target: "controller", method: "deleteMailServer", request: { name: id } };
    case "object-store":
      return { target: "controller", method: "deleteObjectStore", request: { name: id } };
    case "slurm-cluster":
      return { target: "controller", method: "deleteSlurmCluster", request: { name: id, force: false } };
    case "cluster-update":
      return { target: "controller", method: "cancelClusterUpdate", request: { name: id } };
    case "gpus":
      throw new InputError("gpus is read-only");
    case "node-vgpu":
      return { target: "controller", method: "configureNodeVgpu", request: nodeVgpuRequest({ nodeId: id, enabled: false }, false) };
    default:
      throw new InputError(`unsupported kind ${kind.id}`);
  }
}

export function buildPlanCall(kind: ResourceKind, spec: Record<string, unknown>, name?: string): RpcCall {
  if (kind.id === "ingress-gateway" || kind.id === "ingress-route" || kind.id === "waf-policy") {
    const request = ingressRequest(spec);
    const gateway = kind.id === "ingress-gateway" ? request.name : typeof spec.gateway === "string" ? spec.gateway : "";
    if (kind.id !== "waf-policy" && !gateway) throw new InputError("an ingress route needs a gateway to plan against");
    return {
      target: "controller",
      method: "planIngress",
      request: {
        gateway,
        documents: [{ kind: kind.yamlKind, name: request.name, specJson: request.specJson }],
      },
    };
  }
  if (kind.id === "mail-server") {
    const request = mailServerRequest(spec);
    return {
      target: "controller",
      method: "planMail",
      request: { name: request.name, specJson: request.specJson },
    };
  }
  if (kind.id === "disk-layout") {
    return { target: "controller", method: "classifyDiskLayout", request: { diskLayout: diskLayoutMessage(spec) } };
  }
  if (kind.id === "cluster-update") {
    return { target: "controller", method: "planClusterUpdate", request: { spec: clusterUpdateMessage(spec) } };
  }
  if (kind.id === "kubernetes-cluster") {
    const request = kubernetesRequest(spec);
    return { target: "controller", method: "planKubernetesCluster", request };
  }
  if (kind.id === "slurm-cluster") {
    const request = slurmClusterRequest(spec);
    return {
      target: "controller",
      method: "planSlurmCluster",
      request: { name: request.name, spec: request.spec },
    };
  }
  if (kind.id === "postgresql-cluster") {
    return { target: "controller", method: "planPostgresqlCluster", request: postgresqlClusterPlan(spec) };
  }
  if (kind.id === "node") {
    return { target: "controller", method: "planNodeSpec", request: nodeSpecRequest(spec, name) };
  }
  if (kind.id === "nix-config") {
    return { target: "controller", method: "planNixConfigSpec", request: nixConfigRequest(spec, name) };
  }
  return buildRead(kind, name ?? (typeof spec.name === "string" ? spec.name : undefined));
}

export const OPERATION_ACTIONS_HINT =
  "action must be set-vm-state, migrate-vm, cancel-vm-operation, drain-node, cordon-node, uncordon-node, approve-node, reject-node, reboot-node, rotate-node-certs, approve-update, promote-update, cancel-update, rollback-update, reboot-update-node, set-version, slurm-drain-node, slurm-resume-node, slurm-rotate-munge-key, attach-volume, detach-volume, resize-volume, restore-volume, flatten-volume, format-volume, mount-volume, unmount-volume, encrypt-volume, set-route-waf-mode, delete-object-user, grant-operator-role, revoke-operator-role, or install-node";

export function buildOperation(action: string, spec: Record<string, unknown>): RpcCall {
  switch (action) {
    case "set-vm-state": {
      const state = required(spec, "state", "state");
      if (state !== "running" && state !== "stopped") throw new InputError("state must be running or stopped");
      return {
        target: "controller",
        method: "setVmDesiredState",
        request: {
          vmId: assertName(required(spec, "name", "VM name"), "VM name"),
          desiredState: state === "running" ? "VM_DESIRED_STATE_RUNNING" : "VM_DESIRED_STATE_STOPPED",
          targetNode: opt(spec, "targetNode") ?? "",
        },
      };
    }
    case "migrate-vm":
      return {
        target: "controller",
        method: "migrateVm",
        request: {
          vmId: assertName(required(spec, "name", "VM name"), "VM name"),
          targetNode: assertArg(required(spec, "targetNode", "target node"), "target node"),
          allowColdFallback: boolish(spec.allowColdFallback),
          gpus: deviceList(spec.gpus),
          vgpus: deviceList(spec.vgpus),
        },
      };
    case "reboot-node":
      return {
        target: "controller",
        method: "rebootNode",
        request: {
          nodeId: assertName(required(spec, "nodeId", "node id"), "node id"),
          force: boolish(spec.force),
        },
      };
    case "drain-node":
      return {
        target: "controller",
        method: "drainNode",
        request: {
          nodeId: assertName(required(spec, "nodeId", "node id"), "node id"),
          targetNode: opt(spec, "targetNode") ?? "",
        },
      };
    case "cordon-node":
      return { target: "controller", method: "cordonNode", request: { nodeId: assertName(required(spec, "nodeId", "node id"), "node id") } };
    case "uncordon-node":
      return { target: "controller", method: "uncordonNode", request: { nodeId: assertName(required(spec, "nodeId", "node id"), "node id") } };
    case "approve-node":
      return { target: "controller", method: "approveNode", request: { nodeId: assertName(required(spec, "nodeId", "node id"), "node id") } };
    case "reject-node":
      return { target: "controller", method: "rejectNode", request: { nodeId: assertName(required(spec, "nodeId", "node id"), "node id") } };
    case "approve-update":
      return { target: "controller", method: "approveClusterUpdate", request: { name: assertName(required(spec, "name", "update name"), "update name") } };
    case "promote-update":
      return { target: "controller", method: "promoteClusterUpdate", request: { name: assertName(required(spec, "name", "update name"), "update name") } };
    case "cancel-update":
      return { target: "controller", method: "cancelClusterUpdate", request: { name: assertName(required(spec, "name", "update name"), "update name") } };
    case "set-version": {
      const noCanary = boolish(spec.noCanary);
      const canaryNode = opt(spec, "canaryNode") ?? opt(spec, "canaryNodeId");
      const soak = spec.soak ?? spec.canarySoakSeconds;
      if (noCanary && (canaryNode || soak !== undefined)) throw new InputError("noCanary cannot be combined with canaryNode or soak");
      const channel = opt(spec, "channel") ?? "";
      if (!["", "community", "enterprise"].includes(channel)) throw new InputError("channel must be community or enterprise");
      return {
        target: "controller",
        method: "setClusterVersion",
        request: {
          version: releaseTag(assertArg(required(spec, "version", "version"), "version")),
          flakeRef: opt(spec, "flakeRef") ?? "",
          drainVms: boolish(spec.drainVms),
          dryRun: boolish(spec.dryRun),
          canarySoakSeconds: soak === undefined ? 0 : soakSeconds(soak),
          noCanary,
          canaryNodeId: canaryNode ? assertName(canaryNode, "canary node") : "",
          channel,
          reboot: boolish(spec.reboot),
        },
      };
    }
    case "rollback-update":
      return { target: "controller", method: "rollbackClusterUpdate", request: { name: assertName(required(spec, "name", "update name"), "update name") } };
    case "slurm-drain-node":
      return {
        target: "controller",
        method: "drainSlurmNode",
        request: {
          name: assertName(required(spec, "name", "Slurm cluster name"), "Slurm cluster name"),
          nodeId: assertName(required(spec, "nodeId", "node id"), "node id"),
          reason: opt(spec, "reason") ?? "",
        },
      };
    case "slurm-resume-node":
      return {
        target: "controller",
        method: "resumeSlurmNode",
        request: {
          name: assertName(required(spec, "name", "Slurm cluster name"), "Slurm cluster name"),
          nodeId: assertName(required(spec, "nodeId", "node id"), "node id"),
        },
      };
    case "slurm-rotate-munge-key":
      return {
        target: "controller",
        method: "rotateSlurmMungeKey",
        request: { name: assertName(required(spec, "name", "Slurm cluster name"), "Slurm cluster name") },
      };
    case "cancel-vm-operation":
      return {
        target: "controller",
        method: "cancelVmOperation",
        request: { id: assertName(required(spec, "id", "operation id"), "operation id") },
      };
    case "rotate-node-certs": {
      const allNodes = boolish(spec.allNodes);
      const nodeId = opt(spec, "nodeId");
      if (allNodes === Boolean(nodeId)) throw new InputError("pass either nodeId or allNodes true");
      return {
        target: "controller",
        method: "rotateNodeCerts",
        request: { nodeId: nodeId ? assertName(nodeId, "node id") : "", allNodes },
      };
    }
    case "reboot-update-node":
      return {
        target: "controller",
        method: "rebootClusterUpdateNode",
        request: {
          name: assertName(required(spec, "name", "update name"), "update name"),
          nodeId: assertName(required(spec, "nodeId", "node id"), "node id"),
        },
      };
    case "attach-volume":
      return {
        target: "controller",
        method: "attachVolume",
        request: {
          name: assertName(required(spec, "name", "volume name"), "volume name"),
          vm: assertName(required(spec, "vm", "VM name"), "VM name"),
        },
      };
    case "detach-volume":
      return {
        target: "controller",
        method: "detachVolume",
        request: { name: assertName(required(spec, "name", "volume name"), "volume name") },
      };
    case "resize-volume":
      return {
        target: "controller",
        method: "resizeVolume",
        request: {
          name: assertName(required(spec, "name", "volume name"), "volume name"),
          sizeBytes: sizeBytes(required(spec, "sizeBytes", "size"), "size"),
          growFilesystem: boolish(spec.growFilesystem),
          allowShrink: boolish(spec.allowShrink),
        },
      };
    case "restore-volume":
      return {
        target: "controller",
        method: "restoreVolume",
        request: {
          volume: assertName(required(spec, "volume", "volume name"), "volume name"),
          snapshot: assertName(required(spec, "snapshot", "snapshot name"), "snapshot name"),
        },
      };
    case "flatten-volume":
      return {
        target: "controller",
        method: "flattenVolume",
        request: { name: assertName(required(spec, "name", "volume name"), "volume name") },
      };
    case "format-volume": {
      const fsType = opt(spec, "fsType") ?? "ext4";
      if (fsType !== "ext4" && fsType !== "xfs") throw new InputError("fsType must be ext4 or xfs");
      return {
        target: "controller",
        method: "formatVolume",
        request: {
          name: assertName(required(spec, "name", "volume name"), "volume name"),
          fsType,
          force: boolish(spec.force),
        },
      };
    }
    case "mount-volume": {
      const mountPoint = assertArg(required(spec, "mountPoint", "mount point"), "mount point");
      if (!/^\/(var\/lib|mnt)\/kcore(\/|$)/.test(mountPoint) || mountPoint.includes("..")) {
        throw new InputError("mount point must be under /var/lib/kcore or /mnt/kcore");
      }
      return {
        target: "controller",
        method: "mountVolume",
        request: {
          name: assertName(required(spec, "name", "volume name"), "volume name"),
          mountPoint,
          fsType: opt(spec, "fsType") ?? "",
          persistent: boolish(spec.persistent),
        },
      };
    }
    case "unmount-volume":
      return {
        target: "controller",
        method: "unmountVolume",
        request: {
          name: assertName(required(spec, "name", "volume name"), "volume name"),
          persistent: boolish(spec.persistent),
        },
      };
    case "encrypt-volume":
      if (!boolish(spec.destroyData)) {
        throw new InputError("encrypting formats LUKS2 on the device and destroys its data; set destroyData true to acknowledge");
      }
      return {
        target: "controller",
        method: "encryptVolume",
        request: {
          name: assertName(required(spec, "name", "volume name"), "volume name"),
          destroyData: true,
        },
      };
    case "set-route-waf-mode": {
      const mode = required(spec, "mode", "mode");
      if (!["detect", "block", "off"].includes(mode)) throw new InputError("mode must be detect, block, or off");
      return {
        target: "controller",
        method: "setIngressRouteWafMode",
        request: { name: assertName(required(spec, "name", "route name"), "route name"), mode },
      };
    }
    case "delete-object-user":
      return {
        target: "controller",
        method: "deleteObjectUser",
        request: {
          name: assertName(required(spec, "name", "user name"), "user name"),
          store: assertName(required(spec, "store", "object store"), "object store"),
        },
      };
    case "grant-operator-role":
    case "revoke-operator-role":
      return {
        target: "controller",
        method: action === "grant-operator-role" ? "grantOperatorRole" : "revokeOperatorRole",
        request: {
          operatorName: assertName(required(spec, "name", "operator name"), "operator name"),
          role: operatorRole(required(spec, "role", "role")),
        },
      };
    case "install-node":
      return installCall(spec);
    default:
      throw new InputError(OPERATION_ACTIONS_HINT);
  }
}

export function bootstrapCertRequest(spec: Record<string, unknown>): { nodeId: string; nodeHost: string; address: string } {
  const address = assertAddress(required(spec, "node", "node address"), "node address");
  const nodeHost = hostOf(address);
  const nodeId = opt(spec, "nodeId") ? assertName(opt(spec, "nodeId")!, "node id") : `kcore-node-${nodeHost.replaceAll(".", "-")}`;
  return { nodeId, nodeHost, address };
}

function installCall(spec: Record<string, unknown>): RpcCall {
  const boot = bootstrapCertRequest(spec);
  const backend = opt(spec, "storageBackend") ?? opt(asRecord(spec.storage) ?? {}, "backend");
  const ctrlObj = asRecord(spec.controller);
  const runController = boolish(spec.runController) || boolish(ctrlObj?.run);
  const joinController = opt(spec, "joinController");
  const rawControllers = stringArray(spec.controllers).length > 0
    ? stringArray(spec.controllers)
    : stringArray(ctrlObj?.join);
  const controllers = rawControllers.length > 0
    ? rawControllers.map((addr) => assertAddress(addr, "controller"))
    : joinController
      ? [assertAddress(joinController, "join controller")]
      : [];
  if (!runController && controllers.length === 0) {
    throw new InputError("joinController is required unless runController is true");
  }
  const raidObj = asRecord(asRecord(spec.disks)?.raid);
  const raidDisks = (stringArray(spec.raidDisks).length > 0 ? stringArray(spec.raidDisks) : stringArray(raidObj?.disks))
    .map((d) => assertDisk(d, "RAID disk"));
  const osPartitionSize = opt(spec, "osPartitionSize") ?? opt(raidObj ?? {}, "osSize") ?? "";
  const osDisk = raidDisks.length > 0
    ? (opt(spec, "osDisk") ? assertDisk(opt(spec, "osDisk")!, "OS disk") : "")
    : assertDisk(required(spec, "osDisk", "OS disk"), "OS disk");
  const management = nodeManagementConfig(spec);
  const request: Record<string, unknown> = {
    osDisk,
    dataDisks: disks(spec),
    controller: controllers[0] ?? "",
    controllers,
    runController,
    storageBackend: backend ? backendEnum(backend) : "STORAGE_BACKEND_TYPE_UNSPECIFIED",
    disableVxlan: boolish(spec.disableVxlan),
    dcId: opt(spec, "dcId") ? assertName(opt(spec, "dcId")!, "datacenter") : "",
    nodeId: boot.nodeId,
    hostname: opt(spec, "hostname") ?? "",
  };
  if (raidDisks.length > 0) {
    request.raidDisks = raidDisks;
    if (osPartitionSize) request.osPartitionSize = osPartitionSize;
  }
  if (management) {
    request.management = management;
  }
  return {
    target: "node",
    method: "installToDisk",
    address: boot.address,
    request,
  };
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : undefined;
}

function stringArray(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return value.filter((item): item is string => typeof item === "string" && item.trim() !== "").map((item) => item.trim());
}

function nodeManagementConfig(spec: Record<string, unknown>): Record<string, unknown> | undefined {
  const mgmt = asRecord(spec.management);
  const ssh = asRecord(spec.ssh);
  const net = asRecord(spec.network);
  const managementAddress = opt(mgmt ?? {}, "address") ?? opt(spec, "managementAddress") ?? "";
  const sshListenAddresses = stringArray(ssh?.listenAddresses).length > 0
    ? stringArray(ssh?.listenAddresses)
    : stringArray(spec.sshListenAddresses);
  const sshAuthorizedKeys = stringArray(ssh?.authorizedKeys).length > 0
    ? stringArray(ssh?.authorizedKeys)
    : stringArray(spec.sshAuthorizedKeys);
  const rawPassAuth = ssh?.passwordAuthentication !== undefined ? ssh.passwordAuthentication : spec.sshPasswordAuthentication;
  const rawIfaces = Array.isArray(net?.interfaces) ? net.interfaces : Array.isArray(spec.interfaces) ? spec.interfaces : [];
  const interfaces = rawIfaces
    .map((entry) => asRecord(entry))
    .filter((entry): entry is Record<string, unknown> => Boolean(entry && typeof entry.name === "string" && entry.name.trim() !== ""))
    .map((entry) => ({
      name: (entry.name as string).trim(),
      cidrs: stringArray(entry.addresses).length > 0 ? stringArray(entry.addresses) : stringArray(entry.cidrs),
    }));

  if (
    !managementAddress &&
    sshListenAddresses.length === 0 &&
    sshAuthorizedKeys.length === 0 &&
    rawPassAuth === undefined &&
    interfaces.length === 0
  ) {
    return undefined;
  }
  const out: Record<string, unknown> = {
    managementAddress,
    sshListenAddresses,
    sshAuthorizedKeys,
    interfaces,
  };
  if (rawPassAuth !== undefined) {
    out.sshPasswordAuthentication = boolish(rawPassAuth);
  }
  return out;
}

function sortKeysDeep(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sortKeysDeep);
  if (value && typeof value === "object") {
    const obj = value as Record<string, unknown>;
    const sorted: Record<string, unknown> = {};
    for (const key of Object.keys(obj).sort()) {
      if (obj[key] !== undefined) sorted[key] = sortKeysDeep(obj[key]);
    }
    return sorted;
  }
  return value;
}

function nodeSpecRequest(spec: Record<string, unknown>, name?: string): { nodeId: string; specJson: string } {
  const rawId = name ?? opt(spec, "nodeId") ?? opt(spec, "name");
  if (!rawId) throw new InputError("nodeId (or name) is required for kind: Node");
  const nodeId = assertName(rawId, "node id");
  const body: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(spec)) {
    if (k === "installer" || k === "nodeId" || k === "name") continue;
    body[k] = v;
  }
  return {
    nodeId,
    specJson: JSON.stringify(sortKeysDeep(body)),
  };
}

function nixConfigRequest(spec: Record<string, unknown>, name?: string): { name: string; specJson: string } {
  const rawName = name ?? opt(spec, "name");
  if (!rawName) throw new InputError("name is required for kind: NixConfig");
  if (spec.secrets !== undefined) refuseNixConfigSecretContent();
  if (spec.secretFiles !== undefined) {
    if (!Array.isArray(spec.secretFiles) || spec.secretFiles.some((file) => typeof file !== "string")) {
      refuseNixConfigSecretContent();
    }
  }
  const { name: _name, kind: _kind, secrets: _secrets, ...body } = spec;
  void _name;
  void _kind;
  void _secrets;
  return {
    name: assertName(rawName, "name"),
    specJson: JSON.stringify(sortKeysDeep(body)),
  };
}

function refuseNixConfigSecretContent(): never {
  throw new InputError(
    "NixConfig secret file content cannot pass through MCP. Use kctl to apply NixConfig secret files.",
  );
}

function vmRequest(spec: Record<string, unknown>): Record<string, unknown> {
  const name = assertName(required(spec, "name", "VM name"), "VM name");
  const network = assertName(required(spec, "network", "network"), "network");
  const backend = backendEnum(required(spec, "storageBackend", "storage backend"));
  const nics = [{ network, model: "virtio", macAddress: "" }];
  if (Array.isArray(spec.extraNetworks)) {
    for (const item of spec.extraNetworks) {
      if (typeof item === "string" && item.trim()) nics.push({ network: assertName(item, "extra network"), model: "virtio", macAddress: "" });
    }
  }
  const image = imageFields(spec);
  const memory = opt(spec, "memoryBytes") ?? opt(spec, "memory");
  return {
    targetNode: opt(spec, "targetNode") ?? "",
    targetDc: opt(spec, "dc") ?? "",
    storageBackend: backend,
    storageSizeBytes: sizeBytes(required(spec, "storageSizeBytes", "storage size"), "storage size"),
    imageUrl: image.imageUrl,
    imageSha256: image.imageSha256,
    imagePath: image.imagePath,
    imageFormat: image.imageFormat,
    cloudInitUserData: cloudInit(name, spec),
    sshKeyNames: stringList(spec.sshKeys).map((item) => assertName(item, "ssh key name")),
    nodeLabels: stringList(spec.nodeLabels),
    antiAffinity: opt(spec, "antiAffinity") ? assertName(opt(spec, "antiAffinity")!, "anti-affinity") : "",
    spec: {
      name,
      cpu: opt(spec, "cpu") ? Number(assertArg(opt(spec, "cpu")!, "cpu")) : 2,
      memoryBytes: memory ? sizeBytes(memory, "memory") : sizeBytes("2G", "memory"),
      nics,
      disks: [],
      desiredState: desired(spec.desiredState),
      gpus: deviceList(spec.gpus),
      vgpus: deviceList(spec.vgpus),
      pciDevices: deviceList(spec.pciDevices),
    },
  };
}

function nodeVgpuRequest(spec: Record<string, unknown>, enabling: boolean): Record<string, unknown> {
  const rawNode = opt(spec, "nodeId") ?? opt(spec, "name");
  if (!rawNode) throw new InputError("node id is required");
  const nodeId = assertName(rawNode, "node id");
  const enabled = enabling && spec.enabled !== false && spec.enabled !== "false";
  if (!enabled) {
    return { nodeId, enabled: false, hostCards: [], numVfs: 0, manager: { url: "", sha256: "", file: "", version: "" }, vendor: "" };
  }
  const vendor = (opt(spec, "vendor") ?? "nvidia").toLowerCase();
  if (!["nvidia", "intel", "amd"].includes(vendor)) throw new InputError("vendor must be nvidia, intel, or amd");
  const hostCards = deviceList(spec.hostCards);
  if (hostCards.length === 0) throw new InputError("hostCards must name at least one PCI address");
  const numVfs = spec.numVfs == null || spec.numVfs === "" ? 0 : Number(spec.numVfs);
  if (!Number.isInteger(numVfs) || numVfs < 0) throw new InputError("numVfs must be an integer >= 0");
  if (vendor !== "nvidia") {
    const uncounted = hostCards.filter((card) => !/=\s*[1-9]\d*\s*$/.test(card));
    if (uncounted.length > 0 && numVfs < 1) {
      throw new InputError(`numVfs, or ADDRESS=N on every host card, is required for ${vendor} cards`);
    }
    return { nodeId, enabled: true, hostCards: hostCards.map((card) => assertArg(card, "host card")), numVfs, vendor };
  }
  const url = required(spec, "managerUrl", "manager URL");
  if (!(url.startsWith("http://") || url.startsWith("https://")) || url.includes(" ")) {
    throw new InputError("manager URL must be an http or https URL");
  }
  const file = required(spec, "managerFile", "manager file");
  if (file.includes("/") || !file.endsWith(".run")) {
    throw new InputError("manager file must be the NVIDIA .run installer name");
  }
  return {
    nodeId,
    enabled: true,
    hostCards: hostCards.map((card) => assertArg(card, "host card")),
    numVfs,
    manager: {
      url,
      sha256: assertSha256(required(spec, "managerSha256", "manager SHA256")),
      file,
      version: opt(spec, "managerVersion") ?? "595.91.04",
    },
    vendor,
  };
}

function deviceList(value: unknown): string[] {
  if (typeof value === "string" && value.trim()) return [value.trim()];
  return stringList(value);
}

function imageFields(spec: Record<string, unknown>): { imageUrl: string; imageSha256: string; imagePath: string; imageFormat: string } {
  if (opt(spec, "imageUrl")) {
    return {
      imageUrl: assertHttpsUrl(opt(spec, "imageUrl")!),
      imageSha256: assertSha256(required(spec, "imageSha256", "image SHA256")),
      imagePath: "",
      imageFormat: opt(spec, "imageFormat") ?? "",
    };
  }
  if (opt(spec, "imagePath")) {
    const format = required(spec, "imageFormat", "image format");
    if (format !== "qcow2" && format !== "raw") throw new InputError("image format must be qcow2 or raw");
    return { imageUrl: "", imageSha256: "", imagePath: assertArg(opt(spec, "imagePath")!, "image path"), imageFormat: format };
  }
  throw new InputError("an https image URL or a node-local image path is required");
}

function cloudInit(hostname: string, spec: Record<string, unknown>): string {
  if (opt(spec, "password")) {
    throw new InputError("Use an SSH public key. Password login stays off unless cloudInitUserData is set and compliant is false.");
  }
  if (opt(spec, "cloudInitUserData")) return opt(spec, "cloudInitUserData")!;
  const keys = stringList(spec.sshPublicKeys).map((item) => assertSshPublicKey(item));
  if (keys.length === 0) return "";
  const username = assertName(opt(spec, "username") ?? "kcore", "username");
  const lines = [
    "#cloud-config",
    `hostname: ${hostname}`,
    "users:",
    "  - default",
    `  - name: ${username}`,
    "    gecos: kcore VM user",
    "    groups: [sudo]",
    "    shell: /bin/bash",
    "    lock_passwd: true",
    "    ssh_authorized_keys:",
    ...keys.map((key) => `      - "${key.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`),
    "ssh_pwauth: false",
  ];
  return lines.join("\n") + "\n";
}

function networkRequest(spec: Record<string, unknown>): Record<string, unknown> {
  const type = required(spec, "type", "network type");
  if (!["nat", "bridge", "vxlan"].includes(type)) throw new InputError("network type must be nat, bridge, or vxlan");
  return {
    name: assertName(required(spec, "name", "network name"), "network name"),
    externalIp: assertArg(required(spec, "externalIp", "external IP"), "external IP"),
    gatewayIp: assertArg(required(spec, "gatewayIp", "gateway IP"), "gateway IP"),
    internalNetmask: opt(spec, "internalNetmask") ?? "255.255.255.0",
    targetNode: opt(spec, "targetNode") ?? "",
    networkType: type,
    vlanId: opt(spec, "vlanId") ? Number(opt(spec, "vlanId")) : 0,
    enableOutboundNat: boolish(spec.noOutboundNat) ? false : type !== "bridge",
    ipv6Prefix: opt(spec, "ipv6Prefix") ?? "",
    ipv6Gateway: opt(spec, "ipv6Gateway") ?? "",
    eastWestFirewall: boolish(spec.eastWestFirewall),
  };
}

function sshKeyRequest(spec: Record<string, unknown>): Record<string, unknown> {
  return {
    name: assertName(required(spec, "name", "name"), "name"),
    publicKey: assertSshPublicKey(required(spec, "publicKey", "public key")),
  };
}

export function containerRequest(spec: Record<string, unknown>): Record<string, unknown> {
  const env: Record<string, string> = {};
  if (spec.env && typeof spec.env === "object" && !Array.isArray(spec.env)) {
    for (const [key, value] of Object.entries(spec.env as Record<string, unknown>)) env[key] = String(value);
  }
  const labels: Record<string, string> = {};
  if (spec.labels && typeof spec.labels === "object" && !Array.isArray(spec.labels)) {
    for (const [key, value] of Object.entries(spec.labels as Record<string, unknown>)) labels[key] = String(value);
  }
  const nodeLabels: Record<string, string> = {};
  if (spec.nodeLabels && typeof spec.nodeLabels === "object" && !Array.isArray(spec.nodeLabels)) {
    for (const [key, value] of Object.entries(spec.nodeLabels as Record<string, unknown>)) nodeLabels[key] = String(value);
  }
  const volumes = Array.isArray(spec.volumes)
    ? (spec.volumes as Record<string, unknown>[]).map((v) => ({
        name: assertName(required(v, "name", "volume name"), "volume name"),
        mountPath: assertArg(required(v, "mountPath", "volume mountPath"), "volume mountPath"),
        sizeBytes: optionalSizeBytes(v.sizeBytes, "volume sizeBytes"),
        backend: opt(v, "backend") ?? "",
      }))
    : [];
  return {
    kind: "WORKLOAD_KIND_CONTAINER",
    targetNode: opt(spec, "targetNode") ?? "",
    targetDc: opt(spec, "targetDc") ?? "",
    nodeLabels,
    antiAffinity: opt(spec, "antiAffinity") ?? "",
    containerSpec: {
      name: assertName(required(spec, "name", "container name"), "container name"),
      image: assertArg(required(spec, "image", "image"), "image"),
      network: opt(spec, "network") ? assertName(opt(spec, "network")!, "network") : "",
      command: stringList(spec.command),
      env,
      ports: stringList(spec.ports),
      desiredState: desired(spec.desiredState),
      restartPolicy: opt(spec, "restartPolicy") ?? "always",
      maxRetries: typeof spec.maxRetries === "number" ? spec.maxRetries : 0,
      volumes,
      cpus: typeof spec.cpus === "number" ? spec.cpus : 0,
      memoryBytes: optionalSizeBytes(spec.memoryBytes, "memoryBytes"),
      labels,
      registryCredential: opt(spec, "registryCredential") ?? "",
    },
  };
}

export function registryCredentialRequest(spec: Record<string, unknown>): Record<string, unknown> {
  return {
    name: assertName(required(spec, "name", "credential name"), "credential name"),
    server: assertArg(required(spec, "server", "registry server"), "registry server"),
    username: assertArg(required(spec, "username", "registry username"), "registry username"),
    password: String(required(spec, "password", "registry password")),
  };
}

function volumeRequest(spec: Record<string, unknown>): Record<string, unknown> {
  return {
    name: assertName(required(spec, "name", "volume name"), "volume name"),
    sizeBytes: sizeBytes(required(spec, "sizeBytes", "size"), "size"),
    storageClass: "ceph",
    vm: opt(spec, "vm") ? assertName(opt(spec, "vm")!, "vm") : "",
    fromSnapshot: opt(spec, "fromSnapshot") ? assertName(opt(spec, "fromSnapshot")!, "snapshot") : "",
    encrypt: boolish(spec.encrypt),
  };
}

function snapshotRequest(spec: Record<string, unknown>): Record<string, unknown> {
  return {
    volume: assertName(required(spec, "volume", "volume"), "volume"),
    name: assertName(required(spec, "name", "snapshot name"), "snapshot name"),
    consistency: "crash",
  };
}

function policyMessage(spec: Record<string, unknown>): Record<string, unknown> {
  if (!opt(spec, "vm") && !opt(spec, "volume")) throw new InputError("a snapshot policy needs a vm or a volume");
  return {
    name: assertName(required(spec, "name", "policy name"), "policy name"),
    selectorVm: opt(spec, "vm") ? assertName(opt(spec, "vm")!, "vm") : "",
    selectorVolume: opt(spec, "volume") ? assertName(opt(spec, "volume")!, "volume") : "",
    schedule: assertArg(opt(spec, "schedule") ?? "@daily", "schedule"),
    keep: Number(opt(spec, "keep") ?? "7"),
    enabled: !boolish(spec.disabled),
  };
}

function securityGroupCalls(spec: Record<string, unknown>): RpcCall[] {
  const name = assertName(required(spec, "name", "name"), "name");
  const calls: RpcCall[] = [
    {
      target: "controller",
      method: "createSecurityGroup",
      request: {
        securityGroup: {
          name,
          description: opt(spec, "description") ?? "",
          rules: rules(spec.rules),
          chains: chains(spec.chains),
        },
      },
    },
  ];
  if (Array.isArray(spec.attachments)) {
    for (const attachment of spec.attachments) {
      if (!attachment || typeof attachment !== "object") continue;
      const row = attachment as Record<string, unknown>;
      const kind = String(row.kind ?? row.targetKind ?? "").toLowerCase();
      const targetKind =
        kind === "network"
          ? "SECURITY_GROUP_TARGET_KIND_NETWORK"
          : kind === "node"
            ? "SECURITY_GROUP_TARGET_KIND_NODE"
            : "SECURITY_GROUP_TARGET_KIND_VM";
      calls.push({
        target: "controller",
        method: "attachSecurityGroup",
        request: {
          securityGroup: name,
          targetKind,
          targetId: assertArg(String(row.target ?? row.targetId ?? ""), "attachment target"),
          targetNode: typeof row.node === "string" ? row.node : "",
          interface: typeof row.interface === "string" ? row.interface : "",
          allowLockout: boolish(row.allowLockout),
        },
      });
    }
  }
  return calls;
}

function chains(value: unknown): Record<string, unknown>[] {
  if (!Array.isArray(value)) return [];
  return value.map((item) => {
    if (!item || typeof item !== "object") throw new InputError("a security group chain must be an object");
    const row = item as Record<string, unknown>;
    return {
      name: String(row.name ?? ""),
      hook: String(row.hook ?? ""),
      policy: String(row.policy ?? ""),
      priority: Number(row.priority ?? 0),
    };
  });
}

function rules(value: unknown): Record<string, unknown>[] {
  const items = Array.isArray(value) ? value : typeof value === "string" ? [value] : [];
  if (items.length === 0) throw new InputError("a security group needs at least one rule");
  return items.map((item) => {
    if (typeof item === "string") {
      const match = /^(tcp|udp)\/(\d+)(?:\s+from\s+(\S+))?/i.exec(item.trim());
      if (!match) throw new InputError(`rule must look like tcp/443 from 10.0.0.0/8, got ${item}`);
      return { protocol: match[1].toLowerCase(), hostPort: Number(match[2]), sourceCidr: match[3] ?? "" };
    }
    if (!item || typeof item !== "object") throw new InputError("a security group rule must be an object or tcp/port text");
    const row = item as Record<string, unknown>;
    return {
      protocol: String(row.protocol ?? ""),
      hostPort: Number(row.hostPort ?? 0),
      targetPort: Number(row.targetPort ?? 0),
      sourceCidr: String(row.sourceCidr ?? ""),
      targetVm: String(row.targetVm ?? ""),
      enableDnat: boolish(row.enableDnat),
      chain: String(row.chain ?? ""),
      action: String(row.action ?? ""),
      jump: String(row.jump ?? ""),
      iif: String(row.iif ?? ""),
      hostPortEnd: Number(row.hostPortEnd ?? 0),
    };
  });
}

function diskLayoutMessage(spec: Record<string, unknown>): Record<string, unknown> {
  const layout = opt(spec, "layoutNix") || readLayoutFile(opt(spec, "layoutNixFile"));
  if (!layout && !spec.diskLayout) throw new InputError("a disk layout needs layoutNix, layoutNixFile, or diskLayout");
  return {
    name: assertName(required(spec, "name", "name"), "name"),
    nodeId: assertName(required(spec, "nodeId", "node id"), "node id"),
    layoutNix: layout || "",
  };
}

function readLayoutFile(path: string | undefined): string {
  if (!path) return "";
  return readFileSync(assertArg(path, "layout file"), "utf8");
}

/**
 * Accepts the CephCluster YAML spec (camelCase, optional `replication` nest)
 * and the flat keys older callers send. Every field added after the first
 * release is optional, so an old manifest builds the same request as before.
 */
function cephMessage(spec: Record<string, unknown>): Record<string, unknown> {
  const replication = section(spec, "replication");
  const size = opt(spec, "size") ?? opt(replication, "size");
  const minSize = opt(spec, "minSize") ?? opt(replication, "minSize");
  const external = cephExternal(section(spec, "external"));
  const nodes = Array.isArray(spec.nodes) ? spec.nodes.map(cephNode) : [];
  if (external && nodes.length > 0) throw new InputError("an external Ceph cluster cannot also list nodes");
  return {
    name: assertName(required(spec, "name", "name"), "name"),
    spec: {
      fsid: opt(spec, "fsid") ?? "",
      publicNetwork: assertArg(required(spec, "publicNetwork", "public network"), "public network"),
      clusterNetwork: assertArg(required(spec, "clusterNetwork", "cluster network"), "cluster network"),
      size: size ? Number(size) : 0,
      minSize: minSize ? Number(minSize) : 0,
      forceWipe: boolish(spec.forceWipe),
      encryptOsds: spec.encryptOsds === undefined ? true : boolish(spec.encryptOsds),
      nodes,
      pools: Array.isArray(spec.pools) ? spec.pools.map(cephPool) : [],
      erasureProfiles: Array.isArray(spec.erasureProfiles) ? spec.erasureProfiles.map(cephErasureProfile) : [],
      ...(spec.ecOptimizationsDefault === undefined
        ? {}
        : { ecOptimizationsDefault: boolish(spec.ecOptimizationsDefault) }),
      ...(spec.recovery === undefined ? {} : { recovery: cephRecovery(section(spec, "recovery")) }),
      msMode: choice(opt(spec, "msMode"), ["secure", "prefer-crc"], "msMode"),
      imageFeatures: commaList(spec.imageFeatures),
      cachePolicy: choice(opt(spec, "cachePolicy"), ["writeback", "writethrough"], "cachePolicy"),
      lostMembers: stringList(spec.lostMembers).map((item) => assertName(item, "lost member")),
      ...(external ? { external } : {}),
    },
  };
}

function cephNode(value: unknown): Record<string, unknown> {
  const row = (value && typeof value === "object" ? value : {}) as Record<string, unknown>;
  const weight = opt(row, "weight");
  if (weight !== undefined && !(Number(weight) >= 0)) throw new InputError("node weight must be a non-negative number");
  return {
    nodeId: assertName(required(row, "nodeId", "node id"), "node id"),
    monAddr: opt(row, "monAddr") ?? "",
    clusterAddr: opt(row, "clusterAddr") ?? "",
    publicIface: opt(row, "publicIface") ?? "",
    clusterIface: opt(row, "clusterIface") ?? "",
    osdDevice: opt(row, "osdDevice") ?? "",
    osdDevices: stringList(row.osdDevices),
    role: choice(opt(row, "role"), ["full", "mon", "osd"], "node role"),
    weight: weight === undefined ? 0 : Number(weight),
    deviceClass: choice(opt(row, "deviceClass"), ["ssd", "hdd", "nvme"], "device class"),
  };
}

function cephPool(value: unknown): Record<string, unknown> {
  const row = (value && typeof value === "object" ? value : {}) as Record<string, unknown>;
  const poolType = choice(opt(row, "poolType") ?? opt(row, "type"), ["replicated", "erasure"], "pool type");
  const erasureProfile = opt(row, "erasureProfile") ?? "";
  if (poolType === "erasure" && !erasureProfile) throw new InputError("an erasure pool needs erasureProfile");
  const pool: Record<string, unknown> = {
    name: assertName(required(row, "name", "pool name"), "pool name"),
    application: choice(opt(row, "application"), ["rbd", "cephfs", "rgw"], "pool application"),
    size: Number(opt(row, "size") ?? 0),
    minSize: Number(opt(row, "minSize") ?? 0),
    pgNum: Number(opt(row, "pgNum") ?? 0),
    crushRule: opt(row, "crushRule") ?? "",
    compressionMode: choice(opt(row, "compressionMode") ?? opt(row, "compression"), ["none", "passive", "aggressive", "force"], "compression mode"),
    quotaBytes: sizeBytes(opt(row, "quotaBytes") ?? "0", "pool quota"),
    poolType,
    erasureProfile,
    pgAutoscaleMode: choice(opt(row, "pgAutoscaleMode"), ["on", "warn", "off"], "pgAutoscaleMode"),
    compressionAlgorithm: choice(opt(row, "compressionAlgorithm"), ["snappy", "zlib", "zstd", "lz4"], "compressionAlgorithm"),
    targetSizeBytes: sizeBytes(opt(row, "targetSizeBytes") ?? "0", "targetSizeBytes"),
    targetSizeRatioBp: Number(opt(row, "targetSizeRatioBp") ?? 0),
  };
  const ratio = pool.targetSizeRatioBp;
  if (typeof ratio !== "number" || !Number.isInteger(ratio) || ratio < 0 || ratio > 10000) {
    throw new InputError("targetSizeRatioBp must be an integer from 0 to 10000");
  }
  if (poolType !== "erasure" && (row.allowEcOptimizations !== undefined || row.allowEcOverwrites !== undefined)) {
    throw new InputError("allowEcOptimizations and allowEcOverwrites are only valid on an erasure pool");
  }
  assignBool(pool, row, "allowEcOptimizations");
  assignBool(pool, row, "allowEcOverwrites");
  assignBool(pool, row, "bulk");
  return pool;
}

function cephErasureProfile(value: unknown): Record<string, unknown> {
  const row = (value && typeof value === "object" ? value : {}) as Record<string, unknown>;
  const name = assertName(required(row, "name", "erasure profile name"), "erasure profile name");
  const plugin = choice(opt(row, "plugin"), ["jerasure", "isa", "clay"], "erasure plugin");
  const k = Number(opt(row, "k") ?? 0);
  const m = Number(opt(row, "m") ?? 0);
  const stripeUnit = Number(opt(row, "stripeUnit") ?? 0);
  if (!Number.isInteger(k) || k < 2 || !Number.isInteger(m) || m < 1) {
    throw new InputError(`erasure profile ${name} needs k >= 2 and m >= 1`);
  }
  if (stripeUnit !== 0 && (!Number.isInteger(stripeUnit) || stripeUnit < 4096 || stripeUnit % 4096 !== 0 || stripeUnit > 16 * 1024 * 1024)) {
    throw new InputError(`erasure profile ${name} stripeUnit must be 0 or a multiple of 4096 up to 16777216`);
  }
  return {
    name,
    plugin,
    k,
    m,
    stripeUnit,
    crushFailureDomain: opt(row, "crushFailureDomain") ?? "",
    crushDeviceClass: opt(row, "crushDeviceClass") ?? "",
    technique: opt(row, "technique") ?? "",
  };
}

function assignBool(out: Record<string, unknown>, row: Record<string, unknown>, key: string) {
  if (row[key] !== undefined) out[key] = boolish(row[key]);
}

/** Scrub hours absent from a recovery block are sent as -1 (unset), not hour 0. */
function cephRecovery(row: Record<string, unknown>): Record<string, unknown> {
  const hour = (key: string): number => {
    const value = opt(row, key);
    if (value === undefined) return -1;
    const parsed = Number(value);
    if (!Number.isInteger(parsed) || parsed < 0 || parsed > 23) throw new InputError(`${key} must be an hour from 0 to 23`);
    return parsed;
  };
  let nearfull = Number(opt(row, "nearfullRatioBp") ?? 0);
  const ratio = opt(row, "nearfullRatio");
  if (ratio !== undefined) {
    const parsed = Number(ratio);
    if (!(parsed > 0 && parsed < 1)) throw new InputError("nearfullRatio must be between 0 and 1, e.g. 0.85");
    nearfull = Math.round(parsed * 10000);
  }
  return {
    maxBackfills: Number(opt(row, "maxBackfills") ?? 0),
    recoveryMaxActive: Number(opt(row, "recoveryMaxActive") ?? 0),
    scrubBeginHour: hour("scrubBeginHour"),
    scrubEndHour: hour("scrubEndHour"),
    nearfullRatioBp: nearfull,
  };
}

function cephExternal(row: Record<string, unknown>): Record<string, unknown> | undefined {
  if (Object.keys(row).length === 0) return undefined;
  const monHosts = commaList(row.monHosts);
  if (!monHosts) throw new InputError("an external Ceph cluster needs monHosts");
  return {
    monHosts,
    pool: assertArg(required(row, "pool", "external pool"), "external pool"),
    clientKeyring: opt(row, "clientKeyring") ?? "",
    clientName: opt(row, "clientName") ?? "",
  };
}

function choice(value: string | undefined, allowed: string[], label: string): string {
  if (value === undefined) return "";
  const lowered = value.toLowerCase();
  if (!allowed.includes(lowered)) throw new InputError(`${label} must be ${allowed.join(", ")}`);
  return lowered;
}

function commaList(value: unknown): string {
  if (Array.isArray(value)) return stringList(value).join(",");
  return typeof value === "string" ? value.split(",").map((item) => item.trim()).filter(Boolean).join(",") : "";
}

/**
 * Ingress resources travel as the canonical JSON spec: the name is separate and
 * everything else is the spec, which the controller parses strictly.
 */
function ingressRequest(spec: Record<string, unknown>): { name: string; specJson: string } {
  const name = assertName(required(spec, "name", "name"), "name");
  const { name: _name, kind: _kind, ...rest } = spec;
  void _name;
  void _kind;
  return { name, specJson: JSON.stringify(rest) };
}

/**
 * MailServer create: strip name/kind/adminSecret from the stored spec, and
 * forward adminSecret only as write-only bytes on CreateMailServer.
 */
function mailServerRequest(spec: Record<string, unknown>): {
  name: string;
  specJson: string;
  adminSecret: Uint8Array;
} {
  const name = assertName(required(spec, "name", "name"), "name");
  const {
    name: _name,
    kind: _kind,
    adminSecret: adminSecretRaw,
    adminSecretFile: _file,
    ...rest
  } = spec;
  void _name;
  void _kind;
  void _file;
  let adminSecret = new Uint8Array();
  if (typeof adminSecretRaw === "string" && adminSecretRaw.length > 0) {
    adminSecret = new TextEncoder().encode(adminSecretRaw);
  }
  return { name, specJson: JSON.stringify(rest), adminSecret };
}

function filesystemMessage(spec: Record<string, unknown>): Record<string, unknown> {
  return {
    name: assertName(required(spec, "name", "name"), "name"),
    spec: {
      cephCluster: assertName(required(spec, "cephCluster", "ceph cluster"), "ceph cluster"),
      quotaBytes: sizeBytes(opt(spec, "quotaBytes") ?? "0", "quota"),
      clients: Array.isArray(spec.clients) ? spec.clients : [],
      fsName: opt(spec, "fsName") ?? "",
    },
  };
}

function objectStoreMessage(spec: Record<string, unknown>): Record<string, unknown> {
  const members = stringList(spec.members).map((item) => assertName(item, "member"));
  if (members.length === 0) throw new InputError("an object store needs at least one member node");
  return {
    name: assertName(required(spec, "name", "name"), "name"),
    spec: {
      cephCluster: assertName(required(spec, "cephCluster", "ceph cluster"), "ceph cluster"),
      members,
      port: opt(spec, "port") ? Number(opt(spec, "port")) : 0,
      tls: boolish(spec.tls),
    },
  };
}

function section(spec: Record<string, unknown>, key: string): Record<string, unknown> {
  const value = spec[key];
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : {};
}

const APPROVAL: Record<string, string> = {
  manual: "CLUSTER_UPDATE_APPROVAL_MANUAL",
  "auto-non-disruptive": "CLUSTER_UPDATE_APPROVAL_AUTO_NON_DISRUPTIVE",
  auto: "CLUSTER_UPDATE_APPROVAL_AUTO",
};

const ACTIVATION: Record<string, string> = {
  test: "CLUSTER_UPDATE_ACTIVATION_TEST",
  switch: "CLUSTER_UPDATE_ACTIVATION_SWITCH",
  boot: "CLUSTER_UPDATE_ACTIVATION_BOOT",
  auto: "CLUSTER_UPDATE_ACTIVATION_AUTO",
};

/**
 * Accepts the shape of cluster-update-X.Y.Z.yaml (target, selector, strategy,
 * activation sections) and the older flat keys (version, flakeRef, flakeRev).
 */
function clusterUpdateMessage(spec: Record<string, unknown>): Record<string, unknown> {
  const target = section(spec, "target");
  const selector = section(spec, "selector");
  const activation = section(spec, "activation");
  const strategyBlock = typeof spec.strategy === "object" ? section(spec, "strategy") : {};
  const strategy = (typeof spec.strategy === "string" ? opt(spec, "strategy") : undefined) ?? opt(strategyBlock, "strategyType") ?? opt(strategyBlock, "type") ?? "one-at-a-time";
  if (strategy !== "one-at-a-time" && strategy !== "canary") throw new InputError("strategy must be one-at-a-time or canary; batch and per-dc are refused");
  const canary = strategy === "canary";
  const soak = strategyBlock.canarySoakSeconds ?? strategyBlock.canary_soak_seconds;
  const canaryNode = opt(strategyBlock, "canaryNode") ?? opt(strategyBlock, "canary_node") ?? opt(strategyBlock, "canaryNodeId") ?? opt(strategyBlock, "canary_node_id");
  if (!canary && (soak !== undefined || canaryNode)) throw new InputError("canarySoakSeconds and canaryNode need strategyType canary");
  const maxUnavailable = strategyBlock.maxUnavailable === undefined ? 1 : Number(strategyBlock.maxUnavailable);
  if (maxUnavailable !== 1) throw new InputError("maxUnavailable must be 1");
  const approval = opt(spec, "approvalPolicy");
  if (approval && !APPROVAL[approval]) throw new InputError("approvalPolicy must be manual, auto-non-disruptive, or auto");
  const mode = opt(activation, "mode") ?? opt(spec, "activationMode");
  if (mode && !ACTIVATION[mode]) throw new InputError("activation mode must be test, switch, boot, or auto");
  const pins = Array.isArray(spec.testedOsPins) ? spec.testedOsPins : [];
  return {
    name: assertName(required(spec, "name", "name"), "name"),
    target: {
      version: assertArg(opt(target, "version") ?? required(spec, "version", "version"), "version"),
      flakeRef: assertArg(opt(target, "flakeRef") ?? required(spec, "flakeRef", "flake ref"), "flake ref"),
      flakeRev: opt(target, "flakeRev") ?? opt(spec, "flakeRev") ?? "",
      nixpkgsRev: opt(target, "nixpkgsRev") ?? opt(spec, "nixpkgsRev") ?? "",
      systemProfile: opt(target, "systemProfile") ?? "",
    },
    selector: {
      nodeIds: stringList(selector.nodeIds),
      labels: stringList(selector.labels),
      datacenters: stringList(selector.datacenters),
      allNodes: boolish(selector.allNodes),
      controllersOnly: boolish(selector.controllersOnly),
    },
    strategy: {
      type: canary ? "CLUSTER_UPDATE_STRATEGY_CANARY" : "CLUSTER_UPDATE_STRATEGY_ONE_AT_A_TIME",
      maxUnavailable: 1,
      batchSize: Number(strategyBlock.batchSize ?? 0),
      canarySoakSeconds: soak === undefined ? 0 : soakSeconds(soak),
      canaryNodeId: canaryNode ? assertName(canaryNode, "canary node") : "",
    },
    drainVms: spec.drainVms === undefined ? true : boolish(spec.drainVms),
    drainTimeoutSeconds: spec.drainTimeoutSeconds === undefined ? 0 : Number(spec.drainTimeoutSeconds),
    activationMode: mode ? ACTIVATION[mode] : "CLUSTER_UPDATE_ACTIVATION_UNSPECIFIED",
    rebootPolicy: opt(activation, "rebootPolicy") ?? opt(spec, "rebootPolicy") ?? "",
    approvalPolicy: approval ? APPROVAL[approval] : "CLUSTER_UPDATE_APPROVAL_UNSPECIFIED",
    automaticRollback: boolish(spec.automaticRollback),
    updateKind: opt(spec, "updateKind") ?? "",
    requiresNixpkgs: boolish(spec.requiresNixpkgs),
    testedOsPins: pins.map((pin) => {
      const row = (pin && typeof pin === "object" ? pin : {}) as Record<string, unknown>;
      return {
        nixpkgsRev: opt(row, "nixpkgsRev") ?? "",
        cephRev: opt(row, "cephRev") ?? "",
        cephSha256: opt(row, "cephSha256") ?? "",
        kubernetesVersion: opt(row, "kubernetesVersion") ?? "",
      };
    }),
    schemaVersion: Number(spec.schemaVersion ?? 0),
    previousSchemaVersion: Number(spec.previousSchemaVersion ?? 0),
    minCompatibleReader: Number(spec.minCompatibleReader ?? 0),
  };
}

function backendEnum(value: string): string {
  const mapped = BACKEND[value.trim().toLowerCase()];
  if (!mapped) throw new InputError("storage backend must be filesystem, lvm, zfs, or ceph");
  return mapped;
}

function desired(value: unknown): string {
  if (value === "running") return "VM_DESIRED_STATE_RUNNING";
  if (value === "stopped") return "VM_DESIRED_STATE_STOPPED";
  if (value === undefined || value === "") return "VM_DESIRED_STATE_UNSPECIFIED";
  throw new InputError("desired state must be running or stopped");
}

function optionalSizeBytes(value: unknown, label: string): string | number {
  if (value === undefined || value === null) return 0;
  if (typeof value !== "string" && typeof value !== "number") {
    throw new InputError(`${label} must be a byte count or a size such as 40G`);
  }
  return sizeBytes(value, label);
}

function sizeBytes(value: string | number, label: string): string {
  if (typeof value === "number") {
    if (!Number.isFinite(value) || value < 0) throw new InputError(`${label} must be a byte count`);
    return String(Math.trunc(value));
  }
  const text = value.trim();
  if (/^\d+$/.test(text)) return text;
  const match = /^([1-9]\d*)\s*([KMGT])i?B?$/i.exec(text);
  if (!match) throw new InputError(`${label} must be a byte count or a size such as 40G`);
  const unit: Record<string, bigint> = { K: 1024n, M: 1024n ** 2n, G: 1024n ** 3n, T: 1024n ** 4n };
  return (BigInt(match[1]) * unit[match[2].toUpperCase()]).toString();
}

function disks(spec: Record<string, unknown>): string[] {
  const value = spec.dataDisks ?? spec.dataDisk;
  if (Array.isArray(value)) return value.filter((item) => typeof item === "string" && item.trim()).map((item) => assertDisk(String(item), "data disk"));
  if (typeof value === "string" && value.trim()) return [assertDisk(value, "data disk")];
  return [];
}

function hostOf(address: string): string {
  if (address.startsWith("[")) {
    const end = address.indexOf("]");
    return end > 1 ? address.slice(1, end) : address;
  }
  return address.slice(0, address.lastIndexOf(":"));
}

function stringList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  return value.filter((item) => typeof item === "string" && item.trim()).map((item) => item.trim());
}

function slurmClusterRequest(spec: Record<string, unknown>): {
  name: string;
  spec: Record<string, unknown>;
} {
  const name = assertName(required(spec, "name", "name"), "name");
  const controller = spec.controller as Record<string, unknown> | undefined;
  if (!controller || typeof controller !== "object") {
    throw new InputError("controller is required (nodeId, address, iface)");
  }
  const controllerSpec = {
    nodeId: required(controller, "nodeId", "controller.nodeId"),
    address: required(controller, "address", "controller.address"),
    iface: required(controller, "iface", "controller.iface"),
  };
  const compute = Array.isArray(spec.compute) ? spec.compute : [];
  if (compute.length === 0) {
    throw new InputError("at least one compute node is required");
  }
  const computeSpec = compute.map((item, index) => {
    if (!item || typeof item !== "object") {
      throw new InputError(`compute[${index}] must be an object`);
    }
    const node = item as Record<string, unknown>;
    return {
      nodeId: required(node, "nodeId", `compute[${index}].nodeId`),
      address: required(node, "address", `compute[${index}].address`),
      iface: required(node, "iface", `compute[${index}].iface`),
      partitions: Array.isArray(node.partitions) ? node.partitions : [],
      reserve: node.reserve ?? { cores: 0, memoryMb: 0 },
      gres: opt(node, "gres") ?? "none",
    };
  });
  const partitions = Array.isArray(spec.partitions) ? spec.partitions : [];
  if (partitions.length === 0) {
    throw new InputError("at least one partition is required");
  }
  const storage = (spec.storage as Record<string, unknown> | undefined) ?? {
    mode: "nfs",
    exports: ["/home", "/scratch"],
  };
  return {
    name,
    spec: {
      clusterName: opt(spec, "clusterName") ?? name,
      controller: controllerSpec,
      backupController: spec.backupController ?? null,
      login: spec.login ?? { nodeIds: [] },
      accounting: spec.accounting ?? { enabled: false },
      compute: computeSpec,
      partitions,
      users: Array.isArray(spec.users) ? spec.users : [],
      storage,
      extraConfig: opt(spec, "extraConfig") ?? "",
      allowControllerHost: spec.allowControllerHost === true,
      gpuDriver: spec.gpuDriver === true,
    },
  };
}

const OPERATOR_ROLES: Record<string, string> = {
  "read-only": "OPERATOR_ROLE_KIND_READ_ONLY",
  "vm-admin": "OPERATOR_ROLE_KIND_VM_ADMIN",
  "cluster-admin": "OPERATOR_ROLE_KIND_CLUSTER_ADMIN",
  "backup-operator": "OPERATOR_ROLE_KIND_BACKUP_OPERATOR",
};

function operatorRole(value: string): string {
  const mapped = OPERATOR_ROLES[value.trim().toLowerCase().replaceAll("_", "-")];
  if (!mapped) throw new InputError("role must be read-only, vm-admin, cluster-admin, or backup-operator");
  return mapped;
}

function kubernetesNodes(value: unknown, role: "control-plane" | "worker", label: string): Record<string, unknown>[] {
  if (value === undefined) return [];
  if (!Array.isArray(value)) throw new InputError(`${label} must be a list`);
  return value.map((item, index) => {
    if (!item || typeof item !== "object") throw new InputError(`${label}[${index}] must be an object`);
    const node = item as Record<string, unknown>;
    const initial = role === "control-plane" && boolish(node.initialCluster);
    return {
      nodeId: assertName(required(node, "nodeId", `${label}[${index}].nodeId`), `${label}[${index}].nodeId`),
      role,
      advertiseAddress: assertArg(required(node, "advertiseAddress", `${label}[${index}].advertiseAddress`), "advertise address"),
      iface: opt(node, "iface") ?? "enp6s0",
      initialCluster: initial,
      joinExisting: role === "worker" || !initial,
    };
  });
}

function kubernetesRequest(spec: Record<string, unknown>): { name: string; spec: Record<string, unknown>; force: boolean } {
  const name = assertName(required(spec, "name", "cluster name"), "cluster name");
  const controlPlane = kubernetesNodes(spec.controlPlaneNodes, "control-plane", "controlPlaneNodes");
  if (controlPlane.length === 0) throw new InputError("controlPlaneNodes must list at least one node");
  const cilium = (spec.cilium && typeof spec.cilium === "object" ? spec.cilium : {}) as Record<string, unknown>;
  const ha = (spec.highAvailability && typeof spec.highAvailability === "object" ? spec.highAvailability : {}) as Record<string, unknown>;
  const local = (spec.localProvisioner && typeof spec.localProvisioner === "object" ? spec.localProvisioner : {}) as Record<string, unknown>;
  const volumes = Array.isArray(local.volumes) ? local.volumes : [];
  const result: Record<string, unknown> = {
    clusterCidr: assertArg(required(spec, "clusterCidr", "cluster CIDR"), "cluster CIDR"),
    serviceCidr: assertArg(required(spec, "serviceCidr", "service CIDR"), "service CIDR"),
    clusterDns: opt(spec, "clusterDns") ?? "10.96.0.10",
    apiServerEndpoint: assertArg(required(spec, "apiServerEndpoint", "API server endpoint"), "API server endpoint"),
    cni: opt(spec, "cni") ?? "cilium",
    ciliumConfig: {
      mode: opt(cilium, "mode") ?? "native-routing",
      mtu: cilium.mtu === undefined ? 1500 : Number(cilium.mtu),
      tunnel: opt(cilium, "tunnel") ?? "disabled",
      autoDirectNodeRoutes: cilium.autoDirectNodeRoutes === undefined ? true : boolish(cilium.autoDirectNodeRoutes),
      loadBalancerIpPools: stringList(cilium.loadBalancerIpPools),
    },
    controlPlaneNodes: controlPlane,
    workerNodes: kubernetesNodes(spec.workerNodes, "worker", "workerNodes"),
    scheduleOnControlPlane: boolish(spec.scheduleOnControlPlane),
    version: opt(spec, "version") ?? "",
  };
  if (boolish(ha.enabled)) {
    result.highAvailability = {
      enabled: true,
      vipAddress: assertArg(required(ha, "vipAddress", "highAvailability.vipAddress"), "VIP address"),
      vipInterface: assertArg(required(ha, "vipInterface", "highAvailability.vipInterface"), "VIP interface"),
      method: "keepalived",
    };
  }
  if (boolish(local.enabled) || volumes.length > 0) {
    result.localProvisioner = {
      enabled: boolish(local.enabled),
      storageClassName: opt(local, "storageClassName") ?? "",
      mode: opt(local, "mode") ?? "",
      volumes: volumes.map((item, index) => {
        if (!item || typeof item !== "object") throw new InputError(`localProvisioner.volumes[${index}] must be an object`);
        const row = item as Record<string, unknown>;
        return {
          name: assertName(required(row, "name", "volume name"), "volume name"),
          nodeId: assertName(required(row, "nodeId", "node id"), "node id"),
          storageClass: opt(row, "storageClass") ?? "",
          sizeBytes: row.sizeBytes === undefined ? "0" : sizeBytes(row.sizeBytes as string | number, "size"),
          fsType: opt(row, "fsType") ?? "",
          mountPath: opt(row, "mountPath") ?? "",
          role: opt(row, "role") ?? "",
          volumeGroup: opt(row, "volumeGroup") ?? "",
        };
      }),
    };
  }
  // Plan and update read force; create ignores it.
  return { name, spec: result, force: boolish(spec.force) };
}

const POSTGRESQL_PACKAGES = new Set([
  "postgresql",
  "postgresql_14",
  "postgresql_15",
  "postgresql_16",
  "postgresql_17",
]);

function postgresqlClusterPlan(spec: Record<string, unknown>): Record<string, unknown> {
  const name = assertName(required(spec, "name", "name"), "name");
  const body = { ...spec };
  delete body.name;
  return { name, spec: body };
}

function postgresqlRequest(spec: Record<string, unknown>): Record<string, unknown> {
  const name = assertName(required(spec, "name", "name"), "name");
  const database = opt(spec, "database") ?? name;
  if (!/^[A-Za-z_][A-Za-z0-9_]{0,62}$/.test(database)) {
    throw new InputError(
      "database must be a PostgreSQL identifier: a letter or underscore, then letters, digits, or underscores",
    );
  }
  const packageName = opt(spec, "package") ?? "postgresql";
  if (!POSTGRESQL_PACKAGES.has(packageName)) {
    throw new InputError(
      "package must be postgresql, postgresql_14, postgresql_15, postgresql_16, or postgresql_17",
    );
  }
  const port = spec.port == null || spec.port === "" ? 5432 : Number(spec.port);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new InputError("port must be an integer from 1 to 65535");
  }
  return {
    name,
    database,
    package: packageName,
    port,
    targetNode: opt(spec, "targetNode") ?? "",
  };
}

/** The controller's limit on a canary soak. */
const MAX_SOAK_SECONDS = 7 * 86400;

/** Seconds, or a duration with a unit as kctl takes it: 90s, 45m, 2h, 1d. */
export function soakSeconds(value: unknown): number {
  const raw = typeof value === "number" ? String(value) : typeof value === "string" ? value.trim() : "";
  const match = /^(\d+)\s*([smhd]?)$/i.exec(raw);
  if (!match) throw new InputError("soak must be seconds or a duration such as 90s, 45m, 2h, or 1d");
  const unit = { "": 1, s: 1, m: 60, h: 3600, d: 86400 }[match[2].toLowerCase() as "" | "s" | "m" | "h" | "d"];
  const seconds = Number(match[1]) * unit;
  if (seconds < 1 || seconds > MAX_SOAK_SECONDS) throw new InputError(`soak must be between 1 second and ${MAX_SOAK_SECONDS / 86400} days`);
  return seconds;
}

function releaseTag(version: string): string {
  return version.startsWith("v") ? version : `v${version}`;
}

function opt(spec: Record<string, unknown>, key: string): string | undefined {
  const value = spec[key];
  if (typeof value === "number") return String(value);
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

function required(spec: Record<string, unknown>, key: string, label: string): string {
  const value = opt(spec, key);
  if (!value) throw new InputError(`${label} is required`);
  return value;
}

function boolish(value: unknown): boolean {
  return value === true || value === "true" || value === "yes";
}
