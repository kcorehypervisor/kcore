//! Static RBAC tables for `GetComplianceReport`, docs parity, and tests.
//!
//! Handler enforcement lives in `controller.rs` / `admin.rs`; when adding an RPC,
//! update the slices here and wire `require_*_operator` in the handler.

use crate::auth::{OperatorRole, CN_NODE_PREFIX};
use crate::controller_proto;

/// Compliance label for identities allowed on operator-management RPCs on `Controller`.
pub(crate) const ACL_OPERATOR_AND_PEER_CTRL: &str = "kctl|kctl:*|kcore-controller-*";

/// `ControllerAdmin::ApplyNixConfig` — human operators only (see `require_admin_operator`).
pub(crate) const ACL_HUMAN_OPERATOR: &str = "kctl|kctl:*";

pub(crate) fn acl_entry(
    method: &str,
    identity: &str,
    required_operator_role: &str,
) -> controller_proto::AccessControlEntry {
    controller_proto::AccessControlEntry {
        rpc_method: method.to_string(),
        allowed_identities: if identity.ends_with('-') {
            format!("{identity}*")
        } else {
            identity.to_string()
        },
        required_operator_role: required_operator_role.to_string(),
    }
}

/// Operator / peer-controller RPCs on [`Controller`](crate::grpc::ControllerService)
/// **before** the node-agent `RenewNodeCert` row in the compliance report (deterministic order).
pub(crate) static CONTROLLER_OPERATOR_RPC_BEFORE_RENEW: &[(&str, &str)] = &[
    ("CreateVm", "backup-operator"),
    ("UpdateVm", "vm-admin"),
    ("DeleteVm", "backup-operator"),
    ("SetVmDesiredState", "backup-operator"),
    ("GetVm", "read-only"),
    ("ListVms", "read-only"),
    ("AttachVmConsole", "vm-admin"),
    ("OpenVmConsole", "vm-admin"),
    ("SendVmConsoleInput", "vm-admin"),
    ("CreateWorkload", "vm-admin"),
    ("DeleteWorkload", "vm-admin"),
    ("SetWorkloadDesiredState", "vm-admin"),
    ("GetWorkload", "read-only"),
    ("ListWorkloads", "read-only"),
    ("GetContainerLogs", "vm-admin"),
    ("CreateRegistryCredential", "cluster-admin"),
    ("ListRegistryCredentials", "vm-admin"),
    ("DeleteRegistryCredential", "cluster-admin"),
    ("CreateNetwork", "vm-admin"),
    ("DeleteNetwork", "vm-admin"),
    ("ListNetworks", "read-only"),
    ("CreatePostgresql", "vm-admin"),
    ("DeletePostgresql", "vm-admin"),
    ("GetPostgresql", "read-only"),
    ("ListPostgresqls", "read-only"),
    ("CreateSecurityGroup", "vm-admin"),
    ("GetSecurityGroup", "read-only"),
    ("ListSecurityGroups", "read-only"),
    ("DeleteSecurityGroup", "vm-admin"),
    ("AttachSecurityGroup", "vm-admin"),
    ("DetachSecurityGroup", "vm-admin"),
    ("ListNodes", "read-only"),
    ("GetNode", "read-only"),
    ("ListGpus", "read-only"),
    ("ListPciDevices", "read-only"),
    ("ConfigureNodeVgpu", "cluster-admin"),
    ("GetNodeVgpu", "read-only"),
    ("RebootNode", "cluster-admin"),
    ("CreateSshKey", "vm-admin"),
    ("DeleteSshKey", "vm-admin"),
    ("ListSshKeys", "read-only"),
    ("GetSshKey", "read-only"),
    ("DrainNode", "cluster-admin"),
    ("SetNodeMaintenance", "cluster-admin"),
    ("CordonNode", "cluster-admin"),
    ("UncordonNode", "cluster-admin"),
    ("DeleteNode", "cluster-admin"),
    ("GetClusterHealth", "read-only"),
    ("GetHaStatus", "read-only"),
    ("ListHaEvents", "read-only"),
    ("BackupCluster", "cluster-admin"),
    ("RestoreCluster", "cluster-admin"),
    ("MigrateVm", "vm-admin"),
    ("GetLiveMigrateReceiveStatus", "read-only"),
    // Clearing a receive session can kill an in-flight migration, so it sits
    // with DrainNode rather than with MigrateVm.
    ("ResetLiveMigrateReceive", "cluster-admin"),
    ("ApproveNode", "cluster-admin"),
    ("RejectNode", "cluster-admin"),
];

