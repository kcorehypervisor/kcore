use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{StorageBackendKind, StorageConfig};
use crate::proto;

pub mod export;

#[derive(Debug, Clone, Copy)]
pub enum ErrorKind {
    InvalidArgument,
    NotFound,
    AlreadyExists,
    FailedPrecondition,
    Unimplemented,
    Internal,
}

#[derive(Debug)]
pub struct StorageError {
    kind: ErrorKind,
    message: String,
}

impl StorageError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StorageError {}

impl From<StorageError> for tonic::Status {
    fn from(value: StorageError) -> Self {
        match value.kind {
            ErrorKind::InvalidArgument => tonic::Status::invalid_argument(value.message),
            ErrorKind::NotFound => tonic::Status::not_found(value.message),
            ErrorKind::AlreadyExists => tonic::Status::already_exists(value.message),
            ErrorKind::FailedPrecondition => tonic::Status::failed_precondition(value.message),
            ErrorKind::Unimplemented => tonic::Status::unimplemented(value.message),
            ErrorKind::Internal => tonic::Status::internal(value.message),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CreateVolumeRequest {
    pub volume_id: String,
    pub storage_class: String,
    pub size_bytes: i64,
    pub parameters: HashMap<String, String>,
    /// Empty keeps `<prefix><volume_id>`. Set to choose an LVM or ZFS name with no prefix.
    pub lv_name: String,
}

#[derive(Debug, Clone)]
pub struct AttachVolumeRequest {
    pub backend_handle: String,
    pub vm_id: String,
    pub target_device: String,
    pub bus: String,
}

#[derive(Debug, Clone)]
pub struct DetachVolumeRequest {
    pub backend_handle: String,
    pub vm_id: String,
}

#[derive(Debug, Clone)]
pub struct EnsureImageRequest {
    pub image_url: String,
    pub image_sha256: String,
    pub destination_path: String,
}

#[derive(Debug, Clone)]
pub struct EnsureImageResult {
    pub path: String,
    pub size_bytes: i64,
    pub cached: bool,
    pub downloaded: bool,
}

#[derive(Debug, Clone)]
pub struct UploadImageRequest {
    pub image_bytes: Vec<u8>,
    pub source_name: String,
    pub destination_name: String,
    pub image_format: String,
    pub image_sha256: String,
}

#[derive(Debug, Clone)]
pub struct UploadImageResult {
    pub path: String,
    pub size_bytes: i64,
    pub image_format: String,
    pub image_sha256: String,
}

#[derive(Debug, Clone)]
pub struct UploadImageFromPathRequest {
    pub source_file_path: String,
    pub source_name: String,
    pub destination_name: String,
    pub image_format: String,
    pub image_sha256: String,
}

pub trait StorageAdapter: Send + Sync {
    fn create_volume(&self, req: CreateVolumeRequest) -> Result<String, StorageError>;
    fn delete_volume(&self, backend_handle: &str) -> Result<(), StorageError>;
    fn attach_volume(&self, req: AttachVolumeRequest) -> Result<(), StorageError>;
    fn detach_volume(&self, req: DetachVolumeRequest) -> Result<(), StorageError>;
    fn ensure_image(&self, req: EnsureImageRequest) -> Result<EnsureImageResult, StorageError>;
    fn upload_image(&self, req: UploadImageRequest) -> Result<UploadImageResult, StorageError>;
    fn upload_image_from_path(
        &self,
        req: UploadImageFromPathRequest,
    ) -> Result<UploadImageResult, StorageError>;
}

pub fn from_config(cfg: &StorageConfig) -> Result<Arc<dyn StorageAdapter>, StorageError> {
    let local: Arc<dyn StorageAdapter> = match cfg.backend {
        StorageBackendKind::Filesystem => Arc::new(FilesystemAdapter::new(
            cfg.filesystem_volume_dir.clone(),
            cfg.image_cache_dir.clone(),
        )),
        StorageBackendKind::Lvm => Arc::new(LvmAdapter::new(cfg)?),
        StorageBackendKind::Zfs => Arc::new(ZfsAdapter::new(cfg)?),
        // Node marked as ceph-primary: still keep a filesystem local adapter for
        // non-ceph storage_class requests, and route "ceph" via CephAdapter.
        StorageBackendKind::Ceph => Arc::new(FilesystemAdapter::new(
            cfg.filesystem_volume_dir.clone(),
            cfg.image_cache_dir.clone(),
        )),
    };
    let ceph = Arc::new(CephAdapter::new(cfg));
    Ok(Arc::new(RoutingStorageAdapter { local, ceph }))
}

#[derive(Clone)]
struct RoutingStorageAdapter {
    local: Arc<dyn StorageAdapter>,
    ceph: Arc<CephAdapter>,
}

impl RoutingStorageAdapter {
    fn for_class(&self, storage_class: &str) -> Arc<dyn StorageAdapter> {
        if storage_class.eq_ignore_ascii_case("ceph") {
            Arc::clone(&self.ceph) as Arc<dyn StorageAdapter>
        } else {
            Arc::clone(&self.local)
        }
    }

    fn for_handle(&self, backend_handle: &str) -> Arc<dyn StorageAdapter> {
        // Ceph handles are `pool/image`; local LVM/ZFS/fs use absolute paths.
        if backend_handle.contains('/') && !backend_handle.starts_with('/') {
            Arc::clone(&self.ceph) as Arc<dyn StorageAdapter>
        } else {
            Arc::clone(&self.local)
        }
    }
}

impl StorageAdapter for RoutingStorageAdapter {
    fn create_volume(&self, req: CreateVolumeRequest) -> Result<String, StorageError> {
        self.for_class(&req.storage_class).create_volume(req)
    }
    fn delete_volume(&self, backend_handle: &str) -> Result<(), StorageError> {
        self.for_handle(backend_handle)
            .delete_volume(backend_handle)
    }
    fn attach_volume(&self, req: AttachVolumeRequest) -> Result<(), StorageError> {
        self.for_handle(&req.backend_handle).attach_volume(req)
    }
    fn detach_volume(&self, req: DetachVolumeRequest) -> Result<(), StorageError> {
        self.for_handle(&req.backend_handle).detach_volume(req)
    }
    fn ensure_image(&self, req: EnsureImageRequest) -> Result<EnsureImageResult, StorageError> {
        self.local.ensure_image(req)
    }
    fn upload_image(&self, req: UploadImageRequest) -> Result<UploadImageResult, StorageError> {
        self.local.upload_image(req)
    }
    fn upload_image_from_path(
        &self,
        req: UploadImageFromPathRequest,
    ) -> Result<UploadImageResult, StorageError> {
        self.local.upload_image_from_path(req)
    }
}

pub fn default_adapter() -> Arc<dyn StorageAdapter> {
    Arc::new(FilesystemAdapter::new(
        "/var/lib/kcore/volumes".to_string(),
        "/var/lib/kcore/images".to_string(),
    ))
}

#[derive(Debug, Clone)]
struct FilesystemAdapter {
    volume_dir: PathBuf,
    image_cache_dir: PathBuf,
}

impl FilesystemAdapter {
    fn new(volume_dir: String, image_cache_dir: String) -> Self {
        Self {
            volume_dir: PathBuf::from(volume_dir),
            image_cache_dir: PathBuf::from(image_cache_dir),
        }
    }
}

impl StorageAdapter for FilesystemAdapter {
    fn create_volume(&self, req: CreateVolumeRequest) -> Result<String, StorageError> {
        validate_volume_create_inputs(&req)?;
        std::fs::create_dir_all(&self.volume_dir).map_err(|e| {
            StorageError::new(
                ErrorKind::Internal,
                format!("creating {}: {e}", self.volume_dir.display()),
            )
        })?;
        let volume_name = sanitize_volume_name(&req.volume_id);
        let backend_handle = self.volume_dir.join(format!("{volume_name}.raw"));
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&backend_handle)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    StorageError::new(
                        ErrorKind::AlreadyExists,
                        format!("volume {} already exists", backend_handle.display()),
                    )
                } else {
                    StorageError::new(
                        ErrorKind::Internal,
                        format!("creating {}: {e}", backend_handle.display()),
                    )
                }
            })?;
        file.set_len(req.size_bytes as u64).map_err(|e| {
            StorageError::new(
                ErrorKind::Internal,
                format!("sizing {}: {e}", backend_handle.display()),
            )
        })?;
        Ok(backend_handle.display().to_string())
    }

    fn delete_volume(&self, backend_handle: &str) -> Result<(), StorageError> {
        // CRITICAL: a bare `Path::starts_with` is purely lexical, so a
        // handle like "/var/lib/kcore/volumes/filesystem/../../etc/passwd"
        // would still pass the prefix check while resolving outside the
        // volume root. Walk components and refuse any ParentDir to defeat
        // the traversal.
        let raw = backend_handle.trim();
        if raw.is_empty() {
            return Err(StorageError::new(
                ErrorKind::InvalidArgument,
                "backend_handle is required",
            ));
        }
        if raw.contains('\0') {
            return Err(StorageError::new(
                ErrorKind::InvalidArgument,
                "backend_handle must not contain NUL bytes",
            ));
        }
        let path = PathBuf::from(raw);
        if !path.is_absolute() {
            return Err(StorageError::new(
                ErrorKind::InvalidArgument,
                "backend_handle must be an absolute path",
            ));
        }
        if !path.starts_with(&self.volume_dir) {
            return Err(StorageError::new(
                ErrorKind::InvalidArgument,
                format!("backend_handle must be under {}", self.volume_dir.display()),
            ));
        }
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(StorageError::new(
                ErrorKind::InvalidArgument,
                "backend_handle must not contain '..' segments",
            ));
        }
        std::fs::remove_file(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                StorageError::new(
                    ErrorKind::NotFound,
                    format!("volume {} not found", path.display()),
                )
            } else {
                StorageError::new(
                    ErrorKind::Internal,
                    format!("deleting {}: {e}", path.display()),
                )
            }
        })?;
        Ok(())
    }

    fn attach_volume(&self, req: AttachVolumeRequest) -> Result<(), StorageError> {
        validate_attach_request(&req)?;
        Ok(())
    }

    fn detach_volume(&self, req: DetachVolumeRequest) -> Result<(), StorageError> {
        validate_detach_request(&req)?;
        Ok(())
    }

    fn ensure_image(&self, req: EnsureImageRequest) -> Result<EnsureImageResult, StorageError> {
        ensure_image_cached(&self.image_cache_dir, req)
    }

    fn upload_image(&self, req: UploadImageRequest) -> Result<UploadImageResult, StorageError> {
        upload_image_to_cache(&self.image_cache_dir, req)
    }

    fn upload_image_from_path(
        &self,
        req: UploadImageFromPathRequest,
    ) -> Result<UploadImageResult, StorageError> {
        upload_image_file_to_cache(&self.image_cache_dir, req)
    }
}

