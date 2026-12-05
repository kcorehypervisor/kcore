use crate::auth::OperatorRole;

/// Fine-grained storage and Ceph capabilities. Roles remain built-in bundles
/// of these permissions, while operator grants can narrow them by scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    StorageView,
    VolumeCreate,
    VolumeResize,
    VolumeAttach,
    VolumeSnapshot,
    VolumeRestore,
    VolumeDelete,
    CephPoolManage,
    CephMemberAdd,
    CephMemberRemove,
    CephMaintenance,
    CephClusterCreate,
    CephClusterDelete,
    CephFenceLift,
    CephCredentialsRead,
}

pub const ALL_PERMISSIONS: &[Permission] = &[
    Permission::StorageView,
    Permission::VolumeCreate,
    Permission::VolumeResize,
    Permission::VolumeAttach,
    Permission::VolumeSnapshot,
    Permission::VolumeRestore,
    Permission::VolumeDelete,
    Permission::CephPoolManage,
    Permission::CephMemberAdd,
    Permission::CephMemberRemove,
    Permission::CephMaintenance,
    Permission::CephClusterCreate,
    Permission::CephClusterDelete,
    Permission::CephFenceLift,
    Permission::CephCredentialsRead,
];

impl Permission {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StorageView => "storage.view",
            Self::VolumeCreate => "volume.create",
            Self::VolumeResize => "volume.resize",
            Self::VolumeAttach => "volume.attach",
            Self::VolumeSnapshot => "volume.snapshot",
            Self::VolumeRestore => "volume.restore",
            Self::VolumeDelete => "volume.delete",
            Self::CephPoolManage => "ceph.pool.manage",
            Self::CephMemberAdd => "ceph.member.add",
            Self::CephMemberRemove => "ceph.member.remove",
            Self::CephMaintenance => "ceph.maintenance",
            Self::CephClusterCreate => "ceph.cluster.create",
            Self::CephClusterDelete => "ceph.cluster.delete",
            Self::CephFenceLift => "ceph.fence.lift",
            Self::CephCredentialsRead => "ceph.credentials.read",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        ALL_PERMISSIONS
            .iter()
            .copied()
            .find(|permission| permission.as_str() == value)
    }
}

/// Permissions inherited from a role. The role lattice remains cumulative.
pub fn role_permissions(role: OperatorRole) -> &'static [Permission] {
    match role {
        OperatorRole::ReadOnly => &[Permission::StorageView],
        OperatorRole::BackupOperator => &[
            Permission::StorageView,
            Permission::VolumeCreate,
            Permission::VolumeSnapshot,
            Permission::VolumeDelete,
        ],
        OperatorRole::VmAdmin => &[
            Permission::StorageView,
            Permission::VolumeCreate,
            Permission::VolumeResize,
            Permission::VolumeAttach,
            Permission::VolumeSnapshot,
            Permission::VolumeRestore,
            Permission::VolumeDelete,
        ],
        OperatorRole::ClusterAdmin => ALL_PERMISSIONS,
    }
}

pub fn role_has_permission(role: OperatorRole, permission: Permission) -> bool {
    role_permissions(role).contains(&permission)
}

/// An empty grant is cluster-wide. A Ceph-cluster grant covers its pools;
/// a pool grant only covers that exact pool.
pub fn scope_covers(grant_scope: &str, requested_scope: &str) -> bool {
    if grant_scope.is_empty() {
        return true;
    }
    grant_scope == requested_scope
        || requested_scope
            .strip_prefix(grant_scope)
            .is_some_and(|suffix| suffix.starts_with("/pool:"))
}

pub fn valid_scope(scope: &str) -> bool {
    if scope.is_empty() {
        return true;
    }
    let Some(rest) = scope.strip_prefix("ceph:") else {
        return false;
    };
    let (cluster, pool) = match rest.split_once("/pool:") {
        Some((cluster, pool)) => (cluster, Some(pool)),
        None => (rest, None),
    };
    !cluster.is_empty()
        && !cluster.contains('/')
        && !cluster.chars().any(char::is_whitespace)
        && pool.is_none_or(|pool| {
            !pool.is_empty() && !pool.contains('/') && !pool.chars().any(char::is_whitespace)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_strings_round_trip() {
        for permission in ALL_PERMISSIONS {
            assert_eq!(Permission::from_str(permission.as_str()), Some(*permission));
        }
        assert_eq!(Permission::from_str("volume.unknown"), None);
    }

    #[test]
    fn role_bundles_are_cumulative() {
        for permission in role_permissions(OperatorRole::ReadOnly) {
            assert!(role_has_permission(
                OperatorRole::BackupOperator,
                *permission
            ));
        }
        for permission in role_permissions(OperatorRole::BackupOperator) {
            assert!(role_has_permission(OperatorRole::VmAdmin, *permission));
        }
        for permission in role_permissions(OperatorRole::VmAdmin) {
            assert!(role_has_permission(OperatorRole::ClusterAdmin, *permission));
        }
    }

    #[test]
    fn ceph_scope_contains_its_pools_only() {
        assert!(scope_covers("", "ceph:prod/pool:vms"));
        assert!(scope_covers("ceph:prod", "ceph:prod/pool:vms"));
        assert!(scope_covers("ceph:prod/pool:vms", "ceph:prod/pool:vms"));
        assert!(!scope_covers("ceph:prod", "ceph:other/pool:vms"));
        assert!(!scope_covers(
            "ceph:prod/pool:vms",
            "ceph:prod/pool:backups"
        ));
        assert!(valid_scope(""));
        assert!(valid_scope("ceph:prod"));
        assert!(valid_scope("ceph:prod/pool:vms"));
        assert!(!valid_scope("prod"));
        assert!(!valid_scope("ceph:prod/other:vms"));
    }
}