/// Operator / peer-controller RPCs **after** `RenewNodeCert` in the compliance report.
pub(crate) static CONTROLLER_OPERATOR_RPC_AFTER_RENEW: &[(&str, &str)] = &[
    ("IssueNodeBootstrapCert", "cluster-admin"),
    ("RotateSubCa", "cluster-admin"),
    ("ReloadTls", "cluster-admin"),
    ("GetComplianceReport", "read-only"),
    ("GetCryptoConfig", "read-only"),
    ("ExportSbom", "read-only"),
    ("ListAuditEvents", "read-only"),
    ("GetNetworkOverview", "read-only"),
    ("GetStorageOverview", "read-only"),
    ("ListVolumes", "read-only"),
    ("GetVolume", "read-only"),
    // docs/backup.md explicitly grants CreateVolume to backup-operator.
    ("CreateVolume", "backup-operator"),
    ("AttachVolume", "vm-admin"),
    ("AttachSharedFilesystem", "vm-admin"),
    ("DetachVolume", "vm-admin"),
    ("ResizeVolume", "vm-admin"),
    ("FormatVolume", "vm-admin"),
    ("MountVolume", "vm-admin"),
    ("UnmountVolume", "vm-admin"),
    ("EncryptVolume", "vm-admin"),
    ("ListVmOperations", "read-only"),
    ("GetVmOperation", "read-only"),
    ("CancelVmOperation", "vm-admin"),
    ("CreateVolumeSnapshot", "backup-operator"),
    ("ListVolumeSnapshots", "read-only"),
    ("DeleteVolumeSnapshot", "backup-operator"),
    ("RestoreVolume", "vm-admin"),
    ("FlattenVolume", "vm-admin"),
    ("CopyVolume", "vm-admin"),
    ("ConvertVolume", "vm-admin"),
    ("ExposeVolumeSnapshot", "backup-operator"),
    ("UnexposeVolumeSnapshot", "backup-operator"),
    ("ListVolumeChangedExtents", "backup-operator"),
    ("ReadVolumeBlocks", "backup-operator"),
    ("WriteVolumeBlocks", "backup-operator"),
    ("FreezeVmFilesystems", "backup-operator"),
    ("PrepareInstantRecovery", "backup-operator"),
    ("FinalizeInstantRecovery", "backup-operator"),
    ("DeleteVolume", "backup-operator"),
    ("ConvertVmStorage", "vm-admin"),
    ("CopyVolumeToCluster", "vm-admin"),
    ("CreateSnapshotPolicy", "vm-admin"),
    ("GetSnapshotPolicy", "read-only"),
    ("ListSnapshotPolicies", "read-only"),
    ("DeleteSnapshotPolicy", "vm-admin"),
    ("CreateDiskLayout", "cluster-admin"),
    ("GetDiskLayout", "read-only"),
    ("ListDiskLayouts", "read-only"),
    ("DeleteDiskLayout", "cluster-admin"),
    ("ClassifyDiskLayout", "read-only"),
    ("PlanNodeSpec", "read-only"),
    ("ApplyNodeSpec", "cluster-admin"),
    ("GetNodeSpec", "read-only"),
    ("ListNodeSpecs", "read-only"),
    ("PlanCephCluster", "cluster-admin"),
    ("CreateCephCluster", "cluster-admin"),
    ("GetCephCluster", "read-only"),
    ("ListCephClusters", "read-only"),
    ("DeleteCephCluster", "cluster-admin"),
    ("GetCephClusterCapacity", "read-only"),
    ("GetCephDashboardCredentials", "cluster-admin"),
    ("SetCephDashboardCredentials", "cluster-admin"),
    ("FinalizeCephOsdRelease", "cluster-admin"),
    ("RotateCephMonKey", "cluster-admin"),
    ("RotateCephOsdDmcrypt", "cluster-admin"),
    ("ListVolumeTrash", "read-only"),
    ("PurgeVolumeTrash", "cluster-admin"),
    ("PlanSlurmCluster", "cluster-admin"),
    ("CreateSlurmCluster", "cluster-admin"),
    ("GetSlurmCluster", "read-only"),
    ("ListSlurmClusters", "read-only"),
    ("DeleteSlurmCluster", "cluster-admin"),
    ("RotateSlurmMungeKey", "cluster-admin"),
    ("DrainSlurmNode", "cluster-admin"),
    ("ResumeSlurmNode", "cluster-admin"),
    ("PlanPostgresqlCluster", "cluster-admin"),
    ("CreatePostgresqlCluster", "cluster-admin"),
    ("UpdatePostgresqlCluster", "cluster-admin"),
    ("GetPostgresqlCluster", "read-only"),
    ("ListPostgresqlClusters", "read-only"),
    ("DeletePostgresqlCluster", "cluster-admin"),
    ("ScalePostgresqlCluster", "cluster-admin"),
    ("ReplacePostgresqlMember", "cluster-admin"),
    ("ReinitPostgresqlMember", "cluster-admin"),
    ("UpgradePostgresqlCluster", "cluster-admin"),
    ("FinalizePostgresqlUpgrade", "cluster-admin"),
    ("RollbackPostgresqlUpgrade", "cluster-admin"),
    ("SwitchoverPostgresqlCluster", "cluster-admin"),
    ("FailoverPostgresqlCluster", "cluster-admin"),
    ("SetPostgresqlMaintenance", "cluster-admin"),
    ("GetPostgresqlClusterHealth", "read-only"),
    ("ListPostgresqlClusterEvents", "read-only"),
    ("GetPostgresqlOperation", "read-only"),
    ("ListPostgresqlOperations", "read-only"),
    ("CancelPostgresqlOperation", "cluster-admin"),
    ("GetPostgresqlClusterCredentials", "cluster-admin"),
    ("CreateSharedFilesystem", "cluster-admin"),
    ("GetSharedFilesystem", "read-only"),
    ("ListSharedFilesystems", "read-only"),
    ("DeleteSharedFilesystem", "cluster-admin"),
    ("PlanIngress", "read-only"),
    ("CreateIngressGateway", "cluster-admin"),
    ("GetIngressGateway", "read-only"),
    ("ListIngressGateways", "read-only"),
    ("DeleteIngressGateway", "cluster-admin"),
    ("CreateIngressRoute", "vm-admin"),
    ("GetIngressRoute", "read-only"),
    ("ListIngressRoutes", "read-only"),
    ("DeleteIngressRoute", "vm-admin"),
    ("SetIngressRouteWafMode", "vm-admin"),
    ("CreateWafPolicy", "cluster-admin"),
    ("GetWafPolicy", "read-only"),
    ("ListWafPolicies", "read-only"),
    ("DeleteWafPolicy", "cluster-admin"),
    ("ListWafEvents", "read-only"),
    ("SetIngressSecret", "cluster-admin"),
    ("PlanMail", "read-only"),
    ("CreateMailServer", "cluster-admin"),
    ("GetMailServer", "read-only"),
    ("ListMailServers", "read-only"),
    ("DeleteMailServer", "cluster-admin"),
    ("SetMailAdminSecret", "cluster-admin"),
    ("CreateObjectStore", "cluster-admin"),
    ("GetObjectStore", "read-only"),
    ("ListObjectStores", "read-only"),
    ("DeleteObjectStore", "cluster-admin"),
    ("CreateObjectUser", "cluster-admin"),
    ("DeleteObjectUser", "cluster-admin"),
    ("CreateClusterUpdate", "cluster-admin"),
    ("GetClusterUpdate", "read-only"),
    ("ListClusterUpdates", "read-only"),
    ("PlanClusterUpdate", "read-only"),
    ("ApproveClusterUpdate", "cluster-admin"),
    ("CancelClusterUpdate", "cluster-admin"),
    ("RollbackClusterUpdate", "cluster-admin"),
    ("RebootClusterUpdateNode", "cluster-admin"),
    ("PromoteClusterUpdate", "cluster-admin"),
    ("SetClusterVersion", "cluster-admin"),
    ("GetClusterVersion", "read-only"),
    ("GetApiInfo", "read-only"),
    ("SetSubscription", "cluster-admin"),
    ("GetSubscription", "cluster-admin"),
    ("CreateOperator", "cluster-admin"),
    ("DeleteOperator", "cluster-admin"),
    ("ListOperators", "cluster-admin"),
    ("GetOperator", "cluster-admin"),
    ("GrantOperatorRole", "cluster-admin"),
    ("RevokeOperatorRole", "cluster-admin"),
    ("GrantOperatorPermission", "cluster-admin"),
    ("RevokeOperatorPermission", "cluster-admin"),
    ("ListOperatorGrants", "cluster-admin"),
    ("IssueOperatorCert", "cluster-admin"),
    ("PlanKubernetesCluster", "cluster-admin"),
    ("CreateKubernetesCluster", "cluster-admin"),
    ("UpdateKubernetesCluster", "cluster-admin"),
    ("GetKubernetesCluster", "read-only"),
    ("ListKubernetesClusters", "read-only"),
    ("DeleteKubernetesCluster", "cluster-admin"),
    ("ScaleKubernetesCluster", "cluster-admin"),
    ("GetKubernetesClusterHealth", "read-only"),
    ("GetKubernetesCertificates", "read-only"),
    ("RotateKubernetesCertificates", "cluster-admin"),
    ("RotateKubernetesCa", "cluster-admin"),
    ("RotateKubernetesEncryption", "cluster-admin"),
    ("CreateKubernetesBackup", "cluster-admin"),
    ("ListKubernetesBackups", "read-only"),
    ("DeleteKubernetesBackup", "cluster-admin"),
    ("RestoreKubernetesBackup", "cluster-admin"),
    ("RollbackKubernetesUpgrade", "cluster-admin"),
    ("ReplaceKubernetesNode", "cluster-admin"),
    ("RotateNodeCerts", "cluster-admin"),
    ("ListCertificates", "read-only"),
    ("RevokeCertificate", "cluster-admin"),
    ("GetPkiStatus", "read-only"),
    // GetCrl also accepts node certificates so agents can fetch revocation
    // data over their existing channel; the operator floor is read-only.
    ("GetCrl", "read-only"),
];