#[derive(Debug, Clone)]
struct LvmAdapter {
    vg_name: String,
    lv_prefix: String,
    image_cache_dir: PathBuf,
}

impl LvmAdapter {
    fn new(cfg: &StorageConfig) -> Result<Self, StorageError> {
        let lvm = cfg.lvm.as_ref().ok_or_else(|| {
            StorageError::new(
                ErrorKind::InvalidArgument,
                "storage.lvm config is required when storage.backend=lvm",
            )
        })?;
        Ok(Self {
            vg_name: lvm.vg_name.clone(),
            lv_prefix: lvm.lv_prefix.clone(),
            image_cache_dir: PathBuf::from(cfg.image_cache_dir.clone()),
        })
    }
}

impl StorageAdapter for LvmAdapter {
    fn create_volume(&self, req: CreateVolumeRequest) -> Result<String, StorageError> {
        validate_volume_create_inputs(&req)?;
        let lv_name =
            crate::lvm_ops::logical_volume_name(&self.lv_prefix, &req.volume_id, &req.lv_name)
                .map_err(from_lvm)?;
        let lvm_type = req
            .parameters
            .get("lvm-type")
            .map(String::as_str)
            .unwrap_or("");
        let thin_pool = req
            .parameters
            .get("thin-pool")
            .map(String::as_str)
            .unwrap_or("");
        let args = crate::lvm_ops::lvcreate_args(
            &self.vg_name,
            &lv_name,
            req.size_bytes,
            lvm_type,
            thin_pool,
        )
        .map_err(from_lvm)?;
        let (program, argv) = args
            .split_first()
            .ok_or_else(|| StorageError::new(ErrorKind::Internal, "lvcreate command is empty"))?;
        let argv_ref: Vec<&str> = argv.iter().map(String::as_str).collect();
        run_cmd(program, &argv_ref, ErrorKind::Internal)?;
        Ok(format!("/dev/{}/{}", self.vg_name, lv_name))
    }

    fn delete_volume(&self, backend_handle: &str) -> Result<(), StorageError> {
        let device = crate::lvm_ops::logical_volume_device(&self.vg_name, backend_handle)
            .map_err(from_lvm)?;
        run_cmd("lvremove", &["-f", &device], ErrorKind::Internal)?;
        Ok(())
    }

    fn attach_volume(&self, req: AttachVolumeRequest) -> Result<(), StorageError> {
        validate_attach_request(&req)?;
        Ok(())
    }

    fn detach_volume(&self, req: DetachVolumeRequest) -> Result<(), StorageError> {
        validate_detach_request(&req)?;
        Ok(())
    }

    fn ensure_image(&self, req: EnsureImageRequest) -> Result<EnsureImageResult, StorageError> {
        ensure_image_cached(&self.image_cache_dir, req)
    }

    fn upload_image(&self, req: UploadImageRequest) -> Result<UploadImageResult, StorageError> {
        upload_image_to_cache(&self.image_cache_dir, req)
    }

    fn upload_image_from_path(
        &self,
        req: UploadImageFromPathRequest,
    ) -> Result<UploadImageResult, StorageError> {
        upload_image_file_to_cache(&self.image_cache_dir, req)
    }
}

#[derive(Debug, Clone)]
struct ZfsAdapter {
    pool_name: String,
    dataset_prefix: String,
    image_cache_dir: PathBuf,
}

impl ZfsAdapter {
    fn new(cfg: &StorageConfig) -> Result<Self, StorageError> {
        let zfs = cfg.zfs.as_ref().ok_or_else(|| {
            StorageError::new(
                ErrorKind::InvalidArgument,
                "storage.zfs config is required when storage.backend=zfs",
            )
        })?;
        Ok(Self {
            pool_name: zfs.pool_name.clone(),
            dataset_prefix: zfs.dataset_prefix.clone(),
            image_cache_dir: PathBuf::from(cfg.image_cache_dir.clone()),
        })
    }
}

impl StorageAdapter for ZfsAdapter {
    fn create_volume(&self, req: CreateVolumeRequest) -> Result<String, StorageError> {
        validate_volume_create_inputs(&req)?;
        let dataset = crate::zfs_ops::dataset_name(
            &self.pool_name,
            &self.dataset_prefix,
            &req.volume_id,
            &req.lv_name,
        )
        .map_err(from_lvm)?;
        run_cmd(
            "zfs",
            &[
                "create",
                "-V",
                &req.size_bytes.to_string(),
                "-o",
                "volmode=dev",
                &dataset,
            ],
            ErrorKind::Internal,
        )?;
        Ok(format!("/dev/zvol/{dataset}"))
    }

    fn delete_volume(&self, backend_handle: &str) -> Result<(), StorageError> {
        let (dataset, _) =
            crate::zfs_ops::zvol_location(&self.pool_name, backend_handle).map_err(from_lvm)?;
        run_cmd("zfs", &["destroy", "-f", &dataset], ErrorKind::Internal)?;
        Ok(())
    }

    fn attach_volume(&self, req: AttachVolumeRequest) -> Result<(), StorageError> {
        validate_attach_request(&req)?;
        Ok(())
    }

    fn detach_volume(&self, req: DetachVolumeRequest) -> Result<(), StorageError> {
        validate_detach_request(&req)?;
        Ok(())
    }

    fn ensure_image(&self, req: EnsureImageRequest) -> Result<EnsureImageResult, StorageError> {
        ensure_image_cached(&self.image_cache_dir, req)
    }

    fn upload_image(&self, req: UploadImageRequest) -> Result<UploadImageResult, StorageError> {
        upload_image_to_cache(&self.image_cache_dir, req)
    }

    fn upload_image_from_path(
        &self,
        req: UploadImageFromPathRequest,
    ) -> Result<UploadImageResult, StorageError> {
        upload_image_file_to_cache(&self.image_cache_dir, req)
    }
}

#[derive(Debug, Clone)]
struct CephAdapter {
    pool: String,
    image_cache_dir: PathBuf,
    cache_policy: String,
    image_features: String,
}

impl CephAdapter {
    fn new(cfg: &StorageConfig) -> Self {
        let cache_policy = cfg
            .ceph
            .as_ref()
            .map(|c| c.cache_policy.trim().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(crate::rbd_nbd::env_cache_policy);
        let image_features = cfg
            .ceph
            .as_ref()
            .map(|c| c.image_features.trim().to_string())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| std::env::var("KCORE_RBD_IMAGE_FEATURES").unwrap_or_default());
        let pool = crate::rbd_nbd::configured_client_pool()
            .or_else(|| cfg.ceph.as_ref().map(|c| c.pool.clone()))
            .unwrap_or_else(|| "kcore-vms".to_string());
        Self {
            cache_policy,
            image_features,
            pool,
            image_cache_dir: PathBuf::from(&cfg.image_cache_dir),
        }
    }

    fn image<'a>(&self, handle: &'a str) -> Result<&'a str, StorageError> {
        split_pool_image(handle, &self.pool).map(|(_, image)| image)
    }
}

fn split_pool_image<'a>(
    handle: &'a str,
    default_pool: &str,
) -> Result<(&'a str, &'a str), StorageError> {
    let prefix = format!("{default_pool}/");
    let Some(image) = handle.strip_prefix(&prefix) else {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            format!(
                "Ceph handle must be {default_pool}/<image> or {default_pool}/<namespace>/<image>"
            ),
        ));
    };
    if image.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            format!("Ceph handle must be {default_pool}/<image>"),
        ));
    }
    Ok((&handle[..default_pool.len()], image))
}

impl StorageAdapter for CephAdapter {
    fn create_volume(&self, req: CreateVolumeRequest) -> Result<String, StorageError> {
        validate_volume_create_inputs(&req)?;
        let image = sanitize_volume_name(&req.volume_id);
        let namespace = req
            .parameters
            .get("rbd_namespace")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        if !namespace.is_empty() {
            // Best-effort create; ignore already-exists.
            let _ = run_cmd(
                "rbd",
                &[
                    "namespace",
                    "create",
                    &format!("{}/{}", self.pool, namespace),
                ],
                ErrorKind::Internal,
            );
        }
        let size_mib = crate::ceph_bootstrap::rbd_size_mib(req.size_bytes)
            .map_err(|e| StorageError::new(ErrorKind::InvalidArgument, e))?;
        let size_arg = format!("{size_mib}M");
        let features = if self.image_features.is_empty() {
            "layering,exclusive-lock"
        } else {
            self.image_features.as_str()
        };
        let pool = req
            .parameters
            .get("rbd_pool")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(self.pool.as_str());
        let spec = if namespace.is_empty() {
            format!("{pool}/{image}")
        } else {
            format!("{pool}/{namespace}/{image}")
        };
        let create_args = [
            "create",
            &spec,
            "--size",
            &size_arg,
            "--image-feature",
            features,
        ];
        let client = crate::rbd_nbd::client_args();
        let mut with_client: Vec<&str> = client.to_vec();
        with_client.extend(create_args);
        if let Err(e) = run_cmd("rbd", &with_client, ErrorKind::Internal) {
            if client.is_empty() {
                return Err(e);
            }
            // A stale client.kcore key falls back to the admin key.
            run_cmd("rbd", &create_args, ErrorKind::Internal)?;
        }
        if let Some(iops) = req.parameters.get("qos_iops") {
            if let Ok(v) = iops.parse::<i64>() {
                if v > 0 {
                    let _ = run_cmd(
                        "rbd",
                        &["config", "image", "set", &spec, "rbd_qos_iops_limit", iops],
                        ErrorKind::Internal,
                    );
                }
            }
        }
        if let Some(bps) = req.parameters.get("qos_bps") {
            if let Ok(v) = bps.parse::<i64>() {
                if v > 0 {
                    let _ = run_cmd(
                        "rbd",
                        &["config", "image", "set", &spec, "rbd_qos_bps_limit", bps],
                        ErrorKind::Internal,
                    );
                }
            }
        }
        Ok(spec)
    }

