use std::collections::BTreeMap;

use tonic::{Request, Response, Status};

use crate::auth::{self, CN_CONTROLLER_PREFIX, CN_KCTL};
use crate::config::StorageConfig;
use crate::proto;
use crate::runtime::cni::ensure_bridge_backed_network;
use crate::runtime::container_volumes::{
    delete_container_volumes, prepare_volume_mount, SystemVolumeOps,
};
use crate::runtime::containerd_runtime::{
    ContainerdRuntime, TempDockerConfig, DEFAULT_CMD_TIMEOUT, PULL_CMD_TIMEOUT,
};

#[derive(Debug, Default)]
pub struct ContainerService {
    storage: StorageConfig,
}

impl ContainerService {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_storage_config(storage: StorageConfig) -> Self {
        Self { storage }
    }
}

fn state_from_status(status: &str) -> i32 {
    let s = status.trim().to_ascii_lowercase();
    if s.starts_with("up ") || s == "running" {
        proto::ContainerState::Running as i32
    } else if s.starts_with("exited") || s.starts_with("created") || s == "stopped" {
        proto::ContainerState::Stopped as i32
    } else {
        proto::ContainerState::Unknown as i32
    }
}

fn parse_list_line(line: &str) -> Option<proto::ContainerInfo> {
    let mut parts = line.splitn(4, '\t');
    let id = parts.next()?.trim().to_string();
    let name = parts.next()?.trim().to_string();
    let image = parts.next()?.trim().to_string();
    let status = parts.next().unwrap_or_default().trim().to_string();
    if id.is_empty() || name.is_empty() {
        return None;
    }
    Some(proto::ContainerInfo {
        id,
        name,
        image,
        state: state_from_status(&status),
        status,
        labels: std::collections::HashMap::new(),
    })
}

/// Validate and format `--restart` value for nerdctl.
#[allow(clippy::result_large_err)]
pub fn format_restart_policy(policy: &str, max_retries: u32) -> Result<String, Status> {
    let p = policy.trim().to_ascii_lowercase();
    match p.as_str() {
        "" | "always" => Ok("always".to_string()),
        "no" => Ok("no".to_string()),
        "unless-stopped" => Ok("unless-stopped".to_string()),
        "on-failure" => {
            if max_retries > 0 {
                Ok(format!("on-failure:{max_retries}"))
            } else {
                Ok("on-failure".to_string())
            }
        }
        other => Err(Status::invalid_argument(format!(
            "unsupported restart_policy '{other}' (expected no|on-failure|always|unless-stopped)"
        ))),
    }
}

#[allow(clippy::result_large_err)]
fn prepare_storage_mount(
    storage: &StorageConfig,
    container_name: &str,
    volume_name: &str,
    storage_backend: &str,
    storage_size_bytes: i64,
    mount_target: &str,
) -> Result<Option<(String, String)>, Status> {
    prepare_volume_mount(
        storage,
        &SystemVolumeOps,
        container_name,
        volume_name,
        storage_backend,
        storage_size_bytes,
        mount_target,
    )
}

#[allow(clippy::result_large_err)]
fn prepare_all_mounts(
    storage: &StorageConfig,
    spec: &proto::ContainerSpec,
) -> Result<Vec<(String, String)>, Status> {
    let container_name = spec.name.trim();
    let mut mounts = Vec::new();
    if !spec.volumes.is_empty() {
        for vol in &spec.volumes {
            let vol_name = vol.name.trim();
            if vol_name.is_empty() {
                return Err(Status::invalid_argument("volume.name is required"));
            }
            let backend = if vol.backend.trim().is_empty() {
                "filesystem"
            } else {
                vol.backend.trim()
            };
            if let Some(m) = prepare_storage_mount(
                storage,
                container_name,
                vol_name,
                backend,
                vol.size_bytes,
                &vol.mount_path,
            )? {
                mounts.push(m);
            }
        }
    } else if let Some(m) = prepare_storage_mount(
        storage,
        container_name,
        container_name,
        &spec.storage_backend,
        spec.storage_size_bytes,
        &spec.mount_target,
    )? {
        mounts.push(m);
    }
    Ok(mounts)
}