/// `ControllerAdmin` service RPCs (separate tonic service; listed at end of compliance output).
pub(crate) static CONTROLLER_ADMIN_RPC_ACL: &[(&str, &str, &str)] = &[
    ("ApplyNixConfig", ACL_HUMAN_OPERATOR, "cluster-admin"),
    (
        "GetReplicationEvents",
        ACL_OPERATOR_AND_PEER_CTRL,
        "cluster-admin",
    ),
    (
        "AckReplicationEvents",
        ACL_OPERATOR_AND_PEER_CTRL,
        "cluster-admin",
    ),
    (
        "GetReplicationStatus",
        ACL_OPERATOR_AND_PEER_CTRL,
        "cluster-admin",
    ),
    (
        "ListReplicationConflicts",
        ACL_OPERATOR_AND_PEER_CTRL,
        "cluster-admin",
    ),
    (
        "ResolveReplicationConflict",
        ACL_OPERATOR_AND_PEER_CTRL,
        "cluster-admin",
    ),
];

/// `Auth` RPCs. Identities: `anyone` reaches Login without a token; `web:pending`
/// is the token Login returns; `web:session` and `web:api` are bearer tokens on
/// the web listener. Self-service RPCs act only on the caller's own operator.
pub(crate) static AUTH_RPC_ACL: &[(&str, &str, &str)] = &[
    ("Login", "anyone", ""),
    ("VerifySecondFactor", "web:pending", ""),
    ("BeginTotpEnrollment", "web:pending|web:session", ""),
    ("ConfirmTotpEnrollment", "web:pending|web:session", ""),
    ("Logout", "web:pending|web:session|web:api", ""),
    ("WhoAmI", "kctl|kctl:*|web:session|web:api", ""),
    ("ChangePassword", "web:session", ""),
    ("ListSessions", "kctl:*|web:session|web:api", ""),
    ("RevokeSession", "kctl:*|web:session|web:api", ""),
    ("CreateApiToken", "web:session", ""),
    ("ListApiTokens", "kctl:*|web:session|web:api", ""),
    ("RevokeApiToken", "kctl:*|web:session|web:api", ""),
    (
        "SetOperatorPassword",
        "kctl|kctl:*|web:session|web:api",
        "cluster-admin",
    ),
    (
        "ResetOperatorSecondFactor",
        "kctl|kctl:*|web:session|web:api",
        "cluster-admin",
    ),
];