    fn delete_volume(&self, backend_handle: &str) -> Result<(), StorageError> {
        self.image(backend_handle)?;
        // Move to trash so operators can recover; purge via List/PurgeVolumeTrash.
        run_cmd(
            "rbd",
            &["trash", "move", backend_handle],
            ErrorKind::Internal,
        )
    }

    fn attach_volume(&self, req: AttachVolumeRequest) -> Result<(), StorageError> {
        validate_attach_request(&req)?;
        let (pool, image) = split_pool_image(&req.backend_handle, &self.pool)?;
        crate::rbd_nbd::map_with_policy(pool, image, &self.cache_policy)
            .map(|_| ())
            .map_err(|e| StorageError::new(ErrorKind::Internal, e))
    }

    fn detach_volume(&self, req: DetachVolumeRequest) -> Result<(), StorageError> {
        validate_detach_request(&req)?;
        let (pool, image) = split_pool_image(&req.backend_handle, &self.pool)?;
        crate::rbd_nbd::unmap(pool, image).map_err(|e| StorageError::new(ErrorKind::Internal, e))
    }

    fn ensure_image(&self, req: EnsureImageRequest) -> Result<EnsureImageResult, StorageError> {
        ensure_image_cached(&self.image_cache_dir, req)
    }
    fn upload_image(&self, req: UploadImageRequest) -> Result<UploadImageResult, StorageError> {
        upload_image_to_cache(&self.image_cache_dir, req)
    }
    fn upload_image_from_path(
        &self,
        req: UploadImageFromPathRequest,
    ) -> Result<UploadImageResult, StorageError> {
        upload_image_file_to_cache(&self.image_cache_dir, req)
    }
}

fn validate_rbd_pool_image_handle(backend_handle: &str) -> Result<String, StorageError> {
    let handle = backend_handle.trim();
    if handle.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "backend_handle is required",
        ));
    }
    if !handle.contains('/') || handle.starts_with('/') {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "backend_handle must be pool/image",
        ));
    }
    Ok(handle.to_string())
}

fn rbd_snap_full_name(backend_handle: &str, snapshot_name: &str) -> Result<String, StorageError> {
    let handle = validate_rbd_pool_image_handle(backend_handle)?;
    let snap = snapshot_name.trim();
    if snap.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "snapshot_name is required",
        ));
    }
    Ok(format!("{handle}@{snap}"))
}

pub(crate) fn run_argv_plan(plan: &[Vec<String>], err_kind: ErrorKind) -> Result<(), StorageError> {
    for args in plan {
        if args.is_empty() {
            continue;
        }
        let prog = args[0].as_str();
        let rest: Vec<&str> = args[1..].iter().map(|s| s.as_str()).collect();
        run_cmd(prog, &rest, err_kind)?;
    }
    Ok(())
}

/// Ordered `rbd` argv lists for snapshot create (+ optional protect).
pub fn rbd_snapshot_command_plan(
    backend_handle: &str,
    snapshot_name: &str,
    protect: bool,
) -> Result<Vec<Vec<String>>, StorageError> {
    let full = rbd_snap_full_name(backend_handle, snapshot_name)?;
    let mut plan = vec![vec![
        "rbd".into(),
        "snap".into(),
        "create".into(),
        full.clone(),
    ]];
    if protect {
        plan.push(vec!["rbd".into(), "snap".into(), "protect".into(), full]);
    }
    Ok(plan)
}

/// Ordered argv for snapshot delete (optional unprotect, then rm).
pub fn rbd_delete_snapshot_command_plan(
    backend_handle: &str,
    snapshot_name: &str,
    unprotect: bool,
) -> Result<Vec<Vec<String>>, StorageError> {
    let full = rbd_snap_full_name(backend_handle, snapshot_name)?;
    let mut plan = Vec::new();
    if unprotect {
        plan.push(vec![
            "rbd".into(),
            "snap".into(),
            "unprotect".into(),
            full.clone(),
        ]);
    }
    plan.push(vec!["rbd".into(), "snap".into(), "rm".into(), full]);
    Ok(plan)
}

/// Clone argv and resulting child `pool/image` handle.
pub fn rbd_clone_command_plan(
    parent_handle: &str,
    parent_snapshot: &str,
    child_image: &str,
) -> Result<(String, Vec<Vec<String>>), StorageError> {
    let parent = validate_rbd_pool_image_handle(parent_handle)?;
    let snap = parent_snapshot.trim();
    let child = sanitize_volume_name(child_image.trim());
    if snap.is_empty() || child.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "parent_snapshot and child_image are required",
        ));
    }
    let pool = parent.split_once('/').map(|(p, _)| p).ok_or_else(|| {
        StorageError::new(
            ErrorKind::InvalidArgument,
            "parent_handle must be pool/image",
        )
    })?;
    let child_handle = format!("{pool}/{child}");
    let plan = vec![vec![
        "rbd".into(),
        "clone".into(),
        format!("{parent}@{snap}"),
        child_handle.clone(),
        "--image-feature".into(),
        "layering".into(),
    ]];
    Ok((child_handle, plan))
}

fn run_cmd(program: &str, args: &[&str], err_kind: ErrorKind) -> Result<(), StorageError> {
    let out = Command::new(program).args(args).output().map_err(|e| {
        StorageError::new(
            err_kind,
            format!("running {program}: {e}; ensure the required storage tools are installed"),
        )
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(StorageError::new(
            err_kind,
            format!("{program} failed: {}", stderr.trim()),
        ));
    }
    Ok(())
}

/// Ceph RBD snapshot create (+ optional protect). `backend_handle` is `pool/image`.
pub fn ceph_snapshot_volume(
    backend_handle: &str,
    snapshot_name: &str,
    protect: bool,
) -> Result<String, StorageError> {
    let full = rbd_snap_full_name(backend_handle, snapshot_name)?;
    let plan = rbd_snapshot_command_plan(backend_handle, snapshot_name, protect)?;
    run_argv_plan(&plan, ErrorKind::Internal)?;
    Ok(full)
}

/// Image ids from `rbd snap unprotect` when a child still holds the snap.
/// A deleted clone sits in trash and still counts; `rbd children` does not list it.
pub fn unprotect_child_ids(stderr: &str) -> Vec<String> {
    if !stderr.contains("cannot unprotect") || !stderr.contains("child") {
        return Vec::new();
    }
    let Some(open) = stderr.find('[') else {
        return Vec::new();
    };
    let rest = &stderr[open + 1..];
    let Some(close) = rest.find(']') else {
        return Vec::new();
    };
    rest[..close]
        .split(|c: char| !c.is_ascii_hexdigit())
        .filter(|id| !id.is_empty())
        .map(|id| id.to_string())
        .collect()
}

pub fn ceph_delete_snapshot(
    backend_handle: &str,
    snapshot_name: &str,
    unprotect: bool,
) -> Result<(), StorageError> {
    let plan = rbd_delete_snapshot_command_plan(backend_handle, snapshot_name, unprotect)?;
    match run_argv_plan(&plan, ErrorKind::Internal) {
        Ok(()) => Ok(()),
        Err(err) => {
            let ids = unprotect_child_ids(err.message());
            let pool = backend_handle.split('/').next().unwrap_or("").trim();
            if ids.is_empty() || pool.is_empty() {
                return Err(err);
            }
            let mut purged = false;
            for id in &ids {
                let spec = format!("{pool}/{id}");
                if run_cmd("rbd", &["trash", "rm", &spec], ErrorKind::Internal).is_ok() {
                    purged = true;
                }
            }
            if !purged {
                return Err(err);
            }
            run_argv_plan(&plan, ErrorKind::Internal)
        }
    }
}

pub fn ceph_clone_volume(
    parent_handle: &str,
    parent_snapshot: &str,
    child_image: &str,
) -> Result<String, StorageError> {
    let (child_handle, plan) = rbd_clone_command_plan(parent_handle, parent_snapshot, child_image)?;
    run_argv_plan(&plan, ErrorKind::Internal)?;
    Ok(child_handle)
}

pub fn ceph_rollback_volume(backend_handle: &str, snapshot_name: &str) -> Result<(), StorageError> {
    let handle = backend_handle.trim();
    let snap = snapshot_name.trim();
    if handle.is_empty() || snap.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "backend_handle and snapshot_name are required",
        ));
    }
    run_cmd(
        "rbd",
        &["snap", "rollback", &format!("{handle}@{snap}")],
        ErrorKind::Internal,
    )
}

pub fn ceph_flatten_volume(backend_handle: &str) -> Result<(), StorageError> {
    let handle = backend_handle.trim();
    if handle.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "backend_handle is required",
        ));
    }
    run_cmd("rbd", &["flatten", handle], ErrorKind::Internal)
}

pub fn ceph_resize_volume(
    backend_handle: &str,
    size_bytes: i64,
    allow_shrink: bool,
) -> Result<i64, StorageError> {
    let handle = backend_handle.trim();
    if handle.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "backend_handle is required",
        ));
    }
    if size_bytes <= 0 {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "size_bytes must be positive",
        ));
    }
    let size_mib = crate::ceph_bootstrap::rbd_size_mib(size_bytes)
        .map_err(|e| StorageError::new(ErrorKind::InvalidArgument, e))?;
    let size_arg = format!("{size_mib}M");
    let mut args = vec!["resize", "--size", &size_arg];
    if allow_shrink {
        args.push("--allow-shrink");
    }
    args.push(handle);
    run_cmd("rbd", &args, ErrorKind::Internal)?;
    Ok(i64::try_from(size_mib.saturating_mul(1024 * 1024)).unwrap_or(i64::MAX))
}

/// How long a fenced client stays on the OSD blocklist. Long enough that a
/// node which only lost contact with the controller cannot resume writing
/// once the entry expires; the entry is removed by `ceph osd blocklist rm`
/// or when the node is reinstalled (a new client gets a new nonce anyway).
pub const FENCE_BLOCKLIST_EXPIRE_SECS: u64 = 7 * 24 * 3600;

/// A lock on an RBD image as listed by `rbd lock ls`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RbdLock {
    pub id: String,
    pub locker: String,
    pub address: String,
}