/// Pure argument builder for `nerdctl run -d`, unit-tested without invoking nerdctl.
#[allow(clippy::result_large_err)]
pub fn build_run_args(
    spec: &proto::ContainerSpec,
    mounts: &[(String, String)],
) -> Result<Vec<String>, Status> {
    let name = spec.name.trim();
    if name.is_empty() {
        return Err(Status::invalid_argument("spec.name is required"));
    }
    let image = spec.image.trim();
    if image.is_empty() {
        return Err(Status::invalid_argument("spec.image is required"));
    }

    let restart = format_restart_policy(&spec.restart_policy, spec.max_retries)?;

    let mut args = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        name.to_string(),
        "--restart".to_string(),
        restart,
        "--pull".to_string(),
        "missing".to_string(),
        "--label".to_string(),
        "kcore.managed=true".to_string(),
    ];

    let mut labels: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in &spec.labels {
        let key = k.trim();
        if !key.is_empty() && key != "kcore.managed" {
            labels.insert(key, v.as_str());
        }
    }
    for (k, v) in labels {
        args.push("--label".to_string());
        args.push(format!("{k}={v}"));
    }

    if spec.cpus > 0.0 {
        args.push("--cpus".to_string());
        args.push(format!("{}", spec.cpus));
    }
    if spec.memory_bytes > 0 {
        args.push("--memory".to_string());
        args.push(spec.memory_bytes.to_string());
    }

    let network = spec.network.trim();
    if !network.is_empty() && network != "default" {
        args.push("--network".to_string());
        args.push(network.to_string());
    }

    for p in &spec.ports {
        let p = p.trim();
        if !p.is_empty() {
            args.push("-p".to_string());
            args.push(p.to_string());
        }
    }

    let mut env_sorted: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in &spec.env {
        let key = k.trim();
        if !key.is_empty() {
            env_sorted.insert(key, v.as_str());
        }
    }
    for (k, v) in env_sorted {
        args.push("-e".to_string());
        args.push(format!("{k}={v}"));
    }

    for (host, target) in mounts {
        args.push("-v".to_string());
        args.push(format!("{host}:{target}"));
    }

    args.push(image.to_string());
    for cmd in &spec.command {
        if !cmd.is_empty() {
            args.push(cmd.clone());
        }
    }

    Ok(args)
}

async fn inspect_container(
    rt: &ContainerdRuntime,
    name: &str,
) -> Result<proto::ContainerInfo, Status> {
    let out = rt
        .run(&[
            "inspect".to_string(),
            "--format".to_string(),
            "{{.ID}}\t{{.Name}}\t{{.Config.Image}}\t{{.State.Status}}\t{{json .Config.Labels}}"
                .to_string(),
            name.to_string(),
        ])
        .await?;
    let mut parts = out.splitn(5, '\t');
    let id = parts.next().unwrap_or_default().trim().to_string();
    let raw_name = parts
        .next()
        .unwrap_or(name)
        .trim()
        .trim_start_matches('/')
        .to_string();
    let image = parts.next().unwrap_or_default().trim().to_string();
    let status = parts.next().unwrap_or_default().trim().to_string();
    let labels_json = parts.next().unwrap_or("{}").trim();
    let labels: std::collections::HashMap<String, String> =
        serde_json::from_str(labels_json).unwrap_or_default();
    if id.is_empty() {
        return Err(Status::not_found(format!("container '{name}' not found")));
    }
    Ok(proto::ContainerInfo {
        id,
        name: raw_name,
        image,
        state: state_from_status(&status),
        status,
        labels,
    })
}

