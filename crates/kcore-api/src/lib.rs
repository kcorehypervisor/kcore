//! API compatibility contract helpers.
//!
//! Product version, API generation, and the SQLite schema version are three
//! different numbers. See `docs/api-compatibility.md`.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Deserialize;
use tonic::metadata::{Ascii, MetadataKey, MetadataMap, MetadataValue};
use tonic::{Request, Status};

pub const API_GENERATION: i32 = 1;
pub const META_CLIENT_NAME: &str = "kcore-client-name";
pub const META_CLIENT_VERSION: &str = "kcore-client-version";
pub const META_API_GENERATION: &str = "kcore-api-generation";
pub const META_DEPRECATED: &str = "kcore-deprecated";
pub const REASON_GENERATION_MISMATCH: &str = "API_GENERATION_MISMATCH";
pub const REASON_CLIENT_TOO_OLD: &str = "CLIENT_TOO_OLD";
pub const REASON_AGENT_AHEAD: &str = "AGENT_AHEAD";
pub const REASON_PEER_OUTSIDE_WINDOW: &str = "PEER_OUTSIDE_WINDOW";
pub const FEATURE_CORE: &str = "core";
pub const FEATURE_MAIL: &str = "mail";
pub const FEATURE_NIX_CONFIG: &str = "nix-config";
pub const FEATURE_HOST_FIREWALL: &str = "host-firewall";
pub const API_VERSION_V1: &str = "kcore.io/v1";
pub const API_VERSION_V1BETA1: &str = "kcore.io/v1beta1";

