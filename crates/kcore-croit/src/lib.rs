use reqwest::{Method, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid croit API URL: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("failed to build croit HTTP client: {0}")]
    Client(#[source] reqwest::Error),
    #[error("croit request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("croit API returned {status}: {body}")]
    Api { status: StatusCode, body: String },
    #[error("croit keyring response did not contain fileContents")]
    MissingKeyring,
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug)]
pub struct Client {
    base_url: Url,
    token: String,
    http: reqwest::Client,
}

impl Client {
    /// Builds a client suitable for lab installations, where croit commonly
    /// uses a self-signed certificate. Call `with_insecure_tls(false)` for a
    /// certificate-chain-validated client.
    pub fn new(base_url: impl AsRef<str>, token: impl Into<String>) -> Result<Self> {
        Self::build(base_url.as_ref(), token.into(), true)
    }

    pub fn with_insecure_tls(mut self, insecure: bool) -> Result<Self> {
        self.http = http_client(insecure)?;
        Ok(self)
    }

    fn build(base_url: &str, token: String, insecure: bool) -> Result<Self> {
        let mut base_url = Url::parse(base_url)?;
        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }
        Ok(Self {
            base_url,
            token,
            http: http_client(insecure)?,
        })
    }

    pub async fn token_info(&self) -> Result<TokenInfo> {
        self.json(Method::GET, "auth/token-info", Option::<&()>::None)
            .await
    }

    pub async fn cluster_status(&self) -> Result<ClusterStatus> {
        self.json(Method::GET, "cluster/status", Option::<&()>::None)
            .await
    }

    pub async fn list_pools(&self) -> Result<Vec<Pool>> {
        let response: PoolList = self.json(Method::GET, "pools", Option::<&()>::None).await?;
        Ok(match response {
            PoolList::Raw(pools) => pools,
            PoolList::Paginated { data } => data,
        })
    }

    pub async fn license(&self) -> Result<LicenseInfo> {
        self.json(Method::GET, "license", Option::<&()>::None).await
    }

    pub async fn create_pool(
        &self,
        name: impl Into<String>,
        options: CreatePoolOptions,
    ) -> Result<ManagedTask> {
        let request = CreatePoolRequest {
            name: name.into(),
            application: options.application,
            size: options.size,
            min_size: options.min_size,
            pg_num: options.pg_num,
        };
        self.json(Method::POST, "pools", Some(&request)).await
    }

    pub async fn create_key(
        &self,
        user: impl Into<String>,
        comment: impl Into<String>,
        rbd_pool: impl Into<String>,
        read_write: bool,
    ) -> Result<()> {
        let request = CreateKeyRequest {
            user: user.into(),
            comment: comment.into(),
            permissions: RbdCephPermissions {
                kind: "RbdCephPermissions",
                pools: vec![PoolPermission {
                    pool: rbd_pool.into(),
                    permissions: if read_write {
                        PoolPermissionType::ReadWrite
                    } else {
                        PoolPermissionType::Read
                    },
                }],
            },
        };
        self.empty(Method::POST, "keys", &request).await
    }

    pub async fn download_keyring(&self, user: &str) -> Result<String> {
        let mut url = self.base_url.clone();
        {
            let mut segments = url.path_segments_mut().map_err(|_| {
                Error::InvalidUrl(url::ParseError::RelativeUrlWithCannotBeABaseBase)
            })?;
            segments.pop_if_empty();
            segments.extend(["keys", user, "download"]);
        }
        let downloadable: DownloadableObject = self.json_url(Method::GET, url, None::<&()>).await?;
        downloadable.file_contents.ok_or(Error::MissingKeyring)
    }

    pub async fn direct_boot(
        &self,
        mac: impl Into<String>,
        ip: impl Into<String>,
        arch: impl Into<String>,
    ) -> Result<DirectBootResponse> {
        self.json(
            Method::POST,
            "servers/direct-boot",
            Some(&DirectBootRequest {
                mac: mac.into(),
                ip: ip.into(),
                arch: arch.into(),
            }),
        )
        .await
    }

    async fn json<T, B>(&self, method: Method, path: &str, body: Option<&B>) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize + ?Sized,
    {
        self.json_url(method, self.base_url.join(path)?, body).await
    }

    async fn json_url<T, B>(&self, method: Method, url: Url, body: Option<&B>) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize + ?Sized,
    {
        let response = self.request(method, url, body).send().await?;
        let response = checked(response).await?;
        response.json().await.map_err(Error::Request)
    }

    async fn empty<B>(&self, method: Method, path: &str, body: &B) -> Result<()>
    where
        B: Serialize + ?Sized,
    {
        let response = self
            .request(method, self.base_url.join(path)?, Some(body))
            .send()
            .await?;
        checked(response).await?;
        Ok(())
    }

    fn request<B>(&self, method: Method, url: Url, body: Option<&B>) -> reqwest::RequestBuilder
    where
        B: Serialize + ?Sized,
    {
        let request = self.http.request(method, url).bearer_auth(&self.token);
        match body {
            Some(body) => request.json(body),
            None => request,
        }
    }
}