#[tonic::async_trait]
impl proto::node_container_server::NodeContainer for ContainerService {
    async fn create_container(
        &self,
        request: Request<proto::CreateContainerRequest>,
    ) -> Result<Response<proto::CreateContainerResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let spec = request
            .into_inner()
            .spec
            .ok_or_else(|| Status::invalid_argument("spec is required"))?;
        let name = spec.name.trim().to_string();
        if name.is_empty() {
            return Err(Status::invalid_argument("spec.name is required"));
        }
        if spec.image.trim().is_empty() {
            return Err(Status::invalid_argument("spec.image is required"));
        }

        let network = spec.network.trim();
        if !network.is_empty() {
            ensure_bridge_backed_network(network)?;
        }

        let mounts = prepare_all_mounts(&self.storage, &spec)?;
        let args = build_run_args(&spec, &mounts)?;

        let rt = ContainerdRuntime::detect().await?;
        let auth_guard = if let Some(auth) = spec.registry_auth.as_ref() {
            if !auth.server.trim().is_empty() {
                Some(TempDockerConfig::create(
                    &auth.server,
                    &auth.username,
                    &auth.password,
                )?)
            } else {
                None
            }
        } else {
            None
        };

        let docker_cfg_str = auth_guard.as_ref().map(|g| g.path().display().to_string());
        let env_slice: Vec<(&str, &str)> = docker_cfg_str
            .as_deref()
            .map(|p| vec![("DOCKER_CONFIG", p)])
            .unwrap_or_default();