/// Host part of a Ceph entity address: `v1:192.0.2.1:0/123` → `192.0.2.1`,
/// `[2001:db8::1]:0/123` → `2001:db8::1`.
pub fn entity_addr_host(addr: &str) -> &str {
    let addr = addr.trim();
    let addr = addr
        .strip_prefix("v1:")
        .or_else(|| addr.strip_prefix("v2:"))
        .unwrap_or(addr);
    if let Some(rest) = addr.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("");
    }
    let without_nonce = addr.split('/').next().unwrap_or(addr);
    match without_nonce.rsplit_once(':') {
        Some((host, _port)) => host,
        None => without_nonce,
    }
}

/// Watcher entity addresses from `rbd status --format json`.
pub fn parse_rbd_status_watchers(json: &str) -> Result<Vec<String>, StorageError> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| StorageError::new(ErrorKind::Internal, format!("parsing rbd status: {e}")))?;
    let watchers = value
        .get("watchers")
        .and_then(|w| w.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for watcher in watchers {
        if let Some(address) = watcher.get("address").and_then(|a| a.as_str()) {
            if !address.is_empty() && !out.iter().any(|a| a == address) {
                out.push(address.to_string());
            }
        }
    }
    Ok(out)
}

/// Locks from `rbd lock ls --format json`. Accepts both the list form
/// (`[{"id":..,"locker":..,"address":..}]`) and the older map form keyed by
/// lock id.
pub fn parse_rbd_lock_ls(json: &str) -> Result<Vec<RbdLock>, StorageError> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| StorageError::new(ErrorKind::Internal, format!("parsing rbd lock ls: {e}")))?;
    let str_field = |v: &serde_json::Value, key: &str| -> String {
        v.get(key)
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string()
    };
    let mut out = Vec::new();
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                out.push(RbdLock {
                    id: str_field(&item, "id"),
                    locker: str_field(&item, "locker"),
                    address: str_field(&item, "address"),
                });
            }
        }
        serde_json::Value::Object(map) => {
            for (id, item) in map {
                out.push(RbdLock {
                    id,
                    locker: str_field(&item, "locker"),
                    address: str_field(&item, "address"),
                });
            }
        }
        _ => {}
    }
    out.retain(|lock| !lock.address.is_empty());
    Ok(out)
}

/// Decide which entity addresses to blocklist for `backend_handle`.
///
/// Every client with the image open must come from one of `source_hosts`;
/// a client anywhere else means the controller's idea of where the guest
/// runs is wrong, and fencing it would cut off a healthy guest.
pub fn fence_targets(
    backend_handle: &str,
    watchers: &[String],
    locks: &[RbdLock],
    source_hosts: &[String],
) -> Result<Vec<String>, StorageError> {
    let hosts: Vec<&str> = source_hosts
        .iter()
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .collect();
    if hosts.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "source_hosts is required",
        ));
    }
    let mut targets: Vec<String> = Vec::new();
    for addr in watchers
        .iter()
        .chain(locks.iter().map(|lock| &lock.address))
    {
        if targets.iter().any(|t| t == addr) {
            continue;
        }
        let host = entity_addr_host(addr);
        if !hosts.contains(&host) {
            return Err(StorageError::new(
                ErrorKind::FailedPrecondition,
                format!(
                    "{backend_handle} is open from {addr} (host {host}), which is not the node being fenced ({}); refusing to fence",
                    hosts.join(", ")
                ),
            ));
        }
        targets.push(addr.clone());
    }
    Ok(targets)
}

/// One fence of a lost host: its open clients, plus a range covering every
/// address it might still write from. A range is added even when no watcher
/// is listed, because an expired watch is not proof the old rbd-nbd stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FencePlan {
    pub clients: Vec<String>,
    pub ranges: Vec<String>,
    pub host_state: String,
}

/// `host` as a Ceph blocklist range. Names that are not IP addresses are
/// skipped: a range on a hostname would not match the OSD client.
pub fn ip_range(host: &str) -> Option<String> {
    let host = host.trim();
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        Some(format!("{host}/32"))
    } else if host.parse::<std::net::Ipv6Addr>().is_ok() {
        Some(format!("{host}/128"))
    } else {
        None
    }
}

pub fn plan_fence(
    backend_handle: &str,
    watchers: &[String],
    locks: &[RbdLock],
    source_hosts: &[String],
) -> Result<FencePlan, StorageError> {
    let clients = fence_targets(backend_handle, watchers, locks, source_hosts)?;
    let mut ranges = Vec::new();
    for host in source_hosts {
        if let Some(range) = ip_range(host) {
            if !ranges.contains(&range) {
                ranges.push(range);
            }
        }
    }
    if clients.is_empty() && ranges.is_empty() {
        return Err(StorageError::new(
            ErrorKind::FailedPrecondition,
            "no Ceph clients and no IP ranges to blocklist; refusing to treat the volume as fenced",
        ));
    }
    let host_state = if clients.is_empty() {
        "dead".to_string()
    } else {
        "isolated".to_string()
    };
    Ok(FencePlan {
        clients,
        ranges,
        host_state,
    })
}

/// True when `token` is `ip/prefix` rather than an entity address
/// (`ip:port/nonce`). Prefixes above 128 are nonces.
pub fn is_blocklist_range(token: &str) -> bool {
    canonical_blocklist_range(token).is_some() && !token.starts_with("cidr:")
}

/// `ip/prefix` form of a blocklist range.
///
/// `ceph osd blocklist range add` and `range rm` take `192.0.2.1/32`.
/// Ceph Tentacle's `blocklist ls` prints that same range as
/// `cidr:192.0.2.1:0/32`. Both name one range; removal always uses the
/// command form.
pub fn canonical_blocklist_range(token: &str) -> Option<String> {
    let token = token.trim();
    let (body, from_listing) = if let Some(rest) = token.strip_prefix("cidr:") {
        (rest, true)
    } else {
        (token, false)
    };
    let (addr, bits) = body.rsplit_once('/')?;
    let prefix: u8 = bits.parse().ok()?;
    if prefix > 128 {
        return None;
    }
    let ip = if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else if from_listing {
        // `192.0.2.1:0/32` — the `:0` is the entity port, not part of the IP.
        addr.rsplit_once(':').map(|(host, _)| host).unwrap_or(addr)
    } else {
        addr
    };
    if ip.parse::<std::net::Ipv4Addr>().is_ok() || ip.parse::<std::net::Ipv6Addr>().is_ok() {
        Some(format!("{ip}/{prefix}"))
    } else {
        None
    }
}

/// Entity addresses and ranges in a `ceph osd blocklist ls` listing that
/// belong to `hosts`.
pub fn select_blocklist_removals(listing: &str, hosts: &[String]) -> Vec<String> {
    let hosts: Vec<&str> = hosts
        .iter()
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .collect();
    let mut out = Vec::new();
    for line in listing.lines() {
        let Some(token) = line.split_whitespace().next() else {
            continue;
        };
        if token == "listed" || token.starts_with('#') {
            continue;
        }
        let stored = if let Some(range) = canonical_blocklist_range(token) {
            let owned = hosts
                .iter()
                .any(|host| range.starts_with(&format!("{host}/")));
            if !owned {
                continue;
            }
            range
        } else {
            let host = entity_addr_host(token);
            if !hosts.contains(&host) {
                continue;
            }
            token.to_string()
        };
        if !out.iter().any(|have| have == &stored) {
            out.push(stored);
        }
    }
    out
}

/// `ceph osd blocklist add` on an address that is already listed exits
/// non-zero. A second fence of the same lost host must still succeed.
fn blocklist_add(args: &[&str]) -> Result<(), StorageError> {
    match run_cmd_capture("ceph", args, ErrorKind::Internal) {
        Ok(_) => Ok(()),
        Err(e) if e.message().to_ascii_lowercase().contains("already") => Ok(()),
        Err(e) => Err(e),
    }
}