/// Full access-control table returned by `GetComplianceReport`.
pub(crate) fn compliance_access_control_entries() -> Vec<controller_proto::AccessControlEntry> {
    let mut v = vec![
        acl_entry("RegisterNode", CN_NODE_PREFIX, ""),
        acl_entry("Heartbeat", CN_NODE_PREFIX, ""),
        acl_entry("SyncVmState", CN_NODE_PREFIX, ""),
        acl_entry("SyncWorkloadState", CN_NODE_PREFIX, ""),
    ];
    v.extend(
        CONTROLLER_OPERATOR_RPC_BEFORE_RENEW
            .iter()
            .map(|(m, r)| acl_entry(m, ACL_OPERATOR_AND_PEER_CTRL, r)),
    );
    v.push(acl_entry("RenewNodeCert", CN_NODE_PREFIX, ""));
    v.push(acl_entry("SignNodeCsr", CN_NODE_PREFIX, ""));
    v.extend(
        CONTROLLER_OPERATOR_RPC_AFTER_RENEW
            .iter()
            .map(|(m, r)| acl_entry(m, ACL_OPERATOR_AND_PEER_CTRL, r)),
    );
    v.extend(
        CONTROLLER_ADMIN_RPC_ACL
            .iter()
            .map(|(m, id, r)| acl_entry(m, id, r)),
    );
    v.extend(AUTH_RPC_ACL.iter().map(|(m, id, r)| acl_entry(m, id, r)));
    v
}

