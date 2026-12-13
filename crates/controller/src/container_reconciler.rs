//! Native container spec storage, cluster secrets key encryption, and the
//! background container reconciler.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use aws_lc_rs::digest::{digest, SHA256};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tracing::{debug, warn};

use crate::controller_proto;
use crate::db::{Database, WorkloadRow};
use crate::node_client::NodeClients;
use crate::node_proto;

pub const DEFAULT_SECRETS_KEY_PATH: &str = "/etc/kcore/secrets.key";
const KEY_LEN: usize = 32;
/// Version 2 binds every ciphertext to its credential identity through AES-GCM
/// associated data. Version 1 (no AAD) was never released and is rejected.
const CIPHER_VERSION: u8 = 2;
const AUDIT_ACTOR: &str = "container-reconciler";
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
const BACKOFF_BASE: Duration = Duration::from_secs(5);
const BACKOFF_CAP: Duration = Duration::from_secs(300);

type ContainerRpc =
    node_proto::node_container_client::NodeContainerClient<crate::node_client::NodeChannel>;

/// Serializes every container mutation issued by this controller, whether from
/// an API request or from the reconciler. Two creates of the same name can no
/// longer both reach a node, and a reconcile step cannot interleave with a
/// user's update of the same container.
pub fn container_ops_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Cluster-wide AES-256-GCM key used to encrypt registry credentials in SQLite
/// so ciphertext replicates safely across HA controllers.
///
/// The key is never generated here. Every controller must hold the same key,
/// so a missing key is an error: `kctl create cluster` creates it, and
/// `kctl cluster distribute-secrets-key` installs it on existing controllers.
#[derive(Debug, Clone)]
pub struct SecretsKeyStore {
    path: PathBuf,
}

impl Default for SecretsKeyStore {
    fn default() -> Self {
        let path = std::env::var("KCORE_SECRETS_KEY_PATH")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SECRETS_KEY_PATH));
        Self { path }
    }
}

impl SecretsKeyStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the cluster key. Fails closed when the file is missing or malformed.
    pub fn load(&self) -> Result<[u8; KEY_LEN], String> {
        if !self.path.is_file() {
            return Err(format!(
                "cluster secrets key is missing at {}; registry credentials are unavailable on \
                 this controller until the cluster key is installed (kctl cluster distribute-secrets-key)",
                self.path.display()
            ));
        }
        let raw = std::fs::read(&self.path)
            .map_err(|e| format!("reading secrets key {}: {e}", self.path.display()))?;
        if raw.len() == KEY_LEN {
            let mut key = [0u8; KEY_LEN];
            key.copy_from_slice(&raw);
            return Ok(key);
        }
        // Also accept hex-encoded 64-char key files, which is what kctl writes.
        let text = String::from_utf8_lossy(&raw).trim().to_string();
        if text.len() == KEY_LEN * 2 {
            if let Ok(decoded) = decode_hex(&text) {
                if decoded.len() == KEY_LEN {
                    let mut key = [0u8; KEY_LEN];
                    key.copy_from_slice(&decoded);
                    return Ok(key);
                }
            }
        }
        Err(format!(
            "secrets key at {} must be 32 raw bytes or 64 hex chars",
            self.path.display()
        ))
    }

    /// Install a freshly generated key file (0600). Refuses to overwrite an
    /// existing key, because replacing it would make stored ciphertext
    /// undecryptable.
    pub fn install_new(&self) -> Result<(), String> {
        if self.path.exists() {
            return Err(format!(
                "secrets key already exists at {}; refusing to overwrite",
                self.path.display()
            ));
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating secrets key dir {}: {e}", parent.display()))?;
        }
        let mut key = [0u8; KEY_LEN];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| "generating random secrets key".to_string())?;
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(&self.path, format!("{hex}\n"))
            .map_err(|e| format!("writing secrets key {}: {e}", self.path.display()))?;
        let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }

    /// Encrypt a registry password. The credential's name, server and username
    /// are bound as AES-GCM associated data.
    pub fn encrypt_registry_secret(
        &self,
        name: &str,
        server: &str,
        username: &str,
        plaintext: &str,
    ) -> Result<String, String> {
        let key = self.load()?;
        seal(
            &key,
            plaintext.as_bytes(),
            &registry_aad(name, server, username),
        )
    }

    /// Decrypt a registry password. Fails if the ciphertext was moved to a
    /// different credential identity, not only if the key is wrong.
    pub fn decrypt_registry_secret(
        &self,
        name: &str,
        server: &str,
        username: &str,
        encoded: &str,
    ) -> Result<String, String> {
        let key = self.load()?;
        open(&key, encoded, &registry_aad(name, server, username))
    }

    /// Encrypt a NixConfig secret file. Bound to the config name and basename.
    pub fn encrypt_nix_config_secret(
        &self,
        config: &str,
        file_name: &str,
        plaintext: &[u8],
    ) -> Result<String, String> {
        let key = self.load()?;
        seal(&key, plaintext, &nix_config_aad(config, file_name))
    }

    /// Decrypt a NixConfig secret file.
    pub fn decrypt_nix_config_secret(
        &self,
        config: &str,
        file_name: &str,
        encoded: &str,
    ) -> Result<Vec<u8>, String> {
        let key = self.load()?;
        open_bytes(&key, encoded, &nix_config_aad(config, file_name))
    }
}