fn run_cmd_capture(
    program: &str,
    args: &[&str],
    err_kind: ErrorKind,
) -> Result<String, StorageError> {
    let out = Command::new("timeout")
        .arg(crate::ceph_bootstrap::CEPH_CLI_TIMEOUT_SECS)
        .arg(program)
        .args(args)
        .output()
        .map_err(|e| {
            StorageError::new(
                err_kind,
                format!("running {program}: {e}; ensure the required storage tools are installed"),
            )
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(StorageError::new(
            err_kind,
            format!("{program} {} failed: {}", args.join(" "), stderr.trim()),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Result of fencing one image. `blocklisted` lists entity addresses and
/// `range:<ip>/prefix` entries. `host_state` is `isolated` when the lost
/// host still had the image open, and `dead` when it did not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FenceOutcome {
    pub blocklisted: Vec<String>,
    pub host_state: String,
}

/// Blocklist every Ceph client that has `backend_handle` open from one of
/// `source_hosts`, plus a range covering each of those addresses, and drop
/// any RBD lock the clients held.
///
/// New images carry `layering,exclusive-lock`, and maps set
/// `rbd_blocklist_on_break_lock`. Failover still blocklists watchers and the
/// host address range before reassignment, so a returning client whose watch
/// already expired is cut off even when the lock list is empty. Clients are
/// listed by `rbd status` (watchers), with `rbd lock ls` as a second source.
/// With neither clients nor a usable IP range, the call fails rather than
/// reporting the image fenced.
pub struct HostStorageProbe {
    pub queried: bool,
    pub osd_state: String,
    pub watcher_from_host: bool,
    pub detail: String,
}

/// `rbd status` often cannot answer while the host OSD is down, because the
/// primary it would ask is the OSD that failed. The OSD tree already said
/// `down`. Leaving `queried` false there keeps the guest on a disk the peer
/// can see is gone. An up or unknown OSD still refuses the probe: a failed
/// listing is not evidence that the writer left.
pub fn probe_when_watcher_list_fails(
    osd_state: &str,
    detail: impl Into<String>,
) -> HostStorageProbe {
    HostStorageProbe {
        queried: osd_state == "down",
        osd_state: osd_state.to_string(),
        watcher_from_host: false,
        detail: detail.into(),
    }
}

/// Ask Ceph whether `host` still owns its OSDs or still watches `images`.
/// A command failure leaves `queried` false so the controller does not fence,
/// unless the OSD tree already reported that host down.
pub fn probe_host_storage(
    host: &str,
    source_hosts: &[String],
    images: &[String],
) -> HostStorageProbe {
    let tree = match run_cmd_capture(
        "ceph",
        &["osd", "tree", "--format", "json"],
        ErrorKind::Internal,
    ) {
        Ok(json) => json,
        Err(err) => {
            return HostStorageProbe {
                queried: false,
                osd_state: "unknown".into(),
                watcher_from_host: false,
                detail: err.to_string(),
            };
        }
    };
    let osd_state = crate::ceph_bootstrap::host_osd_state(&tree, host)
        .unwrap_or("unknown")
        .to_string();
    for image in images {
        let status = match run_cmd_capture(
            "rbd",
            &["status", image, "--format", "json"],
            ErrorKind::Internal,
        ) {
            Ok(json) => json,
            Err(err) => {
                return probe_when_watcher_list_fails(&osd_state, err.to_string());
            }
        };
        let watchers = match parse_rbd_status_watchers(&status) {
            Ok(list) => list,
            Err(err) => {
                return probe_when_watcher_list_fails(&osd_state, err.to_string());
            }
        };
        if watchers
            .iter()
            .any(|addr| crate::ceph_bootstrap::watcher_matches_host(addr, source_hosts))
        {
            return HostStorageProbe {
                queried: true,
                osd_state,
                watcher_from_host: true,
                detail: String::new(),
            };
        }
    }
    HostStorageProbe {
        queried: true,
        osd_state,
        watcher_from_host: false,
        detail: String::new(),
    }
}

pub fn ceph_fence_volume(
    backend_handle: &str,
    source_hosts: &[String],
) -> Result<FenceOutcome, StorageError> {
    let handle = validate_rbd_pool_image_handle(backend_handle)?;
    let handle = handle.as_str();
    // The range is the fence. A status command that cannot reach the down
    // primary must not skip it: that is the storage cut, and an unlisted
    // writer is why the range exists.
    let (watchers, locks) = match run_cmd_capture(
        "rbd",
        &["status", handle, "--format", "json"],
        ErrorKind::Internal,
    ) {
        Ok(status) => {
            let watchers = parse_rbd_status_watchers(&status)?;
            let locks = match run_cmd_capture(
                "rbd",
                &["lock", "ls", handle, "--format", "json"],
                ErrorKind::Internal,
            ) {
                Ok(json) => parse_rbd_lock_ls(&json)?,
                Err(e) => {
                    tracing::warn!(handle, error = %e, "rbd lock ls failed; fencing watchers only");
                    Vec::new()
                }
            };
            (watchers, locks)
        }
        Err(e) => {
            tracing::warn!(handle, error = %e, "rbd status failed; blocklisting the host range");
            (Vec::new(), Vec::new())
        }
    };
    let plan = plan_fence(handle, &watchers, &locks, source_hosts)?;
    let expire = FENCE_BLOCKLIST_EXPIRE_SECS.to_string();
    let mut blocklisted = Vec::new();
    for addr in &plan.clients {
        blocklist_add(&["osd", "blocklist", "add", addr, &expire])?;
        tracing::info!(handle, addr = %addr, "blocklisted Ceph client");
        blocklisted.push(addr.clone());
    }
    for range in &plan.ranges {
        blocklist_add(&["osd", "blocklist", "range", "add", range, &expire])?;
        tracing::info!(handle, range = %range, "blocklisted Ceph client range");
        blocklisted.push(format!("range:{range}"));
    }
    for lock in locks
        .iter()
        .filter(|lock| plan.clients.iter().any(|t| t == &lock.address))
    {
        if let Err(e) = run_cmd_capture(
            "rbd",
            &["lock", "rm", handle, &lock.id, &lock.locker],
            ErrorKind::Internal,
        ) {
            tracing::warn!(handle, lock = %lock.id, error = %e, "removing fenced client's RBD lock failed");
        }
    }
    Ok(FenceOutcome {
        blocklisted,
        host_state: plan.host_state,
    })
}

/// Remove OSD blocklist entries and ranges that belong to `source_hosts`.
/// Called when a node heartbeats again, so its new clients can map images
/// the failover had fenced.
pub fn ceph_unfence_hosts(source_hosts: &[String]) -> Result<Vec<String>, StorageError> {
    if source_hosts.iter().all(|h| h.trim().is_empty()) {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "source_hosts is required",
        ));
    }
    let listing = run_cmd_capture("ceph", &["osd", "blocklist", "ls"], ErrorKind::Internal)?;
    let range_listing = run_cmd_capture(
        "ceph",
        &["osd", "blocklist", "range", "ls"],
        ErrorKind::Internal,
    )
    .unwrap_or_default();
    let mut remove = select_blocklist_removals(&listing, source_hosts);
    for token in select_blocklist_removals(&range_listing, source_hosts) {
        if !remove.iter().any(|have| have == &token) {
            remove.push(token);
        }
    }
    for range in source_hosts.iter().filter_map(|host| ip_range(host)) {
        if range_listing.contains(&range) && !remove.iter().any(|have| have == &range) {
            remove.push(range);
        }
    }
    for token in &remove {
        if is_blocklist_range(token) {
            run_cmd_capture(
                "ceph",
                &["osd", "blocklist", "range", "rm", token],
                ErrorKind::Internal,
            )?;
        } else {
            run_cmd_capture(
                "ceph",
                &["osd", "blocklist", "rm", token],
                ErrorKind::Internal,
            )?;
        }
        tracing::info!(addr = %token, "removed failover blocklist entry");
    }
    Ok(remove)
}

fn from_lvm(err: crate::lvm_ops::LvmOpError) -> StorageError {
    let kind = match err.kind {
        crate::lvm_ops::Kind::InvalidArgument => ErrorKind::InvalidArgument,
        crate::lvm_ops::Kind::FailedPrecondition => ErrorKind::FailedPrecondition,
        crate::lvm_ops::Kind::Internal => ErrorKind::Internal,
    };
    StorageError::new(kind, err.message)
}

fn validate_volume_create_inputs(req: &CreateVolumeRequest) -> Result<(), StorageError> {
    if req.volume_id.trim().is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "volume_id is required",
        ));
    }
    if req.size_bytes <= 0 {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "size_bytes must be > 0",
        ));
    }
    // Keep parity with current API shape even before these fields
    // are fully interpreted by all adapters.
    let _storage_class = req.storage_class.trim();
    let _parameter_count = req.parameters.len();
    Ok(())
}

fn validate_attach_request(req: &AttachVolumeRequest) -> Result<(), StorageError> {
    if req.backend_handle.trim().is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "backend_handle is required",
        ));
    }
    if req.vm_id.trim().is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "vm_id is required",
        ));
    }
    if req.target_device.trim().is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "target_device is required",
        ));
    }
    if req.bus.trim().is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "bus is required",
        ));
    }
    Ok(())
}

fn validate_detach_request(req: &DetachVolumeRequest) -> Result<(), StorageError> {
    if req.backend_handle.trim().is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "backend_handle is required",
        ));
    }
    if req.vm_id.trim().is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "vm_id is required",
        ));
    }
    Ok(())
}

fn validate_image_sha256(sha: &str) -> Result<String, StorageError> {
    let normalized = sha.trim().to_ascii_lowercase();
    if normalized.len() != 64 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "image_sha256 must be exactly 64 hexadecimal characters",
        ));
    }
    Ok(normalized)
}

fn validate_image_url(url: &str) -> Result<String, StorageError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "image_url is required",
        ));
    }
    if !trimmed.starts_with("https://") {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "image_url must use https:// scheme",
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_destination_path(path: &str, image_cache_dir: &Path) -> Result<PathBuf, StorageError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "destination_path is required",
        ));
    }
    let p = PathBuf::from(trimmed);
    if !p.is_absolute() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "destination_path must be an absolute path",
        ));
    }
    if !p.starts_with(image_cache_dir) {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            format!(
                "destination_path must be under {}",
                image_cache_dir.display()
            ),
        ));
    }
    if trimmed.contains("..") {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "destination_path must not contain path traversal",
        ));
    }
    Ok(p)
}

fn sha256sum_file(path: &Path) -> Result<String, StorageError> {
    let out = Command::new("sha256sum").arg(path).output().map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!("running sha256sum on {}: {e}", path.display()),
        )
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(StorageError::new(
            ErrorKind::Internal,
            format!("sha256sum failed for {}: {}", path.display(), stderr.trim()),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let digest = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| StorageError::new(ErrorKind::Internal, "invalid sha256sum output"))?;
    Ok(digest.to_ascii_lowercase())
}

fn ensure_image_cached(
    image_cache_dir: &Path,
    req: EnsureImageRequest,
) -> Result<EnsureImageResult, StorageError> {
    let image_url = validate_image_url(&req.image_url)?;
    let image_sha256 = validate_image_sha256(&req.image_sha256)?;
    let destination = validate_destination_path(&req.destination_path, image_cache_dir)?;

    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            StorageError::new(
                ErrorKind::Internal,
                format!("creating {}: {e}", parent.display()),
            )
        })?;
    }

    if destination.exists() {
        let existing_sha = sha256sum_file(&destination)?;
        if existing_sha == image_sha256 {
            let size_bytes = std::fs::metadata(&destination)
                .map_err(|e| {
                    StorageError::new(
                        ErrorKind::Internal,
                        format!("stat {}: {e}", destination.display()),
                    )
                })?
                .len() as i64;
            return Ok(EnsureImageResult {
                path: destination.display().to_string(),
                size_bytes,
                cached: true,
                downloaded: false,
            });
        }
        // Important: destination_path can be the active writable VM disk.
        // If that disk has diverged from the original image hash (normal after boot),
        // deleting and re-downloading here would destroy guest state.
        //
        // Keep the existing file and treat it as cached. URL/SHA validation still
        // happens on first materialization when the path does not already exist.
        let size_bytes = std::fs::metadata(&destination)
            .map_err(|e| {
                StorageError::new(
                    ErrorKind::Internal,
                    format!("stat {}: {e}", destination.display()),
                )
            })?
            .len() as i64;
        return Ok(EnsureImageResult {
            path: destination.display().to_string(),
            size_bytes,
            cached: true,
            downloaded: false,
        });
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| StorageError::new(ErrorKind::Internal, format!("system clock error: {e}")))?
        .as_millis();
    let tmp_path = PathBuf::from(format!("{}.part-{timestamp}", destination.display()));

    let status = Command::new("curl")
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--output",
            tmp_path.to_string_lossy().as_ref(),
            image_url.as_str(),
        ])
        .status()
        .map_err(|e| StorageError::new(ErrorKind::Internal, format!("starting curl: {e}")))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(StorageError::new(
            ErrorKind::Internal,
            format!("curl download failed for {image_url}"),
        ));
    }

    let downloaded_sha = sha256sum_file(&tmp_path)?;
    if downloaded_sha != image_sha256 {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(StorageError::new(
            ErrorKind::FailedPrecondition,
            format!(
                "sha256 mismatch for {} (expected {}, got {})",
                image_url, image_sha256, downloaded_sha
            ),
        ));
    }

    std::fs::rename(&tmp_path, &destination).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!(
                "moving {} to {}: {e}",
                tmp_path.display(),
                destination.display()
            ),
        )
    })?;

    let size_bytes = std::fs::metadata(&destination)
        .map_err(|e| {
            StorageError::new(
                ErrorKind::Internal,
                format!("stat {}: {e}", destination.display()),
            )
        })?
        .len() as i64;
    Ok(EnsureImageResult {
        path: destination.display().to_string(),
        size_bytes,
        cached: false,
        downloaded: true,
    })
}

