use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use tonic::Status;

pub const DEFAULT_CONTAINERD_ADDRESS: &str = "unix:///run/kcore-containerd/containerd.sock";
pub const DEFAULT_CONTAINERD_NAMESPACE: &str = "kcore";
pub const DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(60);
pub const PULL_CMD_TIMEOUT: Duration = Duration::from_secs(300);

pub struct ContainerdRuntime {
    address: String,
    namespace: String,
}

/// Ephemeral `DOCKER_CONFIG` directory holding a single request's registry
/// credentials. Removed automatically when dropped so secrets never persist on
/// the node.
pub struct TempDockerConfig {
    dir: PathBuf,
}

impl TempDockerConfig {
    #[allow(clippy::result_large_err)]
    pub fn create(server: &str, username: &str, password: &str) -> Result<Self, Status> {
        let server = server.trim();
        let username = username.trim();
        if server.is_empty() || username.is_empty() {
            return Err(Status::invalid_argument(
                "registry_auth.server and registry_auth.username are required",
            ));
        }
        let base = if Path::new("/run/kcore").is_dir() {
            PathBuf::from("/run/kcore")
        } else {
            std::env::temp_dir()
        };
        let dir = tempfile::Builder::new()
            .prefix("docker-auth-")
            .tempdir_in(&base)
            .map_err(|e| Status::internal(format!("creating temp docker config dir: {e}")))?
            .keep();
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));

        let encoded = base64::engine::general_purpose::STANDARD
            .encode(format!("{username}:{password}").as_bytes());
        let payload = serde_json::json!({
            "auths": {
                server: {
                    "auth": encoded
                }
            }
        });
        let config_path = dir.join("config.json");
        std::fs::write(&config_path, payload.to_string())
            .map_err(|e| Status::internal(format!("writing temp docker config: {e}")))?;
        let _ = std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o600));
        Ok(Self { dir })
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempDockerConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl ContainerdRuntime {
    pub fn address_from_env() -> String {
        std::env::var("KCORE_CONTAINERD_ADDRESS")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CONTAINERD_ADDRESS.to_string())
    }

    pub fn namespace_from_env() -> String {
        std::env::var("KCORE_CONTAINERD_NAMESPACE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_CONTAINERD_NAMESPACE.to_string())
    }

    pub async fn detect() -> Result<Self, Status> {
        let address = Self::address_from_env();
        let namespace = Self::namespace_from_env();
        let args = vec![
            "--address".to_string(),
            address.clone(),
            "--namespace".to_string(),
            namespace.clone(),
            "version".to_string(),
        ];
        let output = run_command_with_timeout(
            "nerdctl",
            &args,
            &[],
            Duration::from_secs(10),
            "nerdctl version",
        )
        .await
        .map_err(|e| {
            if e.code() == tonic::Code::DeadlineExceeded {
                e
            } else {
                Status::failed_precondition(format!(
                    "nerdctl not found or not executable: {}",
                    e.message()
                ))
            }
        })?;

        if output.status.success() {
            Ok(Self { address, namespace })
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(Status::failed_precondition(format!(
                "nerdctl is not ready at {address} (namespace {namespace}): {}",
                stderr.trim()
            )))
        }
    }

    pub fn base_args(&self) -> Vec<String> {
        vec![
            "--address".to_string(),
            self.address.clone(),
            "--namespace".to_string(),
            self.namespace.clone(),
        ]
    }

    pub async fn run(&self, args: &[String]) -> Result<String, Status> {
        self.run_with_env(args, &[], DEFAULT_CMD_TIMEOUT).await
    }

    pub async fn run_with_env(
        &self,
        args: &[String],
        extra_env: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<String, Status> {
        let mut full_args = self.base_args();
        full_args.extend_from_slice(args);

        let label = format!(
            "nerdctl {}",
            args.first().map(String::as_str).unwrap_or_default()
        );
        let out =
            run_command_with_timeout("nerdctl", &full_args, extra_env, timeout, &label).await?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(Status::failed_precondition(format!(
                "{label} failed: {}",
                stderr.trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

/// Spawn `program` with `kill_on_drop(true)` and enforce `timeout`. On timeout,
/// explicitly kills and waits/reaps the child process before returning
/// `Status::deadline_exceeded`, ensuring callers' guards (such as
/// `TempDockerConfig`) are never dropped while the child is still running.
pub(crate) async fn run_command_with_timeout(
    program: &str,
    args: &[String],
    extra_env: &[(&str, &str)],
    timeout: Duration,
    label: &str,
) -> Result<std::process::Output, Status> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| Status::internal(format!("running {program}: {e}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let wait_fut = async {
        let stdout_fut = async {
            let mut buf = Vec::new();
            if let Some(mut s) = stdout_pipe {
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf).await;
            }
            buf
        };
        let stderr_fut = async {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr_pipe {
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf).await;
            }
            buf
        };
        let (status, stdout, stderr) = tokio::join!(child.wait(), stdout_fut, stderr_fut);
        status.map(|status| std::process::Output {
            status,
            stdout,
            stderr,
        })
    };

    match tokio::time::timeout(timeout, wait_fut).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(Status::internal(format!("waiting for {program}: {e}"))),
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(Status::deadline_exceeded(format!(
                "{label} timed out after {}s",
                timeout.as_secs()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_command_with_timeout_kills_and_reaps_long_running_child() {
        let start = std::time::Instant::now();
        let err = run_command_with_timeout(
            "sh",
            &["-c".to_string(), "exec sleep 30".to_string()],
            &[],
            Duration::from_millis(100),
            "fake-sleep",
        )
        .await
        .expect_err("long-running command must time out");
        assert_eq!(err.code(), tonic::Code::DeadlineExceeded);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout must kill and reap promptly"
        );
    }
}