pub const EXEMPT_METHODS: &[&str] = &[
    "/grpc.health.v1.Health/Check",
    "/grpc.health.v1.Health/Watch",
    "/kcore.controller.Controller/GetApiInfo",
    "/kcore.controller.Controller/GetClusterVersion",
    "/kcore.node.NodeAdmin/GetApiInfo",
    "/kcore.network.v1.NetworkProvisioner/GetApiInfo",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnforcementMode {
    Warn,
    Reject,
}

impl EnforcementMode {
    pub const CURRENT: Self = Self::Warn;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProductVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl ProductVersion {
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        let bare = input.strip_prefix('v').unwrap_or(input);
        let digits: String = bare
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let parts: Vec<&str> = digits.split('.').collect();
        if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
            return Err(format!("{input} is not a product version like 0.9.1"));
        }
        Ok(Self {
            major: parts[0]
                .parse()
                .map_err(|_| format!("{input}: bad major"))?,
            minor: parts[1]
                .parse()
                .map_err(|_| format!("{input}: bad minor"))?,
            patch: parts[2]
                .parse()
                .map_err(|_| format!("{input}: bad patch"))?,
        })
    }

    pub fn minor_key(self) -> (u64, u64) {
        (self.major, self.minor)
    }

    pub fn min_peer(self) -> Self {
        Self {
            major: self.major,
            minor: self.minor.saturating_sub(2),
            patch: 0,
        }
    }

    pub fn format_short(self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl fmt::Display for ProductVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub fn in_window(server: ProductVersion, peer: ProductVersion) -> bool {
    if server.major != peer.major {
        return false;
    }
    let min_minor = server.minor.saturating_sub(2);
    peer.minor >= min_minor && peer.minor <= server.minor
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkewDecision {
    Ok,
    GenerationMismatch {
        server: i32,
        client: i32,
    },
    ClientTooOld {
        server: ProductVersion,
        client: ProductVersion,
        min: ProductVersion,
    },
    AgentAhead {
        server: ProductVersion,
        client: ProductVersion,
    },
    PeerOutsideWindow {
        server: ProductVersion,
        client: ProductVersion,
        min: ProductVersion,
        max: ProductVersion,
    },
}

impl SkewDecision {
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Ok => None,
            Self::GenerationMismatch { .. } => Some(REASON_GENERATION_MISMATCH),
            Self::ClientTooOld { .. } => Some(REASON_CLIENT_TOO_OLD),
            Self::AgentAhead { .. } => Some(REASON_AGENT_AHEAD),
            Self::PeerOutsideWindow { .. } => Some(REASON_PEER_OUTSIDE_WINDOW),
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Ok => String::new(),
            Self::GenerationMismatch { server, client } => {
                format!("API generation mismatch: server={server} client={client}")
            }
            Self::ClientTooOld {
                server,
                client,
                min,
            } => {
                format!("client {client} is older than server {server} min peer {min}")
            }
            Self::AgentAhead { server, client } => {
                format!("node-agent {client} is ahead of controller {server}")
            }
            Self::PeerOutsideWindow {
                server,
                client,
                min,
                max,
            } => format!(
                "peer {client} outside server {server} window [{min}, {}.{}.*]",
                max.major, max.minor
            ),
        }
    }
}

pub fn classify_skew(
    server: ProductVersion,
    server_generation: i32,
    client_name: &str,
    client_version: Option<ProductVersion>,
    client_generation: Option<i32>,
) -> SkewDecision {
    if let Some(gen) = client_generation {
        if gen != server_generation {
            return SkewDecision::GenerationMismatch {
                server: server_generation,
                client: gen,
            };
        }
    }
    let Some(client) = client_version else {
        return SkewDecision::ClientTooOld {
            server,
            client: ProductVersion::new(0, 0, 0),
            min: server.min_peer(),
        };
    };
    if client_name == "node-agent" && client.minor_key() > server.minor_key() {
        return SkewDecision::AgentAhead { server, client };
    }
    if !in_window(server, client) {
        if client.minor_key() < server.min_peer().minor_key() {
            return SkewDecision::ClientTooOld {
                server,
                client,
                min: server.min_peer(),
            };
        }
        return SkewDecision::PeerOutsideWindow {
            server,
            client,
            min: server.min_peer(),
            max: ProductVersion::new(server.major, server.minor, 0),
        };
    }
    SkewDecision::Ok
}

fn status_for(decision: &SkewDecision) -> Status {
    let reason = decision.reason().unwrap_or("UNKNOWN");
    let mut status = Status::failed_precondition(decision.message());
    let _ = status.metadata_mut().insert(
        MetadataKey::<Ascii>::from_static("kcore-error-reason"),
        MetadataValue::try_from(reason).unwrap_or_else(|_| MetadataValue::from_static("UNKNOWN")),
    );
    status
}

#[derive(Debug, Clone)]
pub struct ClientIdentity {
    pub name: String,
    pub version: ProductVersion,
    pub api_generation: i32,
}

impl ClientIdentity {
    pub fn new(name: impl Into<String>, version: ProductVersion) -> Self {
        Self {
            name: name.into(),
            version,
            api_generation: API_GENERATION,
        }
    }

    pub fn insert_into(&self, metadata: &mut MetadataMap) {
        let _ = metadata.insert(
            MetadataKey::<Ascii>::from_static(META_CLIENT_NAME),
            MetadataValue::try_from(self.name.as_str())
                .unwrap_or_else(|_| MetadataValue::from_static("unknown")),
        );
        let ver = self.version.to_string();
        if let Ok(v) = MetadataValue::try_from(ver.as_str()) {
            let _ = metadata.insert(MetadataKey::<Ascii>::from_static(META_CLIENT_VERSION), v);
        }
        let gen = self.api_generation.to_string();
        if let Ok(v) = MetadataValue::try_from(gen.as_str()) {
            let _ = metadata.insert(MetadataKey::<Ascii>::from_static(META_API_GENERATION), v);
        }
    }
}

#[derive(Clone)]
pub struct ClientMetadataInterceptor {
    identity: ClientIdentity,
}

impl ClientMetadataInterceptor {
    pub fn new(identity: ClientIdentity) -> Self {
        Self { identity }
    }
}

impl tonic::service::Interceptor for ClientMetadataInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        self.identity.insert_into(request.metadata_mut());
        Ok(request)
    }
}

#[derive(Clone)]
pub struct VersionInterceptor {
    server_version: ProductVersion,
    server_generation: i32,
    mode: EnforcementMode,
}