fn sanitize_volume_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "volume".to_string()
    } else {
        cleaned
    }
}

pub fn ensure_image_response(result: EnsureImageResult) -> proto::EnsureImageResponse {
    proto::EnsureImageResponse {
        path: result.path,
        size_bytes: result.size_bytes,
        cached: result.cached,
        downloaded: result.downloaded,
    }
}

pub fn upload_image_response(result: UploadImageResult) -> proto::UploadImageResponse {
    proto::UploadImageResponse {
        path: result.path,
        size_bytes: result.size_bytes,
        image_format: result.image_format,
        image_sha256: result.image_sha256,
    }
}

fn validate_image_format(format: &str) -> Result<String, StorageError> {
    let normalized = format.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "qcow2" | "raw" => Ok(normalized),
        _ => Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "image_format must be 'qcow2' or 'raw'",
        )),
    }
}

fn validate_expected_sha256(sha: &str) -> Result<Option<String>, StorageError> {
    let trimmed = sha.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let normalized = validate_image_sha256(trimmed)?;
    Ok(Some(normalized))
}

fn sanitize_image_name(name: &str, format: &str) -> String {
    let src = name.trim();
    let raw_name = if src.is_empty() {
        format!("uploaded-image.{format}")
    } else {
        src.to_string()
    };
    let mut cleaned: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        cleaned = format!("uploaded-image.{format}");
    }
    if !cleaned
        .to_ascii_lowercase()
        .ends_with(&format!(".{format}"))
    {
        cleaned.push('.');
        cleaned.push_str(format);
    }
    cleaned
}

fn detect_qcow2_magic(data: &[u8]) -> bool {
    data.len() >= 4 && data[0] == b'Q' && data[1] == b'F' && data[2] == b'I' && data[3] == 0xfb
}

fn detect_qcow2_magic_from_file(path: &Path) -> Result<bool, StorageError> {
    let mut f = std::fs::File::open(path).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!("opening {}: {e}", path.display()),
        )
    })?;
    let mut magic = [0u8; 4];
    let read = f.read(&mut magic).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!("reading {}: {e}", path.display()),
        )
    })?;
    Ok(read == 4 && detect_qcow2_magic(&magic))
}

fn upload_image_to_cache(
    image_cache_dir: &Path,
    req: UploadImageRequest,
) -> Result<UploadImageResult, StorageError> {
    let format = validate_image_format(&req.image_format)?;
    let expected_sha = validate_expected_sha256(&req.image_sha256)?;
    if req.image_bytes.is_empty() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "image_bytes is required",
        ));
    }

    // qcow2 has a stable magic header, raw does not.
    if format == "qcow2" && !detect_qcow2_magic(&req.image_bytes) {
        return Err(StorageError::new(
            ErrorKind::FailedPrecondition,
            "uploaded image does not look like qcow2 (missing QFI magic)",
        ));
    }

    std::fs::create_dir_all(image_cache_dir).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!("creating {}: {e}", image_cache_dir.display()),
        )
    })?;

    let base_name = if req.destination_name.trim().is_empty() {
        sanitize_image_name(&req.source_name, &format)
    } else {
        sanitize_image_name(&req.destination_name, &format)
    };
    let destination = image_cache_dir.join(base_name);
    if destination.exists() {
        return Err(StorageError::new(
            ErrorKind::AlreadyExists,
            format!("destination already exists: {}", destination.display()),
        ));
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| StorageError::new(ErrorKind::Internal, format!("system clock error: {e}")))?
        .as_millis();
    let tmp_path = PathBuf::from(format!("{}.upload-{timestamp}.part", destination.display()));
    std::fs::write(&tmp_path, &req.image_bytes).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!("writing {}: {e}", tmp_path.display()),
        )
    })?;

    let computed_sha = sha256sum_file(&tmp_path)?;
    if let Some(expected) = expected_sha {
        if expected != computed_sha {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(StorageError::new(
                ErrorKind::FailedPrecondition,
                format!(
                    "sha256 mismatch for upload (expected {}, got {})",
                    expected, computed_sha
                ),
            ));
        }
    }

    std::fs::rename(&tmp_path, &destination).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!(
                "moving {} to {}: {e}",
                tmp_path.display(),
                destination.display()
            ),
        )
    })?;

    let size_bytes = std::fs::metadata(&destination)
        .map_err(|e| {
            StorageError::new(
                ErrorKind::Internal,
                format!("stat {}: {e}", destination.display()),
            )
        })?
        .len() as i64;

    Ok(UploadImageResult {
        path: destination.display().to_string(),
        size_bytes,
        image_format: format,
        image_sha256: computed_sha,
    })
}

