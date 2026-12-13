//! Build `ApiInfo` for GetApiInfo.

use kcore_api::{
    parse_deprecations_toml, ApiInfoBuilder, ProductVersion, API_GENERATION, API_VERSION_V1,
    FEATURE_CORE, FEATURE_HOST_FIREWALL, FEATURE_MAIL, FEATURE_NIX_CONFIG,
};

use crate::api_proto;

const DEPRECATIONS_TOML: &str = include_str!("../../../api/deprecations.toml");
const PRODUCT_VERSION: &str = env!("CARGO_PKG_VERSION");

const CONTROLLER_KINDS: &[&str] = &[
    "VM",
    "Container",
    "RegistryCredential",
    "Network",
    "SshKey",
    "SecurityGroup",
    "PostgreSQL",
    "DiskLayout",
    "CephCluster",
    "SharedFilesystem",
    "ObjectStore",
    "ObjectUser",
    "KubernetesCluster",
    "ClusterUpdate",
    "SlurmCluster",
    "PostgresqlCluster",
    "Volume",
    "SnapshotPolicy",
    "Operator",
    "IngressGateway",
    "IngressRoute",
    "WafPolicy",
    "MailServer",
    "NodeVgpu",
    "Node",
    "NixConfig",
];

pub fn build_api_info() -> api_proto::ApiInfo {
    let version =
        ProductVersion::parse(PRODUCT_VERSION).unwrap_or_else(|_| ProductVersion::new(0, 9, 1));
    let deprecations = parse_deprecations_toml(DEPRECATIONS_TOML).unwrap_or_default();
    let kinds = CONTROLLER_KINDS
        .iter()
        .map(|k| (k.to_string(), vec![API_VERSION_V1.to_string()]))
        .collect();
    let builder = ApiInfoBuilder::new(version)
        .with_deprecations(deprecations)
        .with_kinds(kinds);

    api_proto::ApiInfo {
        product_version: version.to_string(),
        api_generation: API_GENERATION,
        min_peer_version: builder.min_peer_version(),
        max_peer_version: builder.max_peer_version(),
        features: vec![
            api_proto::ApiFeature {
                id: FEATURE_CORE.to_string(),
                since: "0.0.0".to_string(),
                stability: "stable".to_string(),
            },
            api_proto::ApiFeature {
                id: FEATURE_MAIL.to_string(),
                since: "0.9.1".to_string(),
                stability: "stable".to_string(),
            },
            api_proto::ApiFeature {
                id: FEATURE_NIX_CONFIG.to_string(),
                since: "0.9.2".to_string(),
                stability: "stable".to_string(),
            },
            api_proto::ApiFeature {
                id: FEATURE_HOST_FIREWALL.to_string(),
                since: "0.9.2".to_string(),
                stability: "stable".to_string(),
            },
        ],
        deprecations: builder
            .deprecations
            .iter()
            .map(|d| api_proto::ApiDeprecation {
                symbol: d.symbol.clone(),
                replacement: d.replacement.clone(),
                removed_in: d.removed_in.clone().unwrap_or_default(),
                permanent: d.permanent,
            })
            .collect(),
        kinds: builder
            .kinds
            .into_iter()
            .map(|(kind, api_versions)| api_proto::ApiKind { kind, api_versions })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_info_has_generation_one_and_core() {
        let info = build_api_info();
        assert_eq!(info.api_generation, 1);
        assert_eq!(info.features[0].id, FEATURE_CORE);
        assert!(info.features.iter().any(|f| f.id == FEATURE_MAIL));
        assert!(info.features.iter().any(|f| f.id == FEATURE_NIX_CONFIG));
        assert!(info.features.iter().any(|f| f.id == FEATURE_HOST_FIREWALL));
        assert!(info.kinds.iter().any(|k| k.kind == "VM"));
        assert!(info.kinds.iter().any(|k| k.kind == "MailServer"));
        assert!(info.kinds.iter().any(|k| k.kind == "NixConfig"));
    }
}