fn registry_aad(name: &str, server: &str, username: &str) -> Vec<u8> {
    format!("kcore-registry-credential\0v{CIPHER_VERSION}\0{name}\0{server}\0{username}")
        .into_bytes()
}

fn nix_config_aad(config: &str, file_name: &str) -> Vec<u8> {
    format!("kcore-nix-config-secret\0v{CIPHER_VERSION}\0{config}\0{file_name}").into_bytes()
}

fn seal(key_bytes: &[u8; KEY_LEN], plaintext: &[u8], aad: &[u8]) -> Result<String, String> {
    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| "invalid AES-256-GCM key".to_string())?;
    let key = LessSafeKey::new(unbound);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| "generating nonce".to_string())?;
    let mut in_out = plaintext.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad),
        &mut in_out,
    )
    .map_err(|_| "encrypting secret".to_string())?;
    let mut out = Vec::with_capacity(1 + NONCE_LEN + in_out.len());
    out.push(CIPHER_VERSION);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&in_out);
    Ok(B64.encode(out))
}

fn open(key_bytes: &[u8; KEY_LEN], encoded: &str, aad: &[u8]) -> Result<String, String> {
    let raw = B64
        .decode(encoded.trim())
        .map_err(|e| format!("decoding secret ciphertext: {e}"))?;
    if raw.len() < 1 + NONCE_LEN + 16 || raw[0] != CIPHER_VERSION {
        return Err("invalid secret ciphertext format".to_string());
    }
    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| "invalid AES-256-GCM key".to_string())?;
    let key = LessSafeKey::new(unbound);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&raw[1..1 + NONCE_LEN]);
    let mut in_out = raw[1 + NONCE_LEN..].to_vec();
    let pt = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad),
            &mut in_out,
        )
        .map_err(|_| {
            "decrypting secret (wrong cluster secrets key, or ciphertext bound to another credential)"
                .to_string()
        })?;
    String::from_utf8(pt.to_vec()).map_err(|e| format!("secret is not valid UTF-8: {e}"))
}

fn open_bytes(key_bytes: &[u8; KEY_LEN], encoded: &str, aad: &[u8]) -> Result<Vec<u8>, String> {
    let raw = B64
        .decode(encoded.trim())
        .map_err(|e| format!("decoding secret ciphertext: {e}"))?;
    if raw.len() < 1 + NONCE_LEN + 16 || raw[0] != CIPHER_VERSION {
        return Err("invalid secret ciphertext format".to_string());
    }
    let unbound = UnboundKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| "invalid AES-256-GCM key".to_string())?;
    let key = LessSafeKey::new(unbound);
    let mut nonce_bytes = [0u8; NONCE_LEN];
    nonce_bytes.copy_from_slice(&raw[1..1 + NONCE_LEN]);
    let mut in_out = raw[1 + NONCE_LEN..].to_vec();
    let pt = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad),
            &mut in_out,
        )
        .map_err(|_| {
            "decrypting secret (wrong cluster secrets key, or ciphertext bound to another config)"
                .to_string()
        })?;
    Ok(pt.to_vec())
}