fn upload_image_file_to_cache(
    image_cache_dir: &Path,
    req: UploadImageFromPathRequest,
) -> Result<UploadImageResult, StorageError> {
    let format = validate_image_format(&req.image_format)?;
    let expected_sha = validate_expected_sha256(&req.image_sha256)?;
    let source = PathBuf::from(req.source_file_path.trim());
    if !source.is_absolute() {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "source_file_path must be absolute",
        ));
    }
    if !source.exists() {
        return Err(StorageError::new(
            ErrorKind::NotFound,
            format!("source file not found: {}", source.display()),
        ));
    }
    let source_meta = std::fs::metadata(&source).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!("stat {}: {e}", source.display()),
        )
    })?;
    if source_meta.len() == 0 {
        return Err(StorageError::new(
            ErrorKind::InvalidArgument,
            "source file is empty",
        ));
    }
    if format == "qcow2" && !detect_qcow2_magic_from_file(&source)? {
        return Err(StorageError::new(
            ErrorKind::FailedPrecondition,
            "uploaded image does not look like qcow2 (missing QFI magic)",
        ));
    }

    std::fs::create_dir_all(image_cache_dir).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!("creating {}: {e}", image_cache_dir.display()),
        )
    })?;
    let base_name = if req.destination_name.trim().is_empty() {
        sanitize_image_name(&req.source_name, &format)
    } else {
        sanitize_image_name(&req.destination_name, &format)
    };
    let destination = image_cache_dir.join(base_name);
    if destination.exists() {
        return Err(StorageError::new(
            ErrorKind::AlreadyExists,
            format!("destination already exists: {}", destination.display()),
        ));
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| StorageError::new(ErrorKind::Internal, format!("system clock error: {e}")))?
        .as_millis();
    let tmp_path = PathBuf::from(format!("{}.upload-{timestamp}.part", destination.display()));
    std::fs::copy(&source, &tmp_path).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!(
                "copying {} to {}: {e}",
                source.display(),
                tmp_path.display()
            ),
        )
    })?;
    let computed_sha = sha256sum_file(&tmp_path)?;
    if let Some(expected) = expected_sha {
        if expected != computed_sha {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(StorageError::new(
                ErrorKind::FailedPrecondition,
                format!(
                    "sha256 mismatch for upload (expected {}, got {})",
                    expected, computed_sha
                ),
            ));
        }
    }
    std::fs::rename(&tmp_path, &destination).map_err(|e| {
        StorageError::new(
            ErrorKind::Internal,
            format!(
                "moving {} to {}: {e}",
                tmp_path.display(),
                destination.display()
            ),
        )
    })?;
    let size_bytes = std::fs::metadata(&destination)
        .map_err(|e| {
            StorageError::new(
                ErrorKind::Internal,
                format!("stat {}: {e}", destination.display()),
            )
        })?
        .len() as i64;
    Ok(UploadImageResult {
        path: destination.display().to_string(),
        size_bytes,
        image_format: format,
        image_sha256: computed_sha,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_addr_host_strips_protocol_port_and_nonce() {
        assert_eq!(
            entity_addr_host("192.168.40.103:0/3790053379"),
            "192.168.40.103"
        );
        assert_eq!(entity_addr_host("v1:192.168.40.145:0/42"), "192.168.40.145");
        assert_eq!(entity_addr_host("v2:10.0.0.9:6800/7"), "10.0.0.9");
        assert_eq!(entity_addr_host("[2001:db8::1]:0/5"), "2001:db8::1");
        assert_eq!(entity_addr_host("v1:[fd00::7]:0/5"), "fd00::7");
        assert_eq!(entity_addr_host("10.1.1.1"), "10.1.1.1");
    }

    #[test]
    fn rbd_status_watchers_are_parsed_from_live_output() {
        let json = r#"{"watchers":[{"address":"192.168.40.103:0/3790053379","client":15624,"cookie":94549744340208},{"address":"192.168.40.103:0/3790053379","client":15624,"cookie":1}]}"#;
        assert_eq!(
            parse_rbd_status_watchers(json).unwrap(),
            vec!["192.168.40.103:0/3790053379".to_string()]
        );
        assert!(parse_rbd_status_watchers(r#"{"watchers":[]}"#)
            .unwrap()
            .is_empty());
        assert!(parse_rbd_status_watchers("{}").unwrap().is_empty());
        assert!(parse_rbd_status_watchers("not json").is_err());
    }

    #[test]
    fn rbd_lock_ls_accepts_list_and_map_forms() {
        let list = r#"[{"id":"auto 94549744340208","locker":"client.15624","address":"192.168.40.103:0/3790053379"}]"#;
        let map = r#"{"auto 94549744340208":{"locker":"client.15624","address":"192.168.40.103:0/3790053379"}}"#;
        let expected = vec![RbdLock {
            id: "auto 94549744340208".into(),
            locker: "client.15624".into(),
            address: "192.168.40.103:0/3790053379".into(),
        }];
        assert_eq!(parse_rbd_lock_ls(list).unwrap(), expected);
        assert_eq!(parse_rbd_lock_ls(map).unwrap(), expected);
        assert!(parse_rbd_lock_ls("[]").unwrap().is_empty());
    }

    #[test]
    fn fence_targets_blocklists_only_clients_on_the_fenced_node() {
        let watchers = vec![
            "192.168.40.145:0/11".to_string(),
            "v1:192.168.40.145:0/22".to_string(),
        ];
        let locks = vec![RbdLock {
            id: "auto 1".into(),
            locker: "client.9".into(),
            address: "192.168.40.145:0/11".into(),
        }];
        let hosts = vec!["192.168.40.145".to_string(), "192.168.47.2".to_string()];
        let targets = fence_targets("kcore-vms/img", &watchers, &locks, &hosts).unwrap();
        assert_eq!(
            targets,
            vec!["192.168.40.145:0/11", "v1:192.168.40.145:0/22"]
        );
    }

    #[test]
    fn fence_targets_refuses_when_a_client_elsewhere_has_the_image_open() {
        let watchers = vec![
            "192.168.40.145:0/11".to_string(),
            "192.168.40.103:0/5".to_string(),
        ];
        let hosts = vec!["192.168.40.145".to_string()];
        let err = fence_targets("kcore-vms/img", &watchers, &[], &hosts).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::FailedPrecondition));
        assert!(err.message().contains("192.168.40.103:0/5"), "{err}");
        assert!(err.message().contains("refusing to fence"), "{err}");
    }

    #[test]
    fn fence_targets_with_nobody_watching_is_a_noop() {
        let hosts = vec!["192.168.40.145".to_string()];
        assert!(fence_targets("kcore-vms/img", &[], &[], &hosts)
            .unwrap()
            .is_empty());
        let err = fence_targets("kcore-vms/img", &[], &[], &[]).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
    }

    #[test]
    fn a_down_osd_still_counts_when_the_watcher_list_fails() {
        let down = probe_when_watcher_list_fails("down", "rbd status timed out");
        assert!(down.queried);
        assert!(!down.watcher_from_host);
        assert_eq!(down.osd_state, "down");
        assert!(down.detail.contains("timed out"));
        let up = probe_when_watcher_list_fails("up", "rbd status timed out");
        assert!(!up.queried);
        assert!(!up.watcher_from_host);
        let unknown = probe_when_watcher_list_fails("unknown", "rbd status timed out");
        assert!(!unknown.queried);
    }

    #[test]
    fn plan_fence_adds_a_range_when_nobody_is_watching() {
        let hosts = vec!["192.168.40.145".to_string(), "kcore-node".to_string()];
        let plan = plan_fence("kcore-vms/img", &[], &[], &hosts).unwrap();
        assert_eq!(plan.clients, Vec::<String>::new());
        assert_eq!(plan.ranges, vec!["192.168.40.145/32".to_string()]);
        assert_eq!(plan.host_state, "dead");
    }

    #[test]
    fn plan_fence_marks_an_open_image_isolated_and_covers_ipv6() {
        let watchers = vec!["192.168.40.145:0/11".to_string()];
        let hosts = vec!["192.168.40.145".to_string(), "2001:db8::7".to_string()];
        let plan = plan_fence("kcore-vms/img", &watchers, &[], &hosts).unwrap();
        assert_eq!(plan.clients, vec!["192.168.40.145:0/11".to_string()]);
        assert_eq!(
            plan.ranges,
            vec![
                "192.168.40.145/32".to_string(),
                "2001:db8::7/128".to_string()
            ]
        );
        assert_eq!(plan.host_state, "isolated");
    }

    #[test]
    fn plan_fence_refuses_when_nothing_can_be_blocklisted() {
        let err = plan_fence("kcore-vms/img", &[], &[], &["lost-node".into()]).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::FailedPrecondition));
    }

    #[test]
    fn blocklist_removal_selects_entities_and_ranges() {
        let listing = "\
listed 2 entries
192.168.40.145:0/11 2027-01-01 00:00:00.000000
10.1.1.9:6801/4 2027-01-01 00:00:00.000000
192.168.40.145/32
";
        let hosts = vec!["192.168.40.145".to_string()];
        assert_eq!(
            select_blocklist_removals(listing, &hosts),
            vec![
                "192.168.40.145:0/11".to_string(),
                "192.168.40.145/32".to_string()
            ]
        );
        assert!(is_blocklist_range("192.168.40.145/32"));
        assert!(is_blocklist_range("2001:db8::7/128"));
        assert!(!is_blocklist_range("192.168.40.145:0/11"));
        assert!(!is_blocklist_range("cidr:192.168.40.145:0/32"));
        assert_eq!(
            canonical_blocklist_range("cidr:192.168.40.145:0/32").as_deref(),
            Some("192.168.40.145/32")
        );
    }

    #[test]
    fn blocklist_removal_accepts_tentacle_cidr_ranges() {
        // Ceph 20 prints a range added as `192.168.40.145/32` like this.
        // `range rm` still wants the command form, not the listing token.
        let listing = "\
listed 4 entries
cidr:192.168.40.145:0/32 2026-10-27T15:47:52.961960+0000
cidr:192.168.47.4:0/32 2026-10-27T15:47:53.253734+0000
192.168.40.143:0/303618515 2026-10-21T12:57:27.149030+0000
192.168.40.145/32
";
        let hosts = vec!["192.168.40.145".to_string(), "192.168.47.4".to_string()];
        assert_eq!(
            select_blocklist_removals(listing, &hosts),
            vec![
                "192.168.40.145/32".to_string(),
                "192.168.47.4/32".to_string()
            ]
        );
    }

    #[test]
    fn default_filesystem_adapter_creates_volume_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let image_dir = temp.path().join("images");
        let volume_dir = temp.path().join("volumes");
        let adapter = FilesystemAdapter::new(
            volume_dir.display().to_string(),
            image_dir.display().to_string(),
        );
        let handle = adapter
            .create_volume(CreateVolumeRequest {
                volume_id: "vm-1-root".to_string(),
                storage_class: "filesystem".to_string(),
                size_bytes: 1024 * 1024,
                parameters: HashMap::new(),
                lv_name: String::new(),
            })
            .expect("create volume");
        let meta = std::fs::metadata(&handle).expect("volume exists");
        assert_eq!(meta.len(), 1024 * 1024);
    }

    #[test]
    fn ceph_adapter_rejects_handles_without_pool_prefix() {
        let adapter = CephAdapter {
            pool: "kcore-vms".into(),
            image_cache_dir: PathBuf::from("/var/lib/kcore/images"),
            cache_policy: String::new(),
            image_features: String::new(),
        };
        assert_eq!(adapter.image("kcore-vms/img").unwrap(), "img");
        let err = adapter.image("other/img").expect_err("wrong pool");
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
        let err = adapter
            .delete_volume("wrong-pool/img")
            .expect_err("must fail before rbd");
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
        let err = adapter
            .attach_volume(AttachVolumeRequest {
                backend_handle: "nope/img".into(),
                vm_id: "v1".into(),
                target_device: "/dev/vda".into(),
                bus: "virtio".into(),
            })
            .expect_err("must fail before rbd map");
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
    }

    #[test]
    fn ceph_adapter_create_volume_rejects_invalid_inputs_before_rbd() {
        let adapter = CephAdapter {
            pool: "kcore-vms".into(),
            image_cache_dir: PathBuf::from("/var/lib/kcore/images"),
            cache_policy: String::new(),
            image_features: String::new(),
        };
        let err = adapter
            .create_volume(CreateVolumeRequest {
                volume_id: String::new(),
                storage_class: "ceph".into(),
                size_bytes: 1024,
                parameters: HashMap::new(),
                lv_name: String::new(),
            })
            .expect_err("empty volume id");
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
        let err = adapter
            .create_volume(CreateVolumeRequest {
                volume_id: "ok".into(),
                storage_class: "ceph".into(),
                size_bytes: 0,
                parameters: HashMap::new(),
                lv_name: String::new(),
            })
            .expect_err("zero size");
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
    }

    #[test]
    fn routing_adapter_sends_ceph_class_to_ceph_prefix_check() {
        let cfg = StorageConfig {
            backend: StorageBackendKind::Filesystem,
            ..StorageConfig::default()
        };
        let adapter = from_config(&cfg).expect("router");
        let err = adapter
            .create_volume(CreateVolumeRequest {
                volume_id: String::new(),
                storage_class: "ceph".into(),
                size_bytes: 1024,
                parameters: HashMap::new(),
                lv_name: String::new(),
            })
            .expect_err("invalid before rbd");
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
    }

    #[test]
    fn from_config_builds_ceph_adapter_with_default_and_custom_pool() {
        let default_cfg = StorageConfig {
            backend: StorageBackendKind::Ceph,
            ..StorageConfig::default()
        };
        let adapter = from_config(&default_cfg).expect("ceph adapter");
        let err = adapter
            .delete_volume("kcore-vms/x")
            .expect_err("rbd missing or fails, but prefix accepted");
        // Either Internal (rbd not installed) or similar — must NOT be InvalidArgument.
        assert!(!matches!(err.kind(), ErrorKind::InvalidArgument));

        let custom = StorageConfig {
            backend: StorageBackendKind::Ceph,
            ceph: Some(crate::config::CephConfig {
                pool: "custom-pool".into(),
                cache_policy: String::new(),
                image_features: String::new(),
            }),
            ..StorageConfig::default()
        };
        let adapter = from_config(&custom).expect("custom pool");
        let err = adapter
            .delete_volume("kcore-vms/x")
            .expect_err("wrong pool prefix");
        assert!(matches!(err.kind(), ErrorKind::InvalidArgument));
        let err = adapter
            .delete_volume("custom-pool/x")
            .expect_err("rbd call after valid prefix");
        assert!(!matches!(err.kind(), ErrorKind::InvalidArgument));
    }

    #[test]
    fn destination_path_must_stay_under_cache_dir() {
        let cache = PathBuf::from("/var/lib/kcore/images");
        let err = validate_destination_path("/tmp/bad.raw", &cache).expect_err("must fail");
        assert!(matches!(err.kind, ErrorKind::InvalidArgument));
    }

    #[test]
    fn filesystem_delete_volume_rejects_dotdot_traversal() {
        // Regression: a handle whose lexical prefix is `volume_dir` but
        // contains `..` segments used to pass `Path::starts_with` and
        // delete files outside the volume root. Confirm we now reject
        // both relative and traversal handles before touching disk.
        let temp = tempfile::tempdir().expect("tempdir");
        let image_dir = temp.path().join("images");
        let volume_dir = temp.path().join("volumes");
        std::fs::create_dir_all(&volume_dir).expect("mkdir volumes");
        let adapter = FilesystemAdapter::new(
            volume_dir.display().to_string(),
            image_dir.display().to_string(),
        );

        let traversal = format!("{}/../etc/passwd", volume_dir.display());
        let err = adapter
            .delete_volume(&traversal)
            .expect_err("traversal must be rejected");
        assert!(matches!(err.kind, ErrorKind::InvalidArgument));
        assert!(
            err.message.contains("..") || err.message.contains("traversal"),
            "should mention .., got: {}",
            err.message
        );

        let err = adapter
            .delete_volume("relative.raw")
            .expect_err("relative path must be rejected");
        assert!(matches!(err.kind, ErrorKind::InvalidArgument));

        let err = adapter
            .delete_volume("/etc/passwd")
            .expect_err("path outside volume root must be rejected");
        assert!(matches!(err.kind, ErrorKind::InvalidArgument));

        let err = adapter
            .delete_volume("/var/lib/kcore/volumes/with\0nul")
            .expect_err("NUL must be rejected");
        assert!(matches!(err.kind, ErrorKind::InvalidArgument));
    }

    #[test]
    fn upload_rejects_unsupported_format() {
        let temp = tempfile::tempdir().expect("tempdir");
        let err = upload_image_to_cache(
            temp.path(),
            UploadImageRequest {
                image_bytes: vec![1, 2, 3],
                source_name: "disk.iso".to_string(),
                destination_name: String::new(),
                image_format: "iso".to_string(),
                image_sha256: String::new(),
            },
        )
        .expect_err("unsupported format should fail");
        assert!(matches!(err.kind, ErrorKind::InvalidArgument));
    }

    #[test]
    fn upload_rejects_invalid_qcow2_magic() {
        let temp = tempfile::tempdir().expect("tempdir");
        let err = upload_image_to_cache(
            temp.path(),
            UploadImageRequest {
                image_bytes: vec![0, 1, 2, 3, 4],
                source_name: "disk.qcow2".to_string(),
                destination_name: String::new(),
                image_format: "qcow2".to_string(),
                image_sha256: String::new(),
            },
        )
        .expect_err("invalid qcow2 should fail");
        assert!(matches!(err.kind, ErrorKind::FailedPrecondition));
    }

    #[test]
    fn upload_sanitizes_destination_name_under_cache_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let result = upload_image_to_cache(
            temp.path(),
            UploadImageRequest {
                image_bytes: vec![9, 8, 7, 6],
                source_name: "disk.raw".to_string(),
                destination_name: "../escape.raw".to_string(),
                image_format: "raw".to_string(),
                image_sha256: String::new(),
            },
        )
        .expect("upload should succeed");
        let uploaded = PathBuf::from(&result.path);
        assert!(uploaded.starts_with(temp.path()));
        assert!(uploaded.exists());
        assert!(!result.path.contains("/../"));
    }

    #[test]
    fn upload_from_path_handles_qcow2_magic_and_sha() {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("ubuntu.qcow2");
        let cache_dir = temp.path().join("cache");
        let mut content = Vec::from([b'Q', b'F', b'I', 0xfb]);
        content.extend_from_slice(&[1, 2, 3, 4]);
        std::fs::write(&src, &content).expect("write src");
        let expected = sha256sum_file(&src).expect("sha");
        let result = upload_image_file_to_cache(
            &cache_dir,
            UploadImageFromPathRequest {
                source_file_path: src.display().to_string(),
                source_name: "ubuntu.qcow2".to_string(),
                destination_name: String::new(),
                image_format: "qcow2".to_string(),
                image_sha256: expected.clone(),
            },
        )
        .expect("upload from path");
        assert_eq!(result.image_format, "qcow2");
        assert_eq!(result.image_sha256, expected);
        assert!(PathBuf::from(result.path).exists());
    }

    /// Lab flow: guest marker at t0 → protected snap → clone child (no real Ceph).
    #[test]
    fn snap_protect_then_clone_rbd_argv_order_matches_marker_semantics() {
        let parent = "kcore-vms/kcore-vol-deadbeef";
        let snap = "s1";
        let snap_plan = rbd_snapshot_command_plan(parent, snap, true).expect("snap plan");
        assert_eq!(snap_plan.len(), 2);
        assert_eq!(snap_plan[0][2], "create");
        assert_eq!(snap_plan[0][3], format!("{parent}@{snap}"));
        assert_eq!(snap_plan[1][2], "protect");

        let (child, clone_plan) =
            rbd_clone_command_plan(parent, snap, "kcore-vol-clone01").expect("clone plan");
        assert_eq!(child, "kcore-vms/kcore-vol-clone01");
        assert_eq!(clone_plan[0][1], "clone");
        assert_eq!(clone_plan[0][2], format!("{parent}@{snap}"));
        assert_eq!(clone_plan[0][3], child);

        let del_blocked = rbd_delete_snapshot_command_plan(parent, snap, true).expect("del");
        assert_eq!(del_blocked[0][2], "unprotect");
        assert_eq!(del_blocked[1][2], "rm");
    }

    #[test]
    fn unprotect_error_names_the_trash_child() {
        let stderr = "librbd::SnapshotUnprotectRequest: cannot unprotect: at least 1 child(ren) [2bc7e8c2c10bf] in pool 'kcore-vms'\nrbd: unprotecting snap failed: (16) Device or resource busy";
        assert_eq!(
            unprotect_child_ids(stderr),
            vec!["2bc7e8c2c10bf".to_string()]
        );
        assert!(unprotect_child_ids("rbd: snap is protected").is_empty());
    }

    fn ensure_image_keeps_existing_file_when_hash_diverged() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_dir = temp.path().join("images");
        std::fs::create_dir_all(&cache_dir).expect("create cache dir");

        let destination = cache_dir.join("existing.qcow2");
        std::fs::write(&destination, b"mutated-vm-disk").expect("write destination");
        let original_contents = std::fs::read(&destination).expect("read before ensure");
        let original_size = std::fs::metadata(&destination).expect("stat before").len() as i64;

        // Deliberately provide a valid but different SHA and an invalid URL host.
        // The implementation should not delete/re-download because the destination
        // already exists.
        let result = ensure_image_cached(
            &cache_dir,
            EnsureImageRequest {
                image_url: "https://example.invalid/base.qcow2".to_string(),
                image_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
                destination_path: destination.display().to_string(),
            },
        )
        .expect("existing image should be preserved");

        assert_eq!(result.path, destination.display().to_string());
        assert_eq!(result.size_bytes, original_size);
        assert!(result.cached);
        assert!(!result.downloaded);
        let after_contents = std::fs::read(&destination).expect("read after ensure");
        assert_eq!(after_contents, original_contents);
    }
}