fn http_client(insecure: bool) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .danger_accept_invalid_certs(insecure)
        .build()
        .map_err(Error::Client)
}

async fn checked(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response
        .text()
        .await
        .unwrap_or_else(|e| format!("could not read error body: {e}"));
    Err(Error::Api { status, body })
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    Viewer,
    Securefolder,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenInfo {
    pub username: String,
    pub roles: Vec<Role>,
    #[serde(default)]
    pub expiry: Option<String>,
    #[serde(default)]
    pub demo: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum Health {
    #[serde(rename = "HEALTH_OK")]
    Ok,
    #[serde(rename = "HEALTH_WARN")]
    Warn,
    #[serde(rename = "HEALTH_ERR")]
    Error,
    #[serde(other)]
    Unknown,
}

impl Health {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "HEALTH_OK",
            Self::Warn => "HEALTH_WARN",
            Self::Error => "HEALTH_ERR",
            Self::Unknown => "HEALTH_UNKNOWN",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClusterStatus {
    pub timestamp: String,
    #[serde(default)]
    pub ceph_status: Option<CephStatus>,
    #[serde(default)]
    pub health_details: Option<CephStatusHealth>,
    #[serde(default)]
    pub license_active: bool,
    #[serde(default)]
    pub license_valid_until: f64,
}

impl ClusterStatus {
    pub fn health(&self) -> Health {
        self.ceph_status
            .as_ref()
            .map(|s| s.health.status)
            .or_else(|| self.health_details.as_ref().map(|h| h.status))
            .unwrap_or(Health::Unknown)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CephStatus {
    pub fsid: String,
    pub health: CephStatusHealth,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct CephStatusHealth {
    pub status: Health,
    #[serde(default)]
    pub checks: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Pool {
    pub name: String,
    #[serde(default)]
    pub pool_id: i32,
    #[serde(default)]
    pub application: Option<String>,
    #[serde(default)]
    pub size: i32,
    #[serde(default)]
    pub min_size: i32,
    #[serde(default)]
    pub pg_num: i32,
    #[serde(default)]
    pub erasure_coding: bool,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PoolList {
    Raw(Vec<Pool>),
    Paginated { data: Vec<Pool> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatePoolOptions {
    pub application: String,
    pub size: Option<i32>,
    pub min_size: Option<i32>,
    pub pg_num: Option<i32>,
}

impl Default for CreatePoolOptions {
    fn default() -> Self {
        Self {
            application: "rbd".into(),
            size: Some(3),
            min_size: Some(2),
            pg_num: None,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreatePoolRequest {
    name: String,
    application: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_size: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pg_num: Option<i32>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ManagedTask {
    pub id: i32,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub status_code: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub state: String,
}

#[derive(Serialize)]
struct CreateKeyRequest {
    user: String,
    comment: String,
    permissions: RbdCephPermissions,
}

#[derive(Serialize)]
struct RbdCephPermissions {
    #[serde(rename = "type")]
    kind: &'static str,
    pools: Vec<PoolPermission>,
}

#[derive(Serialize)]
struct PoolPermission {
    pool: String,
    permissions: PoolPermissionType,
}

#[derive(Serialize)]
enum PoolPermissionType {
    #[serde(rename = "READ")]
    Read,
    #[serde(rename = "READ_WRITE")]
    ReadWrite,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadableObject {
    file_contents: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LicenseInfo {
    pub active: bool,
    pub registered: bool,
    pub message: String,
    pub license: License,
    #[serde(default)]
    pub usage_formatted: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct License {
    pub croit_id: String,
    pub license_id: String,
    pub valid_until: String,
    pub next_refresh: String,
    pub registered: bool,
    #[serde(default)]
    pub fsid: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DirectBootRequest {
    mac: String,
    ip: String,
    arch: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirectBootResponse {
    pub server_id: i32,
    pub image_id: String,
    pub kernel_url: String,
    pub initrd_url: String,
    pub commandline: String,
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};

    use super::*;

    type Bodies = Arc<Mutex<Vec<Value>>>;

    fn check_auth(headers: &HeaderMap) {
        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer secret")
        );
    }

    async fn spawn(router: Router) -> Client {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Client::new(format!("http://{address}/api"), "secret").unwrap()
    }

    #[tokio::test]
    async fn reads_token_status_pools_and_license() {
        let router = Router::new()
            .route(
                "/api/auth/token-info",
                get(|headers: HeaderMap| async move {
                    check_auth(&headers);
                    Json(json!({"username":"robot","roles":["admin"],"expiry":null}))
                }),
            )
            .route(
                "/api/cluster/status",
                get(|| async {
                    Json(json!({
                        "timestamp":"2026-12-04T20:00:00Z",
                        "cephStatus":{"fsid":"abc","health":{"status":"HEALTH_OK","checks":{}}},
                        "licenseActive":true,
                        "licenseValidUntil":42.0
                    }))
                }),
            )
            .route(
                "/api/pools",
                get(|| async {
                    Json(json!([{
                        "name":"kcore-vms","poolId":7,"application":"rbd",
                        "size":3,"minSize":2,"pgNum":32,"erasureCoding":false
                    }]))
                }),
            )
            .route(
                "/api/license",
                get(|| async {
                    Json(json!({
                        "active":true,"registered":true,"message":"valid",
                        "license":{
                            "croitId":"c1","licenseId":"l1",
                            "validUntil":"2027-01-01T00:00:00Z",
                            "nextRefresh":"2026-12-05T00:00:00Z","registered":true
                        }
                    }))
                }),
            );
        let client = spawn(router).await;

        assert_eq!(client.token_info().await.unwrap().roles, vec![Role::Admin]);
        assert_eq!(client.cluster_status().await.unwrap().health(), Health::Ok);
        assert_eq!(client.list_pools().await.unwrap()[0].name, "kcore-vms");
        assert!(client.license().await.unwrap().active);
    }

    #[tokio::test]
    async fn writes_pool_and_rbd_key_then_downloads_keyring() {
        async fn pool(
            State(bodies): State<Bodies>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            check_auth(&headers);
            bodies.lock().unwrap().push(body);
            Json(json!({"id":9,"done":false,"statusCode":-1,"name":"create","state":"RUNNING"}))
        }
        async fn key(State(bodies): State<Bodies>, Json(body): Json<Value>) -> StatusCode {
            bodies.lock().unwrap().push(body);
            StatusCode::NO_CONTENT
        }
        async fn download(Path(user): Path<String>) -> Json<Value> {
            assert_eq!(user, "client.admin");
            Json(json!({
                "fileName":"ceph.client.admin.keyring","url":"/download/1",
                "fileContents":"[client.admin]\nkey = AQB==\n"
            }))
        }

        let bodies = Bodies::default();
        let router = Router::new()
            .route("/api/pools", post(pool))
            .route("/api/keys", post(key))
            .route("/api/keys/{user}/download", get(download))
            .with_state(bodies.clone());
        let client = spawn(router).await;

        let task = client
            .create_pool("kcore-vms", CreatePoolOptions::default())
            .await
            .unwrap();
        assert_eq!(task.id, 9);
        client
            .create_key("client.admin", "kcore", "kcore-vms", true)
            .await
            .unwrap();
        assert!(client
            .download_keyring("client.admin")
            .await
            .unwrap()
            .contains("AQB=="));
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies[0]["application"], "rbd");
        assert_eq!(
            bodies[1]["permissions"],
            json!({
                "type":"RbdCephPermissions",
                "pools":[{"pool":"kcore-vms","permissions":"READ_WRITE"}]
            })
        );
    }

    #[tokio::test]
    async fn direct_boot_serializes_request() {
        async fn boot(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
            check_auth(&headers);
            assert_eq!(body["arch"], "x86_64");
            Json(json!({
                "serverId":4,"imageId":"image-1","kernelUrl":"https://boot/kernel",
                "initrdUrl":"https://boot/initrd","commandline":"console=ttyS0"
            }))
        }
        let client = spawn(Router::new().route("/api/servers/direct-boot", post(boot))).await;

        let response = client
            .direct_boot("00:11:22:33:44:55", "10.0.0.2", "x86_64")
            .await
            .unwrap();
        assert_eq!(response.server_id, 4);
    }

    #[tokio::test]
    async fn reports_api_errors() {
        let client = spawn(Router::new().route(
            "/api/license",
            get(|| async { (StatusCode::UNAUTHORIZED, "bad token") }),
        ))
        .await;
        let error = client.license().await.unwrap_err();
        assert!(error.to_string().contains("401") && error.to_string().contains("bad token"));
    }
}