/// Parsed `(rpc_method, min_role)` for all operator-visible `Controller` RPCs (both slices).
pub(crate) fn controller_operator_rbac_pairs() -> Vec<(&'static str, OperatorRole)> {
    CONTROLLER_OPERATOR_RPC_BEFORE_RENEW
        .iter()
        .chain(CONTROLLER_OPERATOR_RPC_AFTER_RENEW.iter())
        .map(|(m, r)| {
            (
                *m,
                OperatorRole::from_db_str(r).unwrap_or_else(|| {
                    panic!("invalid role str {r} for RPC {m}");
                }),
            )
        })
        .collect()
}

/// Matrix lookup for handler checks. New handlers must add their RPC here
/// before calling `require_operator`.
pub(crate) fn required_role(rpc: &str) -> Option<OperatorRole> {
    controller_operator_rbac_pairs()
        .into_iter()
        .find_map(|(method, role)| (method == rpc).then_some(role))
}

/// `(rpc, identity_label, min_role)` for `ControllerAdmin`.
pub(crate) fn controller_admin_rbac_pairs() -> Vec<(&'static str, &'static str, OperatorRole)> {
    CONTROLLER_ADMIN_RPC_ACL
        .iter()
        .map(|(m, id, r)| {
            (
                *m,
                *id,
                OperatorRole::from_db_str(r).unwrap_or_else(|| {
                    panic!("invalid role str {r} for admin RPC {m}");
                }),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn controller_operator_rpc_names_unique() {
        let mut names: Vec<_> = CONTROLLER_OPERATOR_RPC_BEFORE_RENEW
            .iter()
            .chain(CONTROLLER_OPERATOR_RPC_AFTER_RENEW.iter())
            .map(|(m, _)| *m)
            .collect();
        let orig = names.clone();
        names.sort();
        names.dedup();
        assert_eq!(
            orig.len(),
            names.len(),
            "duplicate RPC name in controller operator ACL slices"
        );
    }

    #[test]
    fn compliance_acl_has_expected_entry_count() {
        let v = compliance_access_control_entries();
        assert!(
            v.len() >= 60,
            "compliance ACL unexpectedly short (got {})",
            v.len()
        );
    }

    fn snake_to_rpc(name: &str) -> String {
        name.split('_')
            .map(|part| {
                let mut chars = part.chars();
                chars
                    .next()
                    .map(|first| first.to_ascii_uppercase().to_string() + chars.as_str())
                    .unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn every_controller_require_operator_call_is_in_matrix() {
        // Submodule RPC adapters delegate through helper names (for example
        // `pg_plan_rpc`) rather than protobuf method names; their public rows
        // are curated above. This scan covers the main Controller trait impl.
        let sources = [include_str!("controller.rs")];
        let mut missing = Vec::new();
        let mut mismatched = Vec::new();
        for source in sources {
            let mut current_fn = "";
            for line in source.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("async fn ") {
                    current_fn = rest.split('(').next().unwrap_or_default();
                }
                let Some(rest) =
                    trimmed.strip_prefix("self.require_operator(&request, OperatorRole::")
                else {
                    continue;
                };
                let role_name = rest.split(')').next().unwrap_or_default();
                let rpc = snake_to_rpc(current_fn);
                let actual = match role_name {
                    "ReadOnly" => OperatorRole::ReadOnly,
                    "BackupOperator" => OperatorRole::BackupOperator,
                    "VmAdmin" => OperatorRole::VmAdmin,
                    "ClusterAdmin" => OperatorRole::ClusterAdmin,
                    other => panic!("unknown role {other} at {rpc}"),
                };
                match required_role(&rpc) {
                    None => missing.push(rpc),
                    Some(declared) if declared != actual => {
                        mismatched.push((rpc, declared, actual));
                    }
                    Some(_) => {}
                }
            }
        }
        assert!(
            missing.is_empty(),
            "RPCs missing from RBAC matrix: {missing:?}"
        );
        assert!(
            mismatched.is_empty(),
            "handler roles differ from RBAC matrix: {mismatched:?}"
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 256, .. ProptestConfig::default() })]

        /// Random effective role vs every declared minimum: decision matches the role lattice.
        #[test]
        fn operator_rpc_role_matrix_matches_partial_order(
            eff in prop::sample::select(vec![
                OperatorRole::ReadOnly,
                OperatorRole::BackupOperator,
                OperatorRole::VmAdmin,
                OperatorRole::ClusterAdmin,
            ])
        ) {
            for (_method, required) in controller_operator_rbac_pairs() {
                let allowed = eff.satisfies(required);
                prop_assert_eq!(allowed, eff >= required);
            }
            for (_method, _id, required) in controller_admin_rbac_pairs() {
                let allowed = eff.satisfies(required);
                prop_assert_eq!(allowed, eff >= required);
            }
        }
    }
}