/// Property-based tests (Phase 2) — name & SHA sanitizers.
#[cfg(test)]
mod proptests {
    use super::{
        sanitize_image_name, sanitize_volume_name, validate_destination_path,
        validate_image_sha256, validate_image_url,
    };
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 2_000,
            .. ProptestConfig::default()
        })]

        /// `sanitize_volume_name` is total (no panic), produces only
        /// chars in `[A-Za-z0-9_-]`, and falls back to `"volume"` when
        /// the input would otherwise sanitize to an empty string.
        #[test]
        fn sanitize_volume_name_charset(s in ".{0,32}") {
            let out = sanitize_volume_name(&s);
            prop_assert!(!out.is_empty());
            for c in out.chars() {
                prop_assert!(c.is_ascii_alphanumeric() || c == '-' || c == '_');
            }
            // If the input is empty OR contains only characters that
            // would all be replaced with `-`, the implementation falls
            // back to `"volume"` only when input was empty (per code).
            if s.is_empty() {
                prop_assert_eq!(out, "volume");
            }
        }

        /// `sanitize_volume_name` is **idempotent**: applying it twice
        /// is the same as applying it once.
        #[test]
        fn sanitize_volume_name_is_idempotent(s in ".{0,32}") {
            let once = sanitize_volume_name(&s);
            let twice = sanitize_volume_name(&once);
            prop_assert_eq!(once, twice);
        }

        /// `sanitize_image_name` always produces a name that ends with
        /// `.{format}` (lowercased compared) and contains only safe
        /// chars. Critical because the result becomes a host path.
        #[test]
        fn sanitize_image_name_ends_with_format(
            name in ".{0,32}",
            format in prop::sample::select(vec!["raw", "qcow2"]),
        ) {
            let out = sanitize_image_name(&name, format);
            prop_assert!(!out.is_empty());
            prop_assert!(
                out.to_ascii_lowercase().ends_with(&format!(".{format}")),
                "name {out:?} does not end with .{format}"
            );
            for c in out.chars() {
                prop_assert!(
                    c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_',
                    "unsafe char {c:?} in {out:?}"
                );
            }
        }

        /// `validate_image_sha256`: same predicate as the controller's
        /// version (length-64 lowercased hex).
        #[test]
        fn validate_image_sha256_acceptance_matches_predicate(s in ".{0,80}") {
            let normalized = s.trim().to_ascii_lowercase();
            let predicate = normalized.len() == 64
                && normalized.chars().all(|c| c.is_ascii_hexdigit());
            let result = validate_image_sha256(&s);
            prop_assert_eq!(result.is_ok(), predicate);
        }

        /// `validate_image_url`: accepts iff trimmed and starts with
        /// `https://`.
        #[test]
        fn validate_image_url_requires_https(s in ".{0,64}") {
            let trimmed = s.trim();
            let predicate = !trimmed.is_empty() && trimmed.starts_with("https://");
            prop_assert_eq!(validate_image_url(&s).is_ok(), predicate);
        }

        /// `validate_destination_path`: any accepted path is absolute,
        /// under `image_cache_dir`, and contains no `..` traversal.
        /// This is the security-critical post-condition.
        #[test]
        fn validate_destination_path_acceptance_implies_safety(s in ".{0,128}") {
            let root = std::path::Path::new("/var/lib/kcore/images");
            if let Ok(p) = validate_destination_path(&s, root) {
                prop_assert!(p.is_absolute());
                prop_assert!(p.starts_with(root));
                prop_assert!(!p.to_string_lossy().contains(".."));
            }
        }
    }
}
