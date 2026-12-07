//! Client-side feature gate against GetApiInfo.

use anyhow::{bail, Result};
use kcore_api::{check_replication_features, FEATURE_CORE};

use crate::client;
use crate::config::ConnectionInfo;

/// Refuse locally when the controller does not advertise a required feature.
pub async fn require_features(info: &ConnectionInfo, required: &[&str]) -> Result<()> {
    let mut client = client::controller_client(info).await?;
    let resp = client
        .get_api_info(crate::api_proto::GetApiInfoRequest {})
        .await?
        .into_inner();
    let advertised: Vec<String> = resp.features.into_iter().map(|f| f.id).collect();
    let mut needed: Vec<String> = required.iter().map(|s| (*s).to_string()).collect();
    if needed.is_empty() {
        needed.push(FEATURE_CORE.to_string());
    }
    if let Err(e) = check_replication_features(&advertised, &needed) {
        bail!("{e}. Upgrade the controller, or remove the field that needs that feature.");
    }
    Ok(())
}