fn decode_hex(s: &str) -> Result<Vec<u8>, ()> {
    if !s.len().is_multiple_of(2) {
        return Err(());
    }
    // Length is even, so every chunk is a full pair.
    s.as_bytes()
        .chunks(2)
        .map(|pair| {
            let hi = (pair[0] as char).to_digit(16).ok_or(())?;
            let lo = (pair[1] as char).to_digit(16).ok_or(())?;
            Ok(((hi << 4) | lo) as u8)
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredVolumeMount {
    pub name: String,
    pub mount_path: String,
    pub size_bytes: i64,
    pub backend: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredContainerSpec {
    pub name: String,
    pub image: String,
    pub network: String,
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub ports: Vec<String>,
    pub storage_backend: String,
    pub storage_size_bytes: i64,
    pub mount_target: String,
    pub restart_policy: String,
    pub max_retries: u32,
    pub volumes: Vec<StoredVolumeMount>,
    pub cpus: f64,
    pub memory_bytes: i64,
    pub labels: BTreeMap<String, String>,
    pub registry_credential: String,
}

impl StoredContainerSpec {
    pub fn from_proto(spec: &controller_proto::ContainerSpec) -> Self {
        Self {
            name: spec.name.trim().to_string(),
            image: spec.image.trim().to_string(),
            network: spec.network.trim().to_string(),
            command: spec.command.clone(),
            env: spec
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            ports: spec.ports.clone(),
            storage_backend: spec.storage_backend.trim().to_string(),
            storage_size_bytes: spec.storage_size_bytes,
            mount_target: spec.mount_target.trim().to_string(),
            restart_policy: if spec.restart_policy.trim().is_empty() {
                "always".to_string()
            } else {
                spec.restart_policy.trim().to_string()
            },
            max_retries: spec.max_retries,
            volumes: spec
                .volumes
                .iter()
                .map(|v| StoredVolumeMount {
                    name: v.name.trim().to_string(),
                    mount_path: v.mount_path.trim().to_string(),
                    size_bytes: v.size_bytes,
                    backend: if v.backend.trim().is_empty() {
                        "filesystem".to_string()
                    } else {
                        v.backend.trim().to_string()
                    },
                })
                .collect(),
            cpus: spec.cpus,
            memory_bytes: spec.memory_bytes,
            labels: spec
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            registry_credential: spec.registry_credential.trim().to_string(),
        }
    }

    pub fn to_proto(&self, desired_state: i32) -> controller_proto::ContainerSpec {
        controller_proto::ContainerSpec {
            name: self.name.clone(),
            image: self.image.clone(),
            network: self.network.clone(),
            command: self.command.clone(),
            env: self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            ports: self.ports.clone(),
            storage_backend: self.storage_backend.clone(),
            storage_size_bytes: self.storage_size_bytes,
            mount_target: self.mount_target.clone(),
            desired_state,
            restart_policy: self.restart_policy.clone(),
            max_retries: self.max_retries,
            volumes: self
                .volumes
                .iter()
                .map(|v| controller_proto::ContainerVolumeMount {
                    name: v.name.clone(),
                    mount_path: v.mount_path.clone(),
                    size_bytes: v.size_bytes,
                    backend: v.backend.clone(),
                })
                .collect(),
            cpus: self.cpus,
            memory_bytes: self.memory_bytes,
            labels: self
                .labels
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            registry_credential: self.registry_credential.clone(),
        }
    }

    pub fn compute_hash(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let d = digest(&SHA256, json.as_bytes());
        let mut hex = String::with_capacity(64);
        for b in d.as_ref() {
            hex.push_str(&format!("{b:02x}"));
        }
        hex
    }

    pub fn to_node_spec(
        &self,
        workload_id: &str,
        spec_hash: &str,
        registry_auth: Option<node_proto::RegistryAuth>,
    ) -> node_proto::ContainerSpec {
        let mut labels: HashMap<String, String> = self
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        labels.insert("kcore.managed".to_string(), "true".to_string());
        labels.insert("kcore.workload-id".to_string(), workload_id.to_string());
        labels.insert("kcore.spec-hash".to_string(), spec_hash.to_string());

        node_proto::ContainerSpec {
            name: self.name.clone(),
            image: self.image.clone(),
            network: self.network.clone(),
            command: self.command.clone(),
            env: self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            ports: self.ports.clone(),
            storage_backend: self.storage_backend.clone(),
            storage_size_bytes: self.storage_size_bytes,
            mount_target: self.mount_target.clone(),
            restart_policy: self.restart_policy.clone(),
            max_retries: self.max_retries,
            volumes: self
                .volumes
                .iter()
                .map(|v| node_proto::ContainerVolumeMount {
                    name: v.name.clone(),
                    mount_path: v.mount_path.clone(),
                    size_bytes: v.size_bytes,
                    backend: v.backend.clone(),
                })
                .collect(),
            cpus: self.cpus,
            memory_bytes: self.memory_bytes,
            labels,
            registry_auth,
        }
    }
}

pub fn resolve_registry_auth(
    db: &Database,
    secrets_key: &SecretsKeyStore,
    cred_name: &str,
) -> Result<Option<node_proto::RegistryAuth>, String> {
    let name = cred_name.trim();
    if name.is_empty() {
        return Ok(None);
    }
    let row = db
        .get_registry_credential(name)
        .map_err(|e| format!("reading registry credential '{name}': {e}"))?
        .ok_or_else(|| format!("registry credential '{name}' not found"))?;
    let password = secrets_key.decrypt_registry_secret(
        &row.name,
        &row.server,
        &row.username,
        &row.secret_ct,
    )?;
    Ok(Some(node_proto::RegistryAuth {
        server: row.server,
        username: row.username,
        password,
    }))
}

// ---------------------------------------------------------------------------
// Reconciler
// ---------------------------------------------------------------------------

/// Where the reconciler reaches a node. The gRPC client map is keyed by
/// address, while database rows are keyed by node ID. Mixing them up made the
/// reconciler a silent no-op, so both are carried explicitly.
#[derive(Debug, Clone, Copy)]
pub struct NodeTarget<'a> {
    pub id: &'a str,
    pub address: &'a str,
}

/// One desired container as seen by the planner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredContainer {
    pub name: String,
    pub spec_hash: String,
    pub want_running: bool,
    /// False when the stored spec cannot be parsed. Such a container is never
    /// planned for change, and it is never treated as an orphan.
    pub valid: bool,
}

/// One container as reported by the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedContainer {
    pub running: bool,
    pub spec_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Make the node match the stored spec. `replace` is set when an existing
    /// container runs an older spec and must be swapped out.
    Converge {
        name: String,
        replace: bool,
    },
    Start {
        name: String,
    },
    Stop {
        name: String,
    },
    RemoveOrphan {
        name: String,
    },
}

impl Step {
    pub fn name(&self) -> &str {
        match self {
            Step::Converge { name, .. }
            | Step::Start { name }
            | Step::Stop { name }
            | Step::RemoveOrphan { name } => name,
        }
    }
}

/// Pure convergence planner. Every desired container, including one whose
/// desired state is stopped, is created when missing. Containers the database
/// does not know about are removed.
pub fn plan_convergence(
    desired: &[DesiredContainer],
    observed: &BTreeMap<String, ObservedContainer>,
) -> Vec<Step> {
    let mut steps = Vec::new();
    let known: HashSet<&str> = desired.iter().map(|d| d.name.as_str()).collect();
    for d in desired.iter().filter(|d| d.valid) {
        match observed.get(&d.name) {
            None => steps.push(Step::Converge {
                name: d.name.clone(),
                replace: false,
            }),
            Some(o) if !d.spec_hash.is_empty() && o.spec_hash != d.spec_hash => {
                steps.push(Step::Converge {
                    name: d.name.clone(),
                    replace: true,
                })
            }
            Some(o) if d.want_running && !o.running => steps.push(Step::Start {
                name: d.name.clone(),
            }),
            Some(o) if !d.want_running && o.running => steps.push(Step::Stop {
                name: d.name.clone(),
            }),
            Some(_) => {}
        }
    }
    for name in observed.keys() {
        if !known.contains(name.as_str()) {
            steps.push(Step::RemoveOrphan { name: name.clone() });
        }
    }
    steps
}

/// Failure bookkeeping for one (node, container) pair.
#[derive(Debug, Default)]
pub struct ReconcileState {
    failures: HashMap<(String, String), Failure>,
}

#[derive(Debug, Clone, Copy)]
struct Failure {
    attempts: u32,
    retry_at: Instant,
}

impl ReconcileState {
    fn key(node_id: &str, name: &str) -> (String, String) {
        (node_id.to_string(), name.to_string())
    }

    fn in_backoff(&self, node_id: &str, name: &str, now: Instant) -> bool {
        self.failures
            .get(&Self::key(node_id, name))
            .is_some_and(|f| now < f.retry_at)
    }

    /// Record a failure and return the new attempt count.
    fn record_failure(&mut self, node_id: &str, name: &str, now: Instant) -> u32 {
        let entry = self
            .failures
            .entry(Self::key(node_id, name))
            .or_insert(Failure {
                attempts: 0,
                retry_at: now,
            });
        entry.attempts = entry.attempts.saturating_add(1);
        entry.retry_at = now + backoff_delay(entry.attempts);
        entry.attempts
    }

    /// Clear a failure. Returns true when the container had been failing.
    fn clear(&mut self, node_id: &str, name: &str) -> bool {
        self.failures.remove(&Self::key(node_id, name)).is_some()
    }
}

/// Exponential backoff: 5s, 10s, 20s, ... capped at 5 minutes.
pub fn backoff_delay(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(16);
    let delay = BACKOFF_BASE.saturating_mul(1u32 << shift);
    delay.min(BACKOFF_CAP)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReconcileSummary {
    pub planned: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped_backoff: usize,
}

async fn container_client(
    node_clients: &NodeClients,
    address: &str,
) -> Result<ContainerRpc, String> {
    if let Some(client) = node_clients.get_container(address) {
        return Ok(client);
    }
    node_clients
        .connect(address)
        .await
        .map_err(|e| format!("connecting to node at {address}: {e}"))?;
    node_clients
        .get_container(address)
        .ok_or_else(|| format!("no container connection to node at {address}"))
}

/// Pull the image and, only when that succeeds, replace the container. A
/// failed pull, missing credential, or bad image leaves the running container
/// alone instead of turning a failed update into an outage.
async fn converge_container(
    db: &Database,
    client: &mut ContainerRpc,
    secrets_key: &SecretsKeyStore,
    wl: &WorkloadRow,
    spec: &StoredContainerSpec,
    replace: bool,
) -> Result<&'static str, String> {
    let auth = resolve_registry_auth(db, secrets_key, &spec.registry_credential)
        .map_err(|e| format!("registry auth: {e}"))?;
    let pulled = client
        .pull_container_image(node_proto::PullContainerImageRequest {
            image: spec.image.clone(),
            registry_auth: auth.clone(),
        })
        .await
        .map_err(|e| format!("pulling {}: {e}", spec.image))?
        .into_inner();
    if !pulled.success {
        return Err(format!("pulling {}: {}", spec.image, pulled.message));
    }

    if replace {
        client
            .delete_container(node_proto::DeleteContainerRequest {
                name: spec.name.clone(),
                force: true,
                delete_volumes: false,
            })
            .await
            .map_err(|e| format!("removing outdated container: {e}"))?;
    }

    let created = client
        .create_container(node_proto::CreateContainerRequest {
            spec: Some(spec.to_node_spec(&wl.id, &wl.spec_hash, auth)),
        })
        .await
        .map_err(|e| format!("creating container: {e}"))?
        .into_inner()
        .container;

    if wl.desired_state == "stopped" {
        client
            .stop_container(node_proto::StopContainerRequest {
                name: spec.name.clone(),
            })
            .await
            .map_err(|e| format!("stopping after create: {e}"))?;
        return Ok("stopped");
    }
    let running = created
        .map(|c| c.state == node_proto::ContainerState::Running as i32)
        .unwrap_or(true);
    Ok(if running { "running" } else { "stopped" })
}

/// Converge one node toward the controller database. The node is addressed by
/// `node.address`, and database rows by `node.id`. Returns `Err` only when the
/// node cannot be listed at all; per-container failures are counted in the
/// summary, recorded with backoff, and written as audit events.
pub async fn reconcile_node_containers(
    db: &Database,
    node_clients: &NodeClients,
    secrets_key: &SecretsKeyStore,
    node: NodeTarget<'_>,
    state: &mut ReconcileState,
    force: bool,
) -> Result<ReconcileSummary, String> {
    let rows = db
        .list_workloads(Some("container"), Some(node.id))
        .map_err(|e| format!("listing container workloads: {e}"))?;

    let mut client = container_client(node_clients, node.address).await?;
    let listed = client
        .list_containers(node_proto::ListContainersRequest {})
        .await
        .map_err(|e| format!("listing containers on {}: {e}", node.address))?
        .into_inner()
        .containers;
    let observed: BTreeMap<String, ObservedContainer> = listed
        .into_iter()
        .map(|c| {
            (
                c.name.clone(),
                ObservedContainer {
                    running: c.state == node_proto::ContainerState::Running as i32,
                    spec_hash: c.labels.get("kcore.spec-hash").cloned().unwrap_or_default(),
                },
            )
        })
        .collect();

    let mut desired = Vec::with_capacity(rows.len());
    let mut specs: HashMap<String, (WorkloadRow, StoredContainerSpec)> = HashMap::new();
    for wl in rows {
        let parsed = if wl.spec_json.trim().is_empty() {
            None
        } else {
            match serde_json::from_str::<StoredContainerSpec>(&wl.spec_json) {
                Ok(spec) => Some(spec),
                Err(e) => {
                    warn!(node_id = %node.id, container = %wl.name, error = %e, "container reconciler: invalid spec_json");
                    None
                }
            }
        };
        desired.push(DesiredContainer {
            name: wl.name.clone(),
            spec_hash: wl.spec_hash.clone(),
            want_running: wl.desired_state != "stopped",
            valid: parsed.is_some(),
        });
        if let Some(spec) = parsed {
            specs.insert(wl.name.clone(), (wl, spec));
        }
    }

    let steps = plan_convergence(&desired, &observed);
    let mut summary = ReconcileSummary {
        planned: steps.len(),
        ..Default::default()
    };
    let now = Instant::now();

    for step in steps {
        let name = step.name().to_string();
        if !force && state.in_backoff(node.id, &name, now) {
            summary.skipped_backoff += 1;
            continue;
        }

        let _ops = container_ops_lock().lock().await;
        let outcome: Result<Option<&'static str>, String> = match &step {
            Step::Converge { name, replace } => match specs.get(name) {
                Some((wl, spec)) => {
                    converge_container(db, &mut client, secrets_key, wl, spec, *replace)
                        .await
                        .map(Some)
                }
                None => Err("no stored spec for container".to_string()),
            },
            Step::Start { name } => client
                .start_container(node_proto::StartContainerRequest { name: name.clone() })
                .await
                .map(|_| Some("running"))
                .map_err(|e| format!("starting container: {e}")),
            Step::Stop { name } => client
                .stop_container(node_proto::StopContainerRequest { name: name.clone() })
                .await
                .map(|_| Some("stopped"))
                .map_err(|e| format!("stopping container: {e}")),
            Step::RemoveOrphan { name } => client
                .delete_container(node_proto::DeleteContainerRequest {
                    name: name.clone(),
                    force: true,
                    delete_volumes: false,
                })
                .await
                .map(|_| None)
                .map_err(|e| format!("removing orphan container: {e}")),
        };

        match outcome {
            Ok(runtime_state) => {
                summary.succeeded += 1;
                if let Some(runtime_state) = runtime_state {
                    let _ =
                        db.update_container_runtime_state_on_node(node.id, &name, runtime_state);
                }
                if state.clear(node.id, &name) {
                    let _ = db.append_audit_event(
                        AUDIT_ACTOR,
                        "ReconcileContainerRecovered",
                        &format!("container/{name}"),
                        &format!("node={}", node.id),
                    );
                }
            }
            Err(err) => {
                summary.failed += 1;
                let attempts = state.record_failure(node.id, &name, now);
                warn!(node_id = %node.id, container = %name, attempts, error = %err, "container reconciler: step failed");
                if attempts == 1 {
                    let _ = db.append_audit_event(
                        AUDIT_ACTOR,
                        "ReconcileContainerFailed",
                        &format!("container/{name}"),
                        &format!("node={} error={err}", node.id),
                    );
                }
                if matches!(step, Step::Converge { .. }) {
                    let _ = db.update_container_runtime_state_on_node(node.id, &name, "error");
                }
            }
        }
    }

    Ok(summary)
}