impl VersionInterceptor {
    pub fn new(server_version: ProductVersion, mode: EnforcementMode) -> Self {
        Self {
            server_version,
            server_generation: API_GENERATION,
            mode,
        }
    }

    #[allow(clippy::result_large_err)]
    pub fn check_request<T>(&self, request: &Request<T>, method: &str) -> Result<(), Status> {
        if is_exempt(method) {
            return Ok(());
        }
        let decision = self.evaluate(request, method);
        if decision == SkewDecision::Ok {
            return Ok(());
        }
        match self.mode {
            EnforcementMode::Warn => Ok(()),
            EnforcementMode::Reject => Err(status_for(&decision)),
        }
    }

    pub fn evaluate<T>(&self, request: &Request<T>, method: &str) -> SkewDecision {
        if is_exempt(method) {
            return SkewDecision::Ok;
        }
        let meta = request.metadata();
        let client_name = meta
            .get(META_CLIENT_NAME)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let client_version = meta
            .get(META_CLIENT_VERSION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| ProductVersion::parse(s).ok());
        let client_generation = meta
            .get(META_API_GENERATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i32>().ok());
        classify_skew(
            self.server_version,
            self.server_generation,
            client_name,
            client_version,
            client_generation,
        )
    }
}

impl tonic::service::Interceptor for VersionInterceptor {
    fn call(&mut self, request: Request<()>) -> Result<Request<()>, Status> {
        let decision = self.evaluate(&request, "");
        if decision == SkewDecision::Ok {
            return Ok(request);
        }
        let has_meta = request.metadata().get(META_CLIENT_VERSION).is_some()
            || request.metadata().get(META_API_GENERATION).is_some();
        if !has_meta {
            return Ok(request);
        }
        match self.mode {
            EnforcementMode::Warn => Ok(request),
            EnforcementMode::Reject => Err(status_for(&decision)),
        }
    }
}

pub fn is_exempt(method: &str) -> bool {
    if method.is_empty() {
        return false;
    }
    EXEMPT_METHODS.contains(&method)
        || method.ends_with("/GetApiInfo")
        || method.ends_with("/GetClusterVersion")
        || method.contains("grpc.health.v1.Health")
}

pub fn deprecated_trailer(symbol: &str, removed_in: Option<&str>, permanent: bool) -> String {
    if permanent {
        format!("{symbol} permanent=true")
    } else {
        format!(
            "{symbol} removed-in={}",
            removed_in.unwrap_or("unspecified")
        )
    }
}

static DEPRECATION_WARNED: AtomicBool = AtomicBool::new(false);