        let _id = rt.run_with_env(&args, &env_slice, PULL_CMD_TIMEOUT).await?;
        drop(auth_guard);
        let info = inspect_container(&rt, &name).await?;
        Ok(Response::new(proto::CreateContainerResponse {
            container: Some(info),
        }))
    }

    async fn start_container(
        &self,
        request: Request<proto::StartContainerRequest>,
    ) -> Result<Response<proto::StartContainerResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let name = request.into_inner().name.trim().to_string();
        if name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        let rt = ContainerdRuntime::detect().await?;
        rt.run(&["start".to_string(), name.clone()]).await?;
        let info = inspect_container(&rt, &name).await?;
        Ok(Response::new(proto::StartContainerResponse {
            container: Some(info),
        }))
    }

    async fn stop_container(
        &self,
        request: Request<proto::StopContainerRequest>,
    ) -> Result<Response<proto::StopContainerResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let name = request.into_inner().name.trim().to_string();
        if name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        let rt = ContainerdRuntime::detect().await?;
        rt.run(&["stop".to_string(), name.clone()]).await?;
        let info = inspect_container(&rt, &name).await?;
        Ok(Response::new(proto::StopContainerResponse {
            container: Some(info),
        }))
    }

    async fn delete_container(
        &self,
        request: Request<proto::DeleteContainerRequest>,
    ) -> Result<Response<proto::DeleteContainerResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        let rt = ContainerdRuntime::detect().await?;
        let mut args = vec!["rm".to_string()];
        if req.force {
            args.push("-f".to_string());
        }
        args.push(name.clone());
        rt.run(&args).await?;
        if req.delete_volumes {
            delete_container_volumes(&self.storage, &SystemVolumeOps, &name)?;
        }
        Ok(Response::new(proto::DeleteContainerResponse {
            success: true,
        }))
    }

    async fn get_container(
        &self,
        request: Request<proto::GetContainerRequest>,
    ) -> Result<Response<proto::GetContainerResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let name = request.into_inner().name.trim().to_string();
        if name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        let rt = ContainerdRuntime::detect().await?;
        let info = inspect_container(&rt, &name).await?;
        Ok(Response::new(proto::GetContainerResponse {
            container: Some(info),
        }))
    }

    async fn list_containers(
        &self,
        request: Request<proto::ListContainersRequest>,
    ) -> Result<Response<proto::ListContainersResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let rt = ContainerdRuntime::detect().await?;
        let out = rt
            .run(&[
                "ps".to_string(),
                "-a".to_string(),
                "--no-trunc".to_string(),
                "--filter".to_string(),
                "label=kcore.managed=true".to_string(),
                "--format".to_string(),
                "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}".to_string(),
            ])
            .await?;
        let mut containers = Vec::new();
        for line in out.lines() {
            if let Some(mut c) = parse_list_line(line) {
                if let Ok(full) = inspect_container(&rt, &c.name).await {
                    c.labels = full.labels;
                }
                containers.push(c);
            }
        }
        Ok(Response::new(proto::ListContainersResponse { containers }))
    }

    async fn pull_container_image(
        &self,
        request: Request<proto::PullContainerImageRequest>,
    ) -> Result<Response<proto::PullContainerImageResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        let image = req.image.trim().to_string();
        if image.is_empty() {
            return Err(Status::invalid_argument("image is required"));
        }
        let rt = ContainerdRuntime::detect().await?;
        let auth_guard = if let Some(auth) = req.registry_auth.as_ref() {
            if !auth.server.trim().is_empty() {
                Some(TempDockerConfig::create(
                    &auth.server,
                    &auth.username,
                    &auth.password,
                )?)
            } else {
                None
            }
        } else {
            None
        };
        let docker_cfg_str = auth_guard.as_ref().map(|g| g.path().display().to_string());
        let env_slice: Vec<(&str, &str)> = docker_cfg_str
            .as_deref()
            .map(|p| vec![("DOCKER_CONFIG", p)])
            .unwrap_or_default();

        let msg = rt
            .run_with_env(&["pull".to_string(), image], &env_slice, PULL_CMD_TIMEOUT)
            .await?;
        drop(auth_guard);
        Ok(Response::new(proto::PullContainerImageResponse {
            success: true,
            message: msg,
        }))
    }

    async fn logs(
        &self,
        request: Request<proto::ContainerLogsRequest>,
    ) -> Result<Response<proto::ContainerLogsResponse>, Status> {
        auth::require_peer(&request, &[CN_CONTROLLER_PREFIX, CN_KCTL])?;
        let req = request.into_inner();
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        let rt = ContainerdRuntime::detect().await?;
        let mut args = vec!["logs".to_string()];
        if req.tail > 0 {
            args.push("--tail".to_string());
            args.push(req.tail.to_string());
        }
        args.push(name);
        let logs = rt.run_with_env(&args, &[], DEFAULT_CMD_TIMEOUT).await?;
        Ok(Response::new(proto::ContainerLogsResponse { logs }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_state_mapping() {
        assert_eq!(
            state_from_status("Up 3 minutes"),
            proto::ContainerState::Running as i32
        );
        assert_eq!(
            state_from_status("Exited (0) 2 seconds ago"),
            proto::ContainerState::Stopped as i32
        );
        assert_eq!(
            state_from_status("Paused"),
            proto::ContainerState::Unknown as i32
        );
    }

    #[test]
    fn parses_container_line() {
        let parsed = parse_list_line("abc123\tweb\tnginx:alpine\tUp 5 seconds").unwrap();
        assert_eq!(parsed.id, "abc123");
        assert_eq!(parsed.name, "web");
        assert_eq!(parsed.image, "nginx:alpine");
        assert_eq!(parsed.state, proto::ContainerState::Running as i32);
    }

    #[test]
    fn restart_policy_validation() {
        assert_eq!(format_restart_policy("", 0).unwrap(), "always");
        assert_eq!(format_restart_policy("always", 0).unwrap(), "always");
        assert_eq!(format_restart_policy("no", 0).unwrap(), "no");
        assert_eq!(
            format_restart_policy("unless-stopped", 0).unwrap(),
            "unless-stopped"
        );
        assert_eq!(
            format_restart_policy("on-failure", 0).unwrap(),
            "on-failure"
        );
        assert_eq!(
            format_restart_policy("on-failure", 5).unwrap(),
            "on-failure:5"
        );
        assert!(format_restart_policy("bogus", 0).is_err());
    }

    #[test]
    fn build_run_args_includes_restart_labels_limits_and_mounts() {
        let mut env = std::collections::HashMap::new();
        env.insert("LOG_LEVEL".into(), "info".into());
        let mut labels = std::collections::HashMap::new();
        labels.insert("kcore.workload-id".into(), "wl-1".into());
        labels.insert("kcore.spec-hash".into(), "deadbeef".into());

        let spec = proto::ContainerSpec {
            name: "api".into(),
            image: "registry.example.com/api:1.0".into(),
            network: "mgmt".into(),
            command: vec!["--serve".into()],
            env,
            ports: vec!["8080:8080".into()],
            restart_policy: "on-failure".into(),
            max_retries: 10,
            cpus: 2.0,
            memory_bytes: 1073741824,
            labels,
            ..Default::default()
        };
        let mounts = vec![("/var/lib/kcore/volumes/lvm/api-data".into(), "/data".into())];
        let args = build_run_args(&spec, &mounts).unwrap();
        assert!(args.windows(2).any(|w| w == ["--restart", "on-failure:10"]));
        assert!(args.windows(2).any(|w| w == ["--pull", "missing"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--label", "kcore.managed=true"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--label", "kcore.spec-hash=deadbeef"]));
        assert!(args.windows(2).any(|w| w == ["--cpus", "2"]));
        assert!(args.windows(2).any(|w| w == ["--memory", "1073741824"]));
        assert!(args.windows(2).any(|w| w == ["--network", "mgmt"]));
        assert!(args.windows(2).any(|w| w == ["-p", "8080:8080"]));
        assert!(args.windows(2).any(|w| w == ["-e", "LOG_LEVEL=info"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-v", "/var/lib/kcore/volumes/lvm/api-data:/data"]));
        assert_eq!(args[args.len() - 2], "registry.example.com/api:1.0");
        assert_eq!(args[args.len() - 1], "--serve");
    }

    #[test]
    fn temp_docker_config_writes_and_cleans_up() {
        let path = {
            let cfg = TempDockerConfig::create("registry.example.com", "robot", "secret").unwrap();
            let p = cfg.path().join("config.json");
            let text = std::fs::read_to_string(&p).unwrap();
            assert!(text.contains("registry.example.com"));
            assert!(text.contains("cm9ib3Q6c2VjcmV0"));
            p
        };
        assert!(!path.exists());
    }

    #[test]
    fn prepare_storage_mount_rejects_path_traversal_in_container_name() {
        let cfg = StorageConfig::default();
        for bad in ["../etc", "a/b", "..", ".hidden", "foo\\bar"] {
            let err = prepare_storage_mount(&cfg, bad, bad, "filesystem", 0, "/data")
                .expect_err("traversal name must be rejected");
            assert_eq!(
                err.code(),
                tonic::Code::InvalidArgument,
                "bad name '{bad}' should yield InvalidArgument"
            );
        }
    }

    #[test]
    fn prepare_storage_mount_rejects_relative_mount_target() {
        let cfg = StorageConfig::default();
        let err = prepare_storage_mount(&cfg, "web", "web", "filesystem", 0, "data/app")
            .expect_err("relative mount target must be rejected");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn prepare_storage_mount_returns_none_when_backend_empty() {
        let cfg = StorageConfig::default();
        let res = prepare_storage_mount(&cfg, "web", "web", "", 0, "/data").unwrap();
        assert!(res.is_none());
    }

    #[test]
    fn prepare_storage_mount_rejects_unknown_backend() {
        let cfg = StorageConfig::default();
        let err = prepare_storage_mount(&cfg, "web", "web", "nfs", 0, "/data")
            .expect_err("unknown backend must be rejected");
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
    }
}