pub fn spawn_container_reconciler(
    db: Database,
    node_clients: NodeClients,
    secrets_key: SecretsKeyStore,
    trigger: Arc<Notify>,
) {
    tokio::spawn(async move {
        let mut state = ReconcileState::default();
        let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
        loop {
            // A trigger (node registration or a real reboot) bypasses backoff,
            // so a node that just came back is reconciled immediately.
            let forced = tokio::select! {
                _ = interval.tick() => false,
                _ = trigger.notified() => true,
            };
            let nodes = match db.list_nodes() {
                Ok(n) => n,
                Err(e) => {
                    warn!(error = %e, "container reconciler: listing nodes failed");
                    continue;
                }
            };
            for node in nodes.iter().filter(|n| n.status == "ready") {
                let target = NodeTarget {
                    id: &node.id,
                    address: &node.address,
                };
                match reconcile_node_containers(
                    &db,
                    &node_clients,
                    &secrets_key,
                    target,
                    &mut state,
                    forced,
                )
                .await
                {
                    Ok(summary) if summary.planned > 0 => {
                        debug!(node_id = %node.id, ?summary, "container reconciler pass");
                    }
                    Ok(_) => {}
                    Err(e) => {
                        debug!(node_id = %node.id, error = %e, "container reconciler: node unreachable");
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desired(name: &str, hash: &str, want_running: bool) -> DesiredContainer {
        DesiredContainer {
            name: name.to_string(),
            spec_hash: hash.to_string(),
            want_running,
            valid: true,
        }
    }

    fn observed(running: bool, hash: &str) -> ObservedContainer {
        ObservedContainer {
            running,
            spec_hash: hash.to_string(),
        }
    }

    #[test]
    fn secrets_key_roundtrip_binds_credential_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SecretsKeyStore::new(tmp.path().join("secrets.key"));
        store.install_new().unwrap();
        let ct = store
            .encrypt_registry_secret(
                "harbor",
                "registry.example.com",
                "robot",
                "super-secret-token",
            )
            .unwrap();
        assert_ne!(ct, "super-secret-token");
        let pt = store
            .decrypt_registry_secret("harbor", "registry.example.com", "robot", &ct)
            .unwrap();
        assert_eq!(pt, "super-secret-token");
        // Moving the ciphertext to another credential identity must fail.
        assert!(store
            .decrypt_registry_secret("other", "registry.example.com", "robot", &ct)
            .is_err());
        assert!(store
            .decrypt_registry_secret("harbor", "evil.example.com", "robot", &ct)
            .is_err());
    }

    #[test]
    fn missing_secrets_key_is_an_error_not_generated() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("secrets.key");
        let store = SecretsKeyStore::new(&path);
        let err = store
            .encrypt_registry_secret("harbor", "r.example.com", "robot", "x")
            .unwrap_err();
        assert!(err.contains("missing"), "{err}");
        assert!(
            !path.exists(),
            "the controller must never create the key itself"
        );
    }

    #[test]
    fn install_new_refuses_to_overwrite_an_existing_key() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SecretsKeyStore::new(tmp.path().join("secrets.key"));
        store.install_new().unwrap();
        assert!(store
            .install_new()
            .unwrap_err()
            .contains("refusing to overwrite"));
    }

    #[test]
    fn stored_spec_hash_is_deterministic() {
        let s = StoredContainerSpec::from_proto(&controller_proto::ContainerSpec {
            name: "api".into(),
            image: "nginx:alpine".into(),
            ..Default::default()
        });
        assert_eq!(s.restart_policy, "always");
        assert_eq!(s.compute_hash().len(), 64);
        assert_eq!(s.compute_hash(), s.compute_hash());
    }

    #[test]
    fn missing_stopped_container_is_created_not_skipped() {
        // NC-07: a desired-stopped container that is gone must come back.
        let steps = plan_convergence(&[desired("db", "h1", false)], &BTreeMap::new());
        assert_eq!(
            steps,
            vec![Step::Converge {
                name: "db".into(),
                replace: false
            }]
        );
    }

    #[test]
    fn spec_drift_requests_replacement_and_in_sync_is_a_no_op() {
        let obs = BTreeMap::from([("api".to_string(), observed(true, "old"))]);
        assert_eq!(
            plan_convergence(&[desired("api", "new", true)], &obs),
            vec![Step::Converge {
                name: "api".into(),
                replace: true
            }]
        );
        let obs = BTreeMap::from([("api".to_string(), observed(true, "same"))]);
        assert!(plan_convergence(&[desired("api", "same", true)], &obs).is_empty());
    }

    #[test]
    fn runtime_state_is_corrected_toward_desired_state() {
        let obs = BTreeMap::from([("api".to_string(), observed(false, "h"))]);
        assert_eq!(
            plan_convergence(&[desired("api", "h", true)], &obs),
            vec![Step::Start { name: "api".into() }]
        );
        let obs = BTreeMap::from([("api".to_string(), observed(true, "h"))]);
        assert_eq!(
            plan_convergence(&[desired("api", "h", false)], &obs),
            vec![Step::Stop { name: "api".into() }]
        );
    }

    #[test]
    fn unknown_containers_are_orphans_but_invalid_specs_are_protected() {
        let obs = BTreeMap::from([
            ("ghost".to_string(), observed(true, "x")),
            ("broken".to_string(), observed(true, "x")),
        ]);
        let mut broken = desired("broken", "h", true);
        broken.valid = false;
        let steps = plan_convergence(&[broken], &obs);
        assert_eq!(
            steps,
            vec![Step::RemoveOrphan {
                name: "ghost".into()
            }]
        );
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        assert_eq!(backoff_delay(1), Duration::from_secs(5));
        assert_eq!(backoff_delay(2), Duration::from_secs(10));
        assert_eq!(backoff_delay(3), Duration::from_secs(20));
        assert_eq!(backoff_delay(100), BACKOFF_CAP);
    }

    #[test]
    fn failures_back_off_until_cleared() {
        let mut state = ReconcileState::default();
        let now = Instant::now();
        assert_eq!(state.record_failure("n1", "api", now), 1);
        assert!(state.in_backoff("n1", "api", now));
        assert!(!state.in_backoff("n1", "api", now + Duration::from_secs(6)));
        assert!(!state.in_backoff("n2", "api", now), "backoff is per node");
        assert!(state.clear("n1", "api"));
        assert!(!state.clear("n1", "api"));
    }

    #[tokio::test]
    async fn reconcile_dials_the_node_address_not_its_id() {
        // NC-01: the client map is keyed by address. With id "node-a" and an
        // unreachable address, the error must name the address that was dialed.
        let db = Database::open(":memory:").expect("open db");
        let clients = NodeClients::new(None);
        let secrets = SecretsKeyStore::new("/nonexistent/secrets.key");
        let mut state = ReconcileState::default();
        let err = reconcile_node_containers(
            &db,
            &clients,
            &secrets,
            NodeTarget {
                id: "node-a",
                address: "127.0.0.1:1",
            },
            &mut state,
            false,
        )
        .await
        .expect_err("nothing listens on port 1");
        assert!(err.contains("127.0.0.1:1"), "{err}");
        assert!(!err.contains("node-a"), "{err}");
    }
}