pub fn take_deprecation_warning() -> bool {
    !DEPRECATION_WARNED.swap(true, Ordering::Relaxed)
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct DeprecationItem {
    pub symbol: String,
    pub kind: String,
    pub since: String,
    #[serde(default)]
    pub replacement: String,
    #[serde(default)]
    pub removed_in: Option<String>,
    #[serde(default)]
    pub permanent: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct DeprecationFile {
    #[serde(default)]
    item: Vec<DeprecationItem>,
}

pub fn parse_deprecations_toml(text: &str) -> Result<Vec<DeprecationItem>, String> {
    let file: DeprecationFile =
        toml::from_str(text).map_err(|e| format!("deprecations.toml: {e}"))?;
    for item in &file.item {
        if !item.permanent && item.removed_in.is_none() {
            return Err(format!(
                "{}: need removed_in or permanent = true",
                item.symbol
            ));
        }
        if item.permanent && item.removed_in.is_some() {
            return Err(format!(
                "{}: permanent items must not set removed_in",
                item.symbol
            ));
        }
    }
    Ok(file.item)
}

pub fn overdue_removals(
    items: &[DeprecationItem],
    current: ProductVersion,
) -> Vec<&DeprecationItem> {
    items
        .iter()
        .filter(|item| {
            if item.permanent {
                return false;
            }
            let Some(ref removed) = item.removed_in else {
                return false;
            };
            ProductVersion::parse(removed)
                .map(|r| r <= current)
                .unwrap_or(false)
        })
        .collect()
}

pub fn removed_in_too_soon(item: &DeprecationItem) -> Result<(), String> {
    if item.permanent {
        return Ok(());
    }
    let since = ProductVersion::parse(&item.since)?;
    let removed = ProductVersion::parse(item.removed_in.as_deref().unwrap_or(""))?;
    if removed.major != since.major {
        return Ok(());
    }
    if removed.minor < since.minor.saturating_add(2) {
        return Err(format!(
            "{}: removed_in {} must be at least two minors after since {}",
            item.symbol, removed, since
        ));
    }
    Ok(())
}

pub fn parse_feature_annotation(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let rest = line.strip_prefix("//")?.trim();
    if !rest.starts_with("feature:") {
        return None;
    }
    let rest = rest.trim_start_matches("feature:").trim();
    let mut parts = rest.split_whitespace();
    let id = parts.next()?.to_string();
    let since_key = parts.next()?;
    if let Some(s) = since_key.strip_prefix("since:") {
        if !s.is_empty() {
            return Some((id, s.to_string()));
        }
        return Some((id, parts.next()?.to_string()));
    }
    if since_key == "since" {
        return Some((id, parts.next()?.to_string()));
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiVersionCheck {
    Ok {
        version: String,
        warned_missing: bool,
    },
    Unknown {
        version: String,
    },
}

pub fn check_manifest_api_version(api_version: Option<&str>) -> ApiVersionCheck {
    match api_version.map(str::trim).filter(|s| !s.is_empty()) {
        None => ApiVersionCheck::Ok {
            version: API_VERSION_V1.to_string(),
            warned_missing: true,
        },
        Some(v) if v == API_VERSION_V1 || v == API_VERSION_V1BETA1 => ApiVersionCheck::Ok {
            version: v.to_string(),
            warned_missing: false,
        },
        Some(v) => ApiVersionCheck::Unknown {
            version: v.to_string(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicationApiMeta {
    pub api_generation: i32,
    pub features: Vec<String>,
}

impl Default for ReplicationApiMeta {
    fn default() -> Self {
        Self {
            api_generation: API_GENERATION,
            features: vec![FEATURE_CORE.to_string()],
        }
    }
}

pub fn check_replication_features(
    peer_features: &[String],
    required: &[String],
) -> Result<(), String> {
    for feat in required {
        if !peer_features.contains(feat) {
            return Err(format!("peer does not advertise feature {feat}"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ApiInfoBuilder {
    pub product_version: ProductVersion,
    pub features: Vec<(String, String, String)>,
    pub deprecations: Vec<DeprecationItem>,
    pub kinds: Vec<(String, Vec<String>)>,
}

impl ApiInfoBuilder {
    pub fn new(product_version: ProductVersion) -> Self {
        Self {
            product_version,
            features: vec![(
                FEATURE_CORE.to_string(),
                "0.0.0".to_string(),
                "stable".to_string(),
            )],
            deprecations: Vec::new(),
            kinds: Vec::new(),
        }
    }

    pub fn with_deprecations(mut self, items: Vec<DeprecationItem>) -> Self {
        self.deprecations = items;
        self
    }

    pub fn with_kinds(mut self, kinds: Vec<(String, Vec<String>)>) -> Self {
        self.kinds = kinds;
        self
    }

    pub fn min_peer_version(&self) -> String {
        self.product_version.min_peer().format_short()
    }

    pub fn max_peer_version(&self) -> String {
        format!(
            "{}.{}.x",
            self.product_version.major, self.product_version.minor
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_semver_with_and_without_v() {
        assert_eq!(
            ProductVersion::parse("0.9.1").unwrap(),
            ProductVersion::new(0, 9, 1)
        );
        assert_eq!(
            ProductVersion::parse("v0.9.1").unwrap(),
            ProductVersion::new(0, 9, 1)
        );
    }

    #[test]
    fn window_is_n_minus_two() {
        let server = ProductVersion::new(0, 9, 1);
        assert!(in_window(server, ProductVersion::new(0, 9, 0)));
        assert!(in_window(server, ProductVersion::new(0, 7, 0)));
        assert!(!in_window(server, ProductVersion::new(0, 6, 9)));
        assert!(!in_window(server, ProductVersion::new(0, 10, 0)));
    }

    #[test]
    fn agent_ahead_is_detected() {
        let d = classify_skew(
            ProductVersion::new(0, 9, 1),
            API_GENERATION,
            "node-agent",
            Some(ProductVersion::new(0, 10, 0)),
            Some(API_GENERATION),
        );
        assert_eq!(d.reason(), Some(REASON_AGENT_AHEAD));
    }

    #[test]
    fn generation_mismatch() {
        let d = classify_skew(
            ProductVersion::new(0, 9, 1),
            1,
            "kctl",
            Some(ProductVersion::new(0, 9, 1)),
            Some(2),
        );
        assert_eq!(d.reason(), Some(REASON_GENERATION_MISMATCH));
    }

    #[test]
    fn client_too_old() {
        let d = classify_skew(
            ProductVersion::new(0, 9, 1),
            1,
            "kctl",
            Some(ProductVersion::new(0, 6, 0)),
            Some(1),
        );
        assert_eq!(d.reason(), Some(REASON_CLIENT_TOO_OLD));
    }

    #[test]
    fn permanent_vs_timed_deprecations() {
        let text = r#"
[[item]]
symbol = "kctl start"
kind = "cli"
since = "0.1.0"
replacement = "kctl set"
permanent = true

[[item]]
symbol = "old.rpc"
kind = "rpc"
since = "0.8.0"
replacement = "new.rpc"
removed_in = "0.11.0"
"#;
        let items = parse_deprecations_toml(text).unwrap();
        assert_eq!(items.len(), 2);
        assert!(removed_in_too_soon(&items[1]).is_ok());
    }

    #[test]
    fn feature_annotation_parser() {
        assert_eq!(
            parse_feature_annotation("// feature: clickhouse since: 0.9.0"),
            Some(("clickhouse".into(), "0.9.0".into()))
        );
    }

    #[test]
    fn manifest_api_version_rules() {
        assert!(matches!(
            check_manifest_api_version(None),
            ApiVersionCheck::Ok {
                warned_missing: true,
                ..
            }
        ));
        assert!(matches!(
            check_manifest_api_version(Some("kcore.io/v1alpha1")),
            ApiVersionCheck::Unknown { .. }
        ));
    }

    #[test]
    fn replication_feature_check() {
        assert!(check_replication_features(&["core".into()], &["core".into()]).is_ok());
        assert!(check_replication_features(&["core".into()], &["ceph".into()]).is_err());
    }

    #[test]
    fn warn_mode_does_not_reject() {
        let interceptor =
            VersionInterceptor::new(ProductVersion::new(0, 9, 1), EnforcementMode::Warn);
        let mut req = Request::new(());
        ClientIdentity::new("kctl", ProductVersion::new(0, 6, 0)).insert_into(req.metadata_mut());
        assert!(interceptor
            .check_request(&req, "/kcore.controller.Controller/CreateVm")
            .is_ok());
    }

    #[test]
    fn reject_mode_rejects_old_client() {
        let interceptor =
            VersionInterceptor::new(ProductVersion::new(0, 9, 1), EnforcementMode::Reject);
        let mut req = Request::new(());
        ClientIdentity::new("kctl", ProductVersion::new(0, 6, 0)).insert_into(req.metadata_mut());
        let err = interceptor
            .check_request(&req, "/kcore.controller.Controller/CreateVm")
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    }

    #[test]
    fn exempt_methods_pass_reject_mode() {
        let interceptor =
            VersionInterceptor::new(ProductVersion::new(0, 9, 1), EnforcementMode::Reject);
        let mut req = Request::new(());
        ClientIdentity::new("kctl", ProductVersion::new(0, 6, 0)).insert_into(req.metadata_mut());
        assert!(interceptor
            .check_request(&req, "/kcore.controller.Controller/GetApiInfo")
            .is_ok());
    }
}
