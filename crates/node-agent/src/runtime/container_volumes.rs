//! Container volume provisioning, metadata persistence, and deletion.
//!
//! Supports `filesystem` (with enforced XFS `pquota` / ext4 `prjquota` project
//! quotas when `size_bytes > 0`), `lvm` (reusing the node's `LvmAdapter` and
//! `lvm_ops`), and `zfs` (creating a quota-enforced dataset under the
//! configured pool/prefix and reusing `ZfsAdapter` for destruction).

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use tonic::Status;

use crate::config::{StorageBackendKind, StorageConfig};
use crate::path_safety;
use crate::storage::{self, CreateVolumeRequest};

pub const VOLUME_METADATA_FILE: &str = ".kcore-volume.json";
const KNOWN_BACKENDS: &[&str] = &["filesystem", "lvm", "zfs"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMetadata {
    pub container_name: String,
    pub volume_name: String,
    pub backend: String,
    pub size_bytes: i64,
    pub host_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaFsKind {
    Xfs,
    Ext4,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsQuotaInfo {
    pub fs_kind: QuotaFsKind,
    pub mount_root: String,
}

/// External storage operations isolated behind a trait for unit testing.
#[allow(clippy::result_large_err)]
pub trait VolumeOps {
    fn probe_fs_quota_support(&self, path: &Path) -> Result<FsQuotaInfo, Status>;
    fn apply_fs_quota(
        &self,
        info: &FsQuotaInfo,
        host_dir: &Path,
        project_id: u32,
        size_bytes: i64,
    ) -> Result<(), Status>;
    fn create_lvm_volume(
        &self,
        cfg: &StorageConfig,
        volume_id: &str,
        size_bytes: i64,
        host_dir: &Path,
    ) -> Result<String, Status>;
    fn delete_lvm_volume(
        &self,
        cfg: &StorageConfig,
        handle: &str,
        host_dir: &Path,
    ) -> Result<(), Status>;
    fn create_zfs_dataset(
        &self,
        cfg: &StorageConfig,
        volume_id: &str,
        size_bytes: i64,
        host_dir: &Path,
    ) -> Result<String, Status>;
    fn delete_zfs_dataset(
        &self,
        cfg: &StorageConfig,
        handle: &str,
        host_dir: &Path,
    ) -> Result<(), Status>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemVolumeOps;

impl VolumeOps for SystemVolumeOps {
    fn probe_fs_quota_support(&self, path: &Path) -> Result<FsQuotaInfo, Status> {
        let probe_path = nearest_existing_ancestor(path);
        let output = Command::new("findmnt")
            .args([
                "-n",
                "-o",
                "FSTYPE,TARGET,OPTIONS",
                "-T",
                &probe_path.display().to_string(),
            ])
            .output()
            .map_err(|e| {
                Status::failed_precondition(format!(
                    "cannot verify filesystem project quota support (findmnt unavailable): {e}"
                ))
            })?;
        if !output.status.success() {
            return Err(Status::failed_precondition(format!(
                "findmnt failed for {}: {}",
                probe_path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_findmnt_quota_info(&stdout)
    }

    fn apply_fs_quota(
        &self,
        info: &FsQuotaInfo,
        host_dir: &Path,
        project_id: u32,
        size_bytes: i64,
    ) -> Result<(), Status> {
        let host_str = host_dir.display().to_string();
        match info.fs_kind {
            QuotaFsKind::Xfs => {
                let proj_cmd = format!("project -s -p {host_str} {project_id}");
                let limit_cmd = format!("limit -p bhard={size_bytes} {project_id}");
                run_checked(
                    "xfs_quota",
                    &["-x", "-c", &proj_cmd, "-c", &limit_cmd, &info.mount_root],
                )
            }
            QuotaFsKind::Ext4 => {
                run_checked("chattr", &["+P", "-p", &project_id.to_string(), &host_str])?;
                let blocks_1k = bytes_to_1k_blocks(size_bytes)?;
                run_checked(
                    "setquota",
                    &[
                        "-P",
                        &project_id.to_string(),
                        "0",
                        &blocks_1k.to_string(),
                        "0",
                        "0",
                        &info.mount_root,
                    ],
                )
            }
        }
    }

    fn create_lvm_volume(
        &self,
        cfg: &StorageConfig,
        volume_id: &str,
        size_bytes: i64,
        host_dir: &Path,
    ) -> Result<String, Status> {
        let lvm_cfg = cfg.lvm.as_ref().ok_or_else(|| {
            Status::failed_precondition("LVM storage is not configured on this node")
        })?;
        if size_bytes <= 0 {
            return Err(Status::invalid_argument(
                "LVM container volume requires size_bytes > 0",
            ));
        }
        let mut adapter_cfg = cfg.clone();
        adapter_cfg.backend = StorageBackendKind::Lvm;
        let adapter = storage::from_config(&adapter_cfg).map_err(Status::from)?;
        let device = adapter
            .create_volume(CreateVolumeRequest {
                volume_id: volume_id.to_string(),
                storage_class: "lvm".to_string(),
                size_bytes,
                parameters: HashMap::new(),
                lv_name: String::new(),
            })
            .map_err(Status::from)?;

        let host_str = host_dir.display().to_string();
        if let Err(e) = crate::lvm_ops::format_volume(&lvm_cfg.vg_name, &device, "ext4", false) {
            let _ = adapter.delete_volume(&device);
            return Err(lvm_err_to_status(e));
        }
        if let Err(e) =
            crate::lvm_ops::mount_volume(&lvm_cfg.vg_name, &device, &host_str, "ext4", false)
        {
            let _ = adapter.delete_volume(&device);
            return Err(lvm_err_to_status(e));
        }
        Ok(device)
    }

    fn delete_lvm_volume(
        &self,
        cfg: &StorageConfig,
        handle: &str,
        host_dir: &Path,
    ) -> Result<(), Status> {
        let _ = crate::lvm_ops::unmount_volume(&host_dir.display().to_string(), false)
            .map_err(lvm_err_to_status)?;
        let mut adapter_cfg = cfg.clone();
        adapter_cfg.backend = StorageBackendKind::Lvm;
        let adapter = storage::from_config(&adapter_cfg).map_err(Status::from)?;
        adapter.delete_volume(handle).map_err(Status::from)?;
        if host_dir.exists() {
            let _ = std::fs::remove_dir_all(host_dir);
        }
        Ok(())
    }

    fn create_zfs_dataset(
        &self,
        cfg: &StorageConfig,
        volume_id: &str,
        size_bytes: i64,
        host_dir: &Path,
    ) -> Result<String, Status> {
        let zfs_cfg = cfg.zfs.as_ref().ok_or_else(|| {
            Status::failed_precondition("ZFS storage is not configured on this node")
        })?;
        let dataset = crate::zfs_ops::dataset_name(
            &zfs_cfg.pool_name,
            &zfs_cfg.dataset_prefix,
            volume_id,
            "",
        )
        .map_err(lvm_err_to_status)?;

        std::fs::create_dir_all(host_dir).map_err(|e| {
            Status::internal(format!(
                "creating ZFS mountpoint {}: {e}",
                host_dir.display()
            ))
        })?;

        let mount_opt = format!("mountpoint={}", host_dir.display());
        let mut args = vec!["create", "-o", &mount_opt];
        let quota_opt;
        if size_bytes > 0 {
            quota_opt = format!("quota={size_bytes}");
            args.push("-o");
            args.push(&quota_opt);
        }
        args.push(&dataset);
        run_checked("zfs", &args)?;
        Ok(dataset)
    }

    fn delete_zfs_dataset(
        &self,
        cfg: &StorageConfig,
        handle: &str,
        host_dir: &Path,
    ) -> Result<(), Status> {
        let mut adapter_cfg = cfg.clone();
        adapter_cfg.backend = StorageBackendKind::Zfs;
        let adapter = storage::from_config(&adapter_cfg).map_err(Status::from)?;
        adapter.delete_volume(handle).map_err(Status::from)?;
        if host_dir.exists() {
            let _ = std::fs::remove_dir_all(host_dir);
        }
        Ok(())
    }
}

#[allow(clippy::result_large_err)]
fn run_checked(program: &str, args: &[&str]) -> Result<(), Status> {
    let output = Command::new(program).args(args).output().map_err(|e| {
        Status::failed_precondition(format!("running {program} {}: {e}", args.join(" ")))
    })?;
    if !output.status.success() {
        return Err(Status::failed_precondition(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn lvm_err_to_status(err: crate::lvm_ops::LvmOpError) -> Status {
    match err.kind {
        crate::lvm_ops::Kind::InvalidArgument => Status::invalid_argument(err.message),
        crate::lvm_ops::Kind::FailedPrecondition => Status::failed_precondition(err.message),
        crate::lvm_ops::Kind::Internal => Status::internal(err.message),
    }
}

fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        if let Some(parent) = cur.parent() {
            cur = parent.to_path_buf();
        } else {
            return PathBuf::from("/");
        }
    }
    cur
}

/// Parse `findmnt -n -o FSTYPE,TARGET,OPTIONS -T <path>` output and verify
/// that the filesystem supports enforced project quotas.
#[allow(clippy::result_large_err)]
pub fn parse_findmnt_quota_info(stdout: &str) -> Result<FsQuotaInfo, Status> {
    let line = stdout
        .lines()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| {
            Status::failed_precondition(
                "could not determine filesystem mount options for project quota enforcement",
            )
        })?;
    let mut parts = line.split_whitespace();
    let fstype = parts.next().unwrap_or("").to_ascii_lowercase();
    let mount_root = parts.next().unwrap_or("").to_string();
    let options = parts.next().unwrap_or("");
    let opts: Vec<&str> = options.split(',').collect();

    if mount_root.is_empty() {
        return Err(Status::failed_precondition(
            "could not determine mount root for project quota enforcement",
        ));
    }

    match fstype.as_str() {
        "xfs" => {
            let has_pquota = opts.iter().any(|o| *o == "pquota" || *o == "prjquota");
            let disabled = opts.iter().any(|o| *o == "nopquota");
            if has_pquota && !disabled {
                Ok(FsQuotaInfo {
                    fs_kind: QuotaFsKind::Xfs,
                    mount_root,
                })
            } else {
                Err(Status::failed_precondition(format!(
                    "XFS at {mount_root} is not mounted with pquota/prjquota; cannot enforce filesystem volume size"
                )))
            }
        }
        "ext4" => {
            if opts.iter().any(|o| *o == "prjquota") {
                Ok(FsQuotaInfo {
                    fs_kind: QuotaFsKind::Ext4,
                    mount_root,
                })
            } else {
                Err(Status::failed_precondition(format!(
                    "ext4 at {mount_root} is not mounted with prjquota; cannot enforce filesystem volume size"
                )))
            }
        }
        other => Err(Status::failed_precondition(format!(
            "filesystem '{other}' at {mount_root} does not support enforced project quotas (requires XFS with pquota or ext4 with prjquota)"
        ))),
    }
}

/// Convert a positive byte count to 1 KiB blocks (rounding up) for `setquota`.
#[allow(clippy::result_large_err)]
pub fn bytes_to_1k_blocks(size_bytes: i64) -> Result<u64, Status> {
    if size_bytes <= 0 {
        return Err(Status::invalid_argument("size_bytes must be positive"));
    }
    let bytes = size_bytes as u64;
    Ok(bytes.div_ceil(1024))
}

/// Deterministic non-zero project ID derived from `(container_name, volume_name)`.
pub fn project_id_for_volume(container_name: &str, volume_name: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for b in container_name
        .as_bytes()
        .iter()
        .chain(std::iter::once(&b':'))
        .chain(volume_name.as_bytes())
    {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(16_777_619);
    }
    10_000 + (hash % 2_000_000_000)
}

#[allow(clippy::result_large_err)]
pub fn validate_volume_segment(raw: &str, field: &str) -> Result<String, Status> {
    let clean = raw.trim();
    if clean.is_empty() || clean.starts_with('.') {
        return Err(Status::invalid_argument(format!(
            "invalid {field} '{clean}'"
        )));
    }
    path_safety::validate_safe_segment(clean, field)
        .map_err(|e| Status::invalid_argument(format!("invalid {field} '{clean}': {e}")))?;
    Ok(clean.to_string())
}

#[allow(clippy::result_large_err)]
pub fn validate_mount_target(mount_target: &str) -> Result<String, Status> {
    let target = if mount_target.trim().is_empty() {
        "/data".to_string()
    } else {
        mount_target.trim().to_string()
    };
    if !target.starts_with('/') {
        return Err(Status::invalid_argument(format!(
            "container mount_target '{target}' must be an absolute path"
        )));
    }
    if target.contains('\0') {
        return Err(Status::invalid_argument(
            "container mount_target contains NUL byte",
        ));
    }
    Ok(target)
}

#[allow(clippy::result_large_err)]
pub fn volume_host_dir(
    base_dir: &Path,
    backend: &str,
    volume_name: &str,
) -> Result<PathBuf, Status> {
    let backend = validate_volume_segment(backend, "storage_backend")?;
    if !KNOWN_BACKENDS.contains(&backend.as_str()) {
        return Err(Status::invalid_argument(format!(
            "unsupported container storage_backend '{backend}'"
        )));
    }
    let vol = validate_volume_segment(volume_name, "volume_name")?;
    Ok(base_dir.join(backend).join(vol))
}

#[allow(clippy::result_large_err)]
pub fn write_volume_metadata(host_dir: &Path, meta: &VolumeMetadata) -> Result<PathBuf, Status> {
    let path = host_dir.join(VOLUME_METADATA_FILE);
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| Status::internal(format!("serializing volume metadata: {e}")))?;
    std::fs::write(&path, json).map_err(|e| {
        Status::internal(format!("writing volume metadata {}: {e}", path.display()))
    })?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
        Status::internal(format!(
            "setting permissions on volume metadata {}: {e}",
            path.display()
        ))
    })?;
    Ok(path)
}

#[allow(clippy::result_large_err)]
pub fn read_volume_metadata(host_dir: &Path) -> Result<Option<VolumeMetadata>, Status> {
    let path = host_dir.join(VOLUME_METADATA_FILE);
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).map_err(|e| {
        Status::internal(format!("reading volume metadata {}: {e}", path.display()))
    })?;
    let meta: VolumeMetadata = serde_json::from_str(&text).map_err(|e| {
        Status::internal(format!("parsing volume metadata {}: {e}", path.display()))
    })?;
    Ok(Some(meta))
}

/// Prepare a single container volume mount using the given `StorageConfig` and
/// `VolumeOps`. Returns `Ok(None)` when `storage_backend` is empty.
#[allow(clippy::result_large_err)]
pub fn prepare_volume_mount(
    cfg: &StorageConfig,
    ops: &dyn VolumeOps,
    container_name: &str,
    volume_name: &str,
    storage_backend: &str,
    storage_size_bytes: i64,
    mount_target: &str,
) -> Result<Option<(String, String)>, Status> {
    let backend = storage_backend.trim().to_ascii_lowercase();
    if backend.is_empty() {
        return Ok(None);
    }
    if !KNOWN_BACKENDS.contains(&backend.as_str()) {
        return Err(Status::invalid_argument(format!(
            "unsupported container storage_backend '{backend}'"
        )));
    }
    if storage_size_bytes < 0 {
        return Err(Status::invalid_argument(
            "storage_size_bytes must not be negative",
        ));
    }

    let clean_container = validate_volume_segment(container_name, "container_name")?;
    let clean_volume = validate_volume_segment(volume_name, "volume_name")?;
    let target = validate_mount_target(mount_target)?;

    let base_dir = Path::new(&cfg.filesystem_volume_dir);
    let host_dir = volume_host_dir(base_dir, &backend, &clean_volume)?;

    let mut backend_handle: Option<String> = None;
    let mut project_id: Option<u32> = None;

    match backend.as_str() {
        "filesystem" => {
            if storage_size_bytes > 0 {
                // Verify project quota support BEFORE creating the volume directory.
                let quota_info = ops.probe_fs_quota_support(&host_dir)?;
                let pid = project_id_for_volume(&clean_container, &clean_volume);
                std::fs::create_dir_all(&host_dir).map_err(|e| {
                    Status::internal(format!(
                        "creating container volume dir {}: {e}",
                        host_dir.display()
                    ))
                })?;
                if let Err(err) =
                    ops.apply_fs_quota(&quota_info, &host_dir, pid, storage_size_bytes)
                {
                    let _ = std::fs::remove_dir_all(&host_dir);
                    return Err(err);
                }
                project_id = Some(pid);
            } else {
                std::fs::create_dir_all(&host_dir).map_err(|e| {
                    Status::internal(format!(
                        "creating container volume dir {}: {e}",
                        host_dir.display()
                    ))
                })?;
            }
        }
        "lvm" => {
            let handle =
                ops.create_lvm_volume(cfg, &clean_volume, storage_size_bytes, &host_dir)?;
            backend_handle = Some(handle);
        }
        "zfs" => {
            let handle =
                ops.create_zfs_dataset(cfg, &clean_volume, storage_size_bytes, &host_dir)?;
            backend_handle = Some(handle);
        }
        _ => unreachable!(),
    }

    let meta = VolumeMetadata {
        container_name: clean_container,
        volume_name: clean_volume,
        backend,
        size_bytes: storage_size_bytes,
        host_path: host_dir.display().to_string(),
        backend_handle,
        project_id,
    };
    write_volume_metadata(&host_dir, &meta)?;

    Ok(Some((host_dir.display().to_string(), target)))
}

/// Delete all volumes owned by `container_name` under `cfg.filesystem_volume_dir`.
/// Only removes a volume after confirming its `.kcore-volume.json` metadata
/// matches `container_name` and `host_path`.
#[allow(clippy::result_large_err)]
pub fn delete_container_volumes(
    cfg: &StorageConfig,
    ops: &dyn VolumeOps,
    container_name: &str,
) -> Result<usize, Status> {
    let clean_container = validate_volume_segment(container_name, "container_name")?;
    let base_dir = Path::new(&cfg.filesystem_volume_dir);
    let mut deleted = 0usize;

    for backend in KNOWN_BACKENDS {
        let backend_dir = base_dir.join(backend);
        let Ok(entries) = std::fs::read_dir(&backend_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Ok(Some(meta)) = read_volume_metadata(&path) else {
                continue;
            };
            if meta.container_name != clean_container {
                continue;
            }
            if meta.backend != *backend || meta.host_path != path.display().to_string() {
                continue;
            }
            match meta.backend.as_str() {
                "filesystem" => {
                    std::fs::remove_dir_all(&path).map_err(|e| {
                        Status::internal(format!(
                            "removing filesystem container volume {}: {e}",
                            path.display()
                        ))
                    })?;
                }
                "lvm" => {
                    let handle = meta.backend_handle.as_deref().ok_or_else(|| {
                        Status::internal(format!(
                            "LVM volume metadata at {} is missing backend_handle",
                            path.display()
                        ))
                    })?;
                    ops.delete_lvm_volume(cfg, handle, &path)?;
                }
                "zfs" => {
                    let handle = meta.backend_handle.as_deref().ok_or_else(|| {
                        Status::internal(format!(
                            "ZFS volume metadata at {} is missing backend_handle",
                            path.display()
                        ))
                    })?;
                    ops.delete_zfs_dataset(cfg, handle, &path)?;
                }
                _ => continue,
            }
            deleted += 1;
        }
    }

    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::config::{LvmConfig, ZfsConfig};

    struct FakeVolumeOps {
        quota_probe: Result<FsQuotaInfo, String>,
        quota_apply_err: Option<String>,
        created_lvm: RefCell<Vec<(String, i64, PathBuf)>>,
        deleted_lvm: RefCell<Vec<(String, PathBuf)>>,
        created_zfs: RefCell<Vec<(String, i64, PathBuf)>>,
        deleted_zfs: RefCell<Vec<(String, PathBuf)>>,
        applied_quotas: RefCell<Vec<(PathBuf, u32, i64)>>,
    }

    impl FakeVolumeOps {
        fn with_xfs_quota() -> Self {
            Self {
                quota_probe: Ok(FsQuotaInfo {
                    fs_kind: QuotaFsKind::Xfs,
                    mount_root: "/var/lib/kcore".into(),
                }),
                quota_apply_err: None,
                created_lvm: RefCell::new(Vec::new()),
                deleted_lvm: RefCell::new(Vec::new()),
                created_zfs: RefCell::new(Vec::new()),
                deleted_zfs: RefCell::new(Vec::new()),
                applied_quotas: RefCell::new(Vec::new()),
            }
        }

        fn unsupported_quota() -> Self {
            Self {
                quota_probe: Err("no pquota".into()),
                ..Self::with_xfs_quota()
            }
        }
    }

    impl VolumeOps for FakeVolumeOps {
        fn probe_fs_quota_support(&self, _path: &Path) -> Result<FsQuotaInfo, Status> {
            self.quota_probe
                .clone()
                .map_err(Status::failed_precondition)
        }

        fn apply_fs_quota(
            &self,
            _info: &FsQuotaInfo,
            host_dir: &Path,
            project_id: u32,
            size_bytes: i64,
        ) -> Result<(), Status> {
            if let Some(err) = &self.quota_apply_err {
                return Err(Status::failed_precondition(err.clone()));
            }
            self.applied_quotas
                .borrow_mut()
                .push((host_dir.to_path_buf(), project_id, size_bytes));
            Ok(())
        }

        fn create_lvm_volume(
            &self,
            cfg: &StorageConfig,
            volume_id: &str,
            size_bytes: i64,
            host_dir: &Path,
        ) -> Result<String, Status> {
            let lvm = cfg.lvm.as_ref().ok_or_else(|| {
                Status::failed_precondition("LVM storage is not configured on this node")
            })?;
            std::fs::create_dir_all(host_dir).unwrap();
            self.created_lvm.borrow_mut().push((
                volume_id.to_string(),
                size_bytes,
                host_dir.to_path_buf(),
            ));
            Ok(format!(
                "/dev/{}/{}{}",
                lvm.vg_name, lvm.lv_prefix, volume_id
            ))
        }

        fn delete_lvm_volume(
            &self,
            _cfg: &StorageConfig,
            handle: &str,
            host_dir: &Path,
        ) -> Result<(), Status> {
            self.deleted_lvm
                .borrow_mut()
                .push((handle.to_string(), host_dir.to_path_buf()));
            if host_dir.exists() {
                let _ = std::fs::remove_dir_all(host_dir);
            }
            Ok(())
        }

        fn create_zfs_dataset(
            &self,
            cfg: &StorageConfig,
            volume_id: &str,
            size_bytes: i64,
            host_dir: &Path,
        ) -> Result<String, Status> {
            let zfs = cfg.zfs.as_ref().ok_or_else(|| {
                Status::failed_precondition("ZFS storage is not configured on this node")
            })?;
            std::fs::create_dir_all(host_dir).unwrap();
            self.created_zfs.borrow_mut().push((
                volume_id.to_string(),
                size_bytes,
                host_dir.to_path_buf(),
            ));
            Ok(format!(
                "{}/{}{}",
                zfs.pool_name, zfs.dataset_prefix, volume_id
            ))
        }

        fn delete_zfs_dataset(
            &self,
            _cfg: &StorageConfig,
            handle: &str,
            host_dir: &Path,
        ) -> Result<(), Status> {
            self.deleted_zfs
                .borrow_mut()
                .push((handle.to_string(), host_dir.to_path_buf()));
            if host_dir.exists() {
                let _ = std::fs::remove_dir_all(host_dir);
            }
            Ok(())
        }
    }

    fn test_cfg(base_dir: &Path) -> StorageConfig {
        StorageConfig {
            backend: StorageBackendKind::Filesystem,
            image_cache_dir: base_dir.join("images").display().to_string(),
            filesystem_volume_dir: base_dir.display().to_string(),
            lvm: Some(LvmConfig {
                vg_name: "vg_kcore".into(),
                lv_prefix: "kcore-".into(),
            }),
            zfs: Some(ZfsConfig {
                pool_name: "tank0".into(),
                dataset_prefix: "kcore-".into(),
            }),
            ceph: None,
        }
    }

    #[test]
    fn parse_findmnt_quota_info_accepts_xfs_pquota_and_ext4_prjquota() {
        let xfs = parse_findmnt_quota_info("xfs /var/lib/kcore rw,relatime,attr2,pquota\n")
            .expect("xfs pquota");
        assert_eq!(xfs.fs_kind, QuotaFsKind::Xfs);
        assert_eq!(xfs.mount_root, "/var/lib/kcore");

        let ext4 =
            parse_findmnt_quota_info("ext4 /data rw,relatime,prjquota\n").expect("ext4 prjquota");
        assert_eq!(ext4.fs_kind, QuotaFsKind::Ext4);
        assert_eq!(ext4.mount_root, "/data");
    }

    #[test]
    fn parse_findmnt_quota_info_rejects_unsupported_filesystems_and_missing_options() {
        for sample in [
            "xfs /var/lib/kcore rw,relatime,noquota\n",
            "xfs /var/lib/kcore rw,pquota,nopquota\n",
            "ext4 /var/lib/kcore rw,relatime\n",
            "tmpfs /tmp rw,nosuid\n",
            "",
        ] {
            let err = parse_findmnt_quota_info(sample).expect_err("must reject");
            assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        }
    }

    #[test]
    fn bytes_to_1k_blocks_rounds_up_and_rejects_non_positive() {
        assert_eq!(bytes_to_1k_blocks(1).unwrap(), 1);
        assert_eq!(bytes_to_1k_blocks(1024).unwrap(), 1);
        assert_eq!(bytes_to_1k_blocks(1025).unwrap(), 2);
        assert!(bytes_to_1k_blocks(0).is_err());
        assert!(bytes_to_1k_blocks(-5).is_err());
    }

    #[test]
    fn filesystem_volume_refuses_creation_when_quota_unsupported() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_cfg(tmp.path());
        let ops = FakeVolumeOps::unsupported_quota();

        let err = prepare_volume_mount(
            &cfg,
            &ops,
            "web",
            "web-data",
            "filesystem",
            1024 * 1024,
            "/data",
        )
        .expect_err("must fail precondition");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);

        let host_dir = tmp.path().join("filesystem").join("web-data");
        assert!(
            !host_dir.exists(),
            "volume directory must not be created when quota is unsupported"
        );
    }

    #[test]
    fn filesystem_volume_enforces_quota_and_persists_0600_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_cfg(tmp.path());
        let ops = FakeVolumeOps::with_xfs_quota();

        let (host, target) = prepare_volume_mount(
            &cfg,
            &ops,
            "web",
            "web-data",
            "filesystem",
            5 * 1024 * 1024,
            "/data",
        )
        .unwrap()
        .unwrap();
        assert_eq!(target, "/data");
        assert_eq!(ops.applied_quotas.borrow().len(), 1);

        let host_dir = PathBuf::from(&host);
        let meta = read_volume_metadata(&host_dir).unwrap().unwrap();
        assert_eq!(meta.container_name, "web");
        assert_eq!(meta.volume_name, "web-data");
        assert_eq!(meta.backend, "filesystem");
        assert_eq!(meta.size_bytes, 5 * 1024 * 1024);
        assert_eq!(meta.host_path, host);
        assert!(meta.project_id.is_some());

        let mode = std::fs::metadata(host_dir.join(VOLUME_METADATA_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn delete_container_volumes_removes_only_owned_volumes_across_backends() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_cfg(tmp.path());
        let ops = FakeVolumeOps::with_xfs_quota();

        // Create volumes for "app-a" across filesystem, lvm, and zfs.
        let (fs_a, _) = prepare_volume_mount(&cfg, &ops, "app-a", "a-fs", "filesystem", 0, "/fs")
            .unwrap()
            .unwrap();
        let (lvm_a, _) =
            prepare_volume_mount(&cfg, &ops, "app-a", "a-lvm", "lvm", 1024 * 1024, "/lvm")
                .unwrap()
                .unwrap();
        let (zfs_a, _) =
            prepare_volume_mount(&cfg, &ops, "app-a", "a-zfs", "zfs", 1024 * 1024, "/zfs")
                .unwrap()
                .unwrap();

        // Create a volume for "app-b" that must remain untouched.
        let (fs_b, _) = prepare_volume_mount(&cfg, &ops, "app-b", "b-fs", "filesystem", 0, "/fs")
            .unwrap()
            .unwrap();

        let deleted = delete_container_volumes(&cfg, &ops, "app-a").unwrap();
        assert_eq!(deleted, 3);
        assert!(!Path::new(&fs_a).exists());
        assert!(!Path::new(&lvm_a).exists());
        assert!(!Path::new(&zfs_a).exists());
        assert_eq!(ops.deleted_lvm.borrow().len(), 1);
        assert_eq!(ops.deleted_zfs.borrow().len(), 1);
        assert!(
            Path::new(&fs_b).exists(),
            "other container volume must remain"
        );
    }
}
