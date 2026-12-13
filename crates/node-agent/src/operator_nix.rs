//! Operator-owned NixOS fragments.
//!
//! The controller always sends the complete desired set.  This module keeps
//! the filesystem operations independent from the production paths so checks
//! and unit tests can stage an isolated host tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};

use crate::proto::OperatorNixFragment;

pub const OPERATOR_D: &str = "/etc/nixos/operator.d";
pub const SECRETS_ROOT: &str = "/etc/kcore/secrets";
pub const OPERATOR_NIX_BACKUP_ROOT: &str = "/var/lib/kcore/operator-nix-backup";
pub const OPERATOR_NIX_GENERATION: &str = "/var/lib/kcore/operator-nix-generation";
pub const OPERATOR_NIX_STATUS: &str = "/var/lib/kcore/operator-nix-status.json";
pub const FLAKE_REQUIRED: &str =
    "NixConfig needs a flake-based host (/etc/nixos/flake.nix); migrate the node first";

#[derive(Debug, Clone)]
pub struct OperatorNixPaths {
    pub host_dir: PathBuf,
    pub operator_dir: PathBuf,
    pub secrets_root: PathBuf,
    pub backup_root: PathBuf,
    pub generation_file: PathBuf,
    pub status_file: PathBuf,
    pub current_system: PathBuf,
}

impl Default for OperatorNixPaths {
    fn default() -> Self {
        Self {
            host_dir: PathBuf::from(crate::system_update::HOST_DIR),
            operator_dir: PathBuf::from(OPERATOR_D),
            secrets_root: PathBuf::from(SECRETS_ROOT),
            backup_root: PathBuf::from(OPERATOR_NIX_BACKUP_ROOT),
            generation_file: PathBuf::from(OPERATOR_NIX_GENERATION),
            status_file: PathBuf::from(OPERATOR_NIX_STATUS),
            current_system: PathBuf::from("/run/current-system"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OperatorNixManifest {
    pub generation: u64,
    pub fragments: Vec<OperatorNixManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OperatorNixManifestEntry {
    pub name: String,
    pub generation: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ready_units: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ready_tcp_ports: Vec<i32>,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub ready_timeout_seconds: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OperatorNixApplyState {
    pub generation: u64,
    pub phase: String,
    pub message: String,
    pub apply_id: String,
    #[serde(default)]
    pub toplevel: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentInspection {
    pub name: String,
    pub sha256: String,
    pub drift: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetInspection {
    pub generation: u64,
    pub fragments: Vec<FragmentInspection>,
    pub drift: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CheckResult {
    pub ok: bool,
    pub message: String,
    pub restart_units: Vec<String>,
    pub reboot_required: bool,
    pub conflict: bool,
    pub conflict_fragment: String,
    pub toplevel: String,
}

fn is_zero_i32(value: &i32) -> bool {
    *value == 0
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    digest::digest(&digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{}-{nanos:x}", std::process::id())
}

fn validate_fragments(fragments: &[OperatorNixFragment]) -> Result<Vec<String>, String> {
    let mut names = Vec::with_capacity(fragments.len());
    let mut seen = BTreeSet::new();
    for fragment in fragments {
        let name = kcore_sanitize::validate_safe_segment(&fragment.name)
            .map_err(|e| format!("invalid NixConfig name {:?}: {e:?}", fragment.name))?
            .to_string();
        if !seen.insert(name.clone()) {
            return Err(format!("duplicate NixConfig fragment {name}"));
        }
        if fragment.nix.trim().is_empty() {
            return Err(format!("NixConfig fragment {name} is empty"));
        }
        names.push(name);
    }
    Ok(names)
}

fn validate_secret_path(
    raw: &str,
    secrets_root: &Path,
    config_name: &str,
) -> Result<PathBuf, String> {
    let config_root = secrets_root.join(config_name);
    let path = kcore_sanitize::validate_path_under_root(raw, &config_root)
        .map_err(|e| format!("secret path {raw:?}: {e:?}"))?;
    if path == config_root || path.file_name().is_none() {
        return Err(format!(
            "secret path must name a file under {}",
            config_root.display()
        ));
    }
    Ok(path)
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let body = serde_json::to_string_pretty(value)
        .map_err(|e| format!("serializing {}: {e}", path.display()))?;
    fs::write(path, format!("{body}\n")).map_err(|e| format!("writing {}: {e}", path.display()))
}

fn existing_manifest_names(operator_dir: &Path) -> BTreeSet<String> {
    read_manifest(operator_dir)
        .map(|m| m.fragments.into_iter().map(|f| f.name).collect())
        .unwrap_or_default()
}

/// Replace `operator_dir` with the complete desired fragment set and replace
/// the secret directories owned by both the old and new sets.
pub fn write_set(
    operator_dir: &Path,
    secrets_root: &Path,
    generation: u64,
    fragments: &[OperatorNixFragment],
) -> Result<OperatorNixManifest, String> {
    let names = validate_fragments(fragments)?;
    // Validate the complete request before replacing any live files.
    let mut secret_paths = BTreeSet::new();
    for (fragment, name) in fragments.iter().zip(names.iter()) {
        if !fragment.params_json.trim().is_empty() {
            serde_json::from_str::<serde_json::Value>(&fragment.params_json)
                .map_err(|e| format!("invalid params_json for {name}: {e}"))?;
        }
        for unit in &fragment.ready_units {
            kcore_sanitize::validate_safe_segment(unit)
                .map_err(|e| format!("invalid ready unit {unit:?} for {name}: {e:?}"))?;
        }
        for port in &fragment.ready_tcp_ports {
            if !(1..=u16::MAX as i32).contains(port) {
                return Err(format!("invalid ready TCP port {port} for {name}"));
            }
        }
        for secret in &fragment.secrets {
            let path = validate_secret_path(&secret.path, secrets_root, name)?;
            if !secret_paths.insert(path.clone()) {
                return Err(format!(
                    "duplicate operator Nix secret path {}",
                    path.display()
                ));
            }
        }
    }
    let old_names = existing_manifest_names(operator_dir);
    let parent = operator_dir
        .parent()
        .ok_or_else(|| format!("{} has no parent", operator_dir.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    fs::create_dir_all(secrets_root)
        .map_err(|e| format!("creating {}: {e}", secrets_root.display()))?;

    let temp = parent.join(format!(".operator.d.kcore-{}", unique_suffix()));
    if temp.exists() {
        fs::remove_dir_all(&temp).map_err(|e| format!("clearing {}: {e}", temp.display()))?;
    }
    fs::create_dir(&temp).map_err(|e| format!("creating {}: {e}", temp.display()))?;

    let mut manifest = OperatorNixManifest {
        generation,
        fragments: Vec::with_capacity(fragments.len()),
    };
    for (fragment, name) in fragments.iter().zip(names.iter()) {
        let params: serde_json::Value = if fragment.params_json.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&fragment.params_json)
                .map_err(|e| format!("invalid params_json for {name}: {e}"))?
        };
        fs::write(temp.join(format!("{name}.nix")), fragment.nix.as_bytes())
            .map_err(|e| format!("writing {name}.nix: {e}"))?;
        write_json(&temp.join(format!("{name}.json")), &params)?;
        manifest.fragments.push(OperatorNixManifestEntry {
            name: name.clone(),
            generation,
            sha256: sha256_hex(fragment.nix.as_bytes()),
            ready_units: fragment.ready_units.clone(),
            ready_tcp_ports: fragment.ready_tcp_ports.clone(),
            ready_timeout_seconds: fragment.ready_timeout_seconds,
        });
    }
    manifest.fragments.sort_by(|a, b| a.name.cmp(&b.name));
    write_json(&temp.join("manifest.json"), &manifest)?;

    let mut secret_names = old_names;
    secret_names.extend(names.iter().cloned());
    for name in &secret_names {
        let path = secrets_root.join(name);
        if path.exists() {
            fs::remove_dir_all(&path)
                .map_err(|e| format!("clearing secret directory {}: {e}", path.display()))?;
        }
    }
    for (fragment, name) in fragments.iter().zip(names.iter()) {
        let config_root = secrets_root.join(name);
        for secret in &fragment.secrets {
            let path = validate_secret_path(&secret.path, secrets_root, name)?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("creating {}: {e}", parent.display()))?;
            }
            fs::write(&path, &secret.content)
                .map_err(|e| format!("writing secret {}: {e}", path.display()))?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o400))
                .map_err(|e| format!("chmod 0400 {}: {e}", path.display()))?;
        }
        if !fragment.secrets.is_empty() && !config_root.is_dir() {
            return Err(format!("failed to create {}", config_root.display()));
        }
    }

    if operator_dir.exists() {
        fs::remove_dir_all(operator_dir)
            .map_err(|e| format!("clearing {}: {e}", operator_dir.display()))?;
    }
    fs::rename(&temp, operator_dir).map_err(|e| {
        format!(
            "installing {} as {}: {e}",
            temp.display(),
            operator_dir.display()
        )
    })?;
    Ok(manifest)
}

pub fn read_manifest(operator_dir: &Path) -> Result<OperatorNixManifest, String> {
    let path = operator_dir.join("manifest.json");
    let body = fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    serde_json::from_str(&body).map_err(|e| format!("decoding {}: {e}", path.display()))
}

/// Compare the live files with the manifest. Unknown, missing, or modified
/// `.nix`/`.json` files mark the set (and every reported entry) as drifted.
pub fn inspect_set(operator_dir: &Path) -> SetInspection {
    let Ok(manifest) = read_manifest(operator_dir) else {
        return SetInspection {
            generation: 0,
            fragments: Vec::new(),
            drift: operator_dir.exists(),
        };
    };
    let expected: BTreeSet<String> = manifest
        .fragments
        .iter()
        .flat_map(|f| [format!("{}.nix", f.name), format!("{}.json", f.name)])
        .chain(std::iter::once("manifest.json".to_string()))
        .collect();
    let actual: BTreeSet<String> = fs::read_dir(operator_dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let layout_drift = expected != actual;
    let mut fragments = Vec::with_capacity(manifest.fragments.len());
    for entry in manifest.fragments {
        let nix = fs::read(operator_dir.join(format!("{}.nix", entry.name))).ok();
        let params_exists = operator_dir.join(format!("{}.json", entry.name)).is_file();
        let drift = layout_drift
            || !params_exists
            || nix
                .as_deref()
                .map(sha256_hex)
                .as_deref()
                .map(|hash| hash != entry.sha256)
                .unwrap_or(true);
        fragments.push(FragmentInspection {
            name: entry.name,
            sha256: entry.sha256,
            drift,
        });
    }
    let drift = layout_drift || fragments.iter().any(|f| f.drift);
    SetInspection {
        generation: manifest.generation,
        fragments,
        drift,
    }
}

/// Evaluate the post-confirm ready gates stored in the manifest. The
/// controller polls status, so a unit or port that is still starting simply
/// keeps `ready=false` until a later call.
pub fn check_ready(operator_dir: &Path) -> (bool, String) {
    let Ok(manifest) = read_manifest(operator_dir) else {
        return (false, "operator Nix manifest is missing".into());
    };
    let mut waiting = Vec::new();
    for fragment in manifest.fragments {
        for unit in fragment.ready_units {
            let active = Command::new("systemctl")
                .args(["is-active", "--quiet", &unit])
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if !active {
                waiting.push(format!("{}: unit {unit} is not active", fragment.name));
            }
        }
        for port in fragment.ready_tcp_ports {
            let address = std::net::SocketAddr::from(([127, 0, 0, 1], port as u16));
            if std::net::TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_err() {
                waiting.push(format!(
                    "{}: local TCP port {port} is not accepting connections",
                    fragment.name
                ));
            }
        }
    }
    (waiting.is_empty(), waiting.join("; "))
}

fn copy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("creating {}: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("reading {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("reading {}: {e}", src.display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta =
            fs::symlink_metadata(&from).map_err(|e| format!("metadata {}: {e}", from.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink in operator Nix path {}",
                from.display()
            ));
        } else if meta.is_dir() {
            copy_dir(&from, &to)?;
        } else if meta.is_file() {
            fs::copy(&from, &to).map_err(|e| format!("copying {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

/// Back up the current operator set and every secret directory the old or new
/// set owns. `secret-names` lets the PID-1 revert script restore only those
/// directories instead of touching unrelated secrets.
pub fn backup_set(
    operator_dir: &Path,
    secrets_root: &Path,
    backup_dir: &Path,
    desired: &[OperatorNixFragment],
) -> Result<(), String> {
    let desired_names = validate_fragments(desired)?;
    if backup_dir.exists() {
        fs::remove_dir_all(backup_dir)
            .map_err(|e| format!("clearing {}: {e}", backup_dir.display()))?;
    }
    fs::create_dir_all(backup_dir)
        .map_err(|e| format!("creating {}: {e}", backup_dir.display()))?;
    if operator_dir.is_dir() {
        copy_dir(operator_dir, &backup_dir.join("operator.d"))?;
        fs::write(backup_dir.join("operator.d.present"), b"")
            .map_err(|e| format!("recording operator.d backup: {e}"))?;
    }
    let mut names = existing_manifest_names(operator_dir);
    names.extend(desired_names);
    fs::write(
        backup_dir.join("secret-names"),
        names.iter().map(|n| format!("{n}\n")).collect::<String>(),
    )
    .map_err(|e| format!("recording secret names: {e}"))?;
    for name in names {
        let src = secrets_root.join(&name);
        if src.is_dir() {
            copy_dir(&src, &backup_dir.join("secrets").join(&name))?;
        } else {
            let absent = backup_dir.join("secrets-absent");
            fs::create_dir_all(&absent)
                .map_err(|e| format!("creating {}: {e}", absent.display()))?;
            fs::write(absent.join(name), b"")
                .map_err(|e| format!("recording absent secret directory: {e}"))?;
        }
    }
    Ok(())
}

/// Restore a backup made by [`backup_set`]. This is used when arming or
/// launching the PID-1 guard fails before the RPC can safely return accepted.
pub fn restore_backup(
    operator_dir: &Path,
    secrets_root: &Path,
    backup_dir: &Path,
) -> Result<(), String> {
    if operator_dir.exists() {
        fs::remove_dir_all(operator_dir)
            .map_err(|e| format!("clearing {}: {e}", operator_dir.display()))?;
    }
    if backup_dir.join("operator.d.present").is_file() {
        let parent = operator_dir
            .parent()
            .ok_or_else(|| format!("{} has no parent", operator_dir.display()))?;
        fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
        copy_dir(&backup_dir.join("operator.d"), operator_dir)?;
    }
    let names = fs::read_to_string(backup_dir.join("secret-names")).unwrap_or_default();
    for name in names.lines() {
        let name = kcore_sanitize::validate_safe_segment(name)
            .map_err(|e| format!("invalid secret backup name {name:?}: {e:?}"))?;
        let live = secrets_root.join(name);
        if live.exists() {
            fs::remove_dir_all(&live).map_err(|e| format!("clearing {}: {e}", live.display()))?;
        }
        let saved = backup_dir.join("secrets").join(name);
        if saved.is_dir() {
            copy_dir(&saved, &live)?;
        }
    }
    Ok(())
}

fn staged_flake_ref(staging: &Path) -> String {
    format!(
        "path:{}#nixosConfigurations.kcore.config.system.build.toplevel",
        staging.display()
    )
}

fn build(staging: &Path) -> Result<Option<String>, String> {
    let output = match Command::new("nix")
        .args([
            "build",
            &staged_flake_ref(staging),
            "--no-link",
            "--print-out-paths",
        ])
        .output()
    {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("nix build: {e}")),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("nix build failed: {}", tail(&stderr, 40)));
    }
    let toplevel = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if toplevel.is_empty() {
        return Err("nix build printed no store path".into());
    }
    Ok(Some(toplevel))
}

fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn conflict_fragment(message: &str, fragments: &[OperatorNixFragment]) -> String {
    fragments
        .iter()
        .find(|f| message.contains(&format!("operator.d/{}.nix", f.name)))
        .map(|f| f.name.clone())
        .or_else(|| {
            if fragments.len() == 1 {
                Some(fragments[0].name.clone())
            } else {
                None
            }
        })
        .unwrap_or_default()
}

fn closure_component(toplevel: &Path, name: &str) -> String {
    fs::read_link(toplevel.join(name))
        .or_else(|_| fs::canonicalize(toplevel.join(name)))
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

fn reboot_required(current: &Path, target: &Path) -> bool {
    ["kernel", "initrd", "kernel-params"]
        .iter()
        .any(|name| closure_component(current, name) != closure_component(target, name))
}

fn dry_activate_units(toplevel: &Path) -> Vec<String> {
    let command = toplevel.join("bin/switch-to-configuration");
    let Ok(output) = Command::new(command).arg("dry-activate").output() else {
        return Vec::new();
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let mut units: BTreeSet<String> = BTreeSet::new();
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '[' | ']')) {
        let unit = token.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | '.'));
        if [
            ".service", ".socket", ".target", ".timer", ".mount", ".path",
        ]
        .iter()
        .any(|suffix| unit.ends_with(suffix))
        {
            units.insert(unit.to_string());
        }
    }
    units.into_iter().collect()
}

/// Stage a complete host copy and validate the candidate. A missing `nix`
/// executable skips only the build, which keeps layout tests hermetic.
pub fn check(
    paths: &OperatorNixPaths,
    staging: &Path,
    staging_secrets: &Path,
    fragments: &[OperatorNixFragment],
    classify_conflict: bool,
) -> Result<CheckResult, String> {
    if !paths.host_dir.join("flake.nix").is_file() {
        return Err(FLAKE_REQUIRED.into());
    }
    crate::system_update::copy_host_tree(&paths.host_dir, staging, &[])?;
    write_set(&staging.join("operator.d"), staging_secrets, 0, fragments)?;
    match build(staging) {
        Ok(toplevel) => {
            let Some(toplevel) = toplevel else {
                return Ok(CheckResult {
                    ok: true,
                    message: "candidate layout validated; nix is not installed, build skipped"
                        .into(),
                    ..Default::default()
                });
            };
            let target = PathBuf::from(&toplevel);
            Ok(CheckResult {
                ok: true,
                message: "operator Nix candidate builds".into(),
                restart_units: dry_activate_units(&target),
                reboot_required: reboot_required(&paths.current_system, &target),
                toplevel,
                ..Default::default()
            })
        }
        Err(candidate_error) => {
            let mut result = CheckResult {
                ok: false,
                message: candidate_error.clone(),
                conflict_fragment: conflict_fragment(&candidate_error, fragments),
                ..Default::default()
            };
            if classify_conflict {
                let operator_dir = staging.join("operator.d");
                if operator_dir.exists() {
                    fs::remove_dir_all(&operator_dir)
                        .map_err(|e| format!("removing staged operator.d: {e}"))?;
                }
                if build(staging).is_ok() {
                    result.conflict = true;
                }
            }
            Ok(result)
        }
    }
}

pub fn read_generation(path: &Path) -> u64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

pub fn write_generation(path: &Path, generation: u64) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    fs::write(path, format!("{generation}\n"))
        .map_err(|e| format!("writing {}: {e}", path.display()))
}

pub fn read_apply_state(path: &Path) -> Option<OperatorNixApplyState> {
    let body = fs::read_to_string(path).ok()?;
    serde_json::from_str(&body).ok()
}

pub fn write_apply_state(path: &Path, state: &OperatorNixApplyState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    write_json(path, state)
}

pub fn fragment_map(fragments: &[OperatorNixFragment]) -> BTreeMap<String, &OperatorNixFragment> {
    fragments
        .iter()
        .map(|fragment| (fragment.name.clone(), fragment))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::OperatorNixSecretFile;

    fn fragment(name: &str, nix: &str, params: &str) -> OperatorNixFragment {
        OperatorNixFragment {
            name: name.into(),
            nix: nix.into(),
            params_json: params.into(),
            ..Default::default()
        }
    }

    #[test]
    fn manifest_json_round_trip() {
        let manifest = OperatorNixManifest {
            generation: 7,
            fragments: vec![OperatorNixManifestEntry {
                name: "chrony".into(),
                generation: 7,
                sha256: "abc".into(),
                ready_units: Vec::new(),
                ready_tcp_ports: Vec::new(),
                ready_timeout_seconds: 0,
            }],
        };
        let json = serde_json::to_string(&manifest).unwrap();
        assert_eq!(
            serde_json::from_str::<OperatorNixManifest>(&json).unwrap(),
            manifest
        );
        assert!(json.contains("\"generation\":7"));
        assert!(json.contains("\"sha256\":\"abc\""));
    }

    #[test]
    fn write_and_read_set_in_temp_dirs() {
        let root = tempfile::tempdir().unwrap();
        let operator = root.path().join("etc/nixos/operator.d");
        let secrets = root.path().join("etc/kcore/secrets");
        let secret_path = secrets.join("chrony/token");
        let mut chrony = fragment(
            "chrony",
            "{ ... }: { services.chrony.enable = true; }\n",
            r#"{"peer":"10.0.0.1"}"#,
        );
        chrony.secrets.push(OperatorNixSecretFile {
            path: secret_path.display().to_string(),
            mode: 0o777,
            content: b"secret".to_vec(),
        });
        let manifest = write_set(&operator, &secrets, 3, &[chrony]).unwrap();
        assert_eq!(manifest.generation, 3);
        assert_eq!(read_manifest(&operator).unwrap(), manifest);
        assert!(operator.join("chrony.nix").is_file());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                &fs::read_to_string(operator.join("chrony.json")).unwrap()
            )
            .unwrap(),
            serde_json::json!({"peer":"10.0.0.1"})
        );
        assert_eq!(fs::read(&secret_path).unwrap(), b"secret");
        assert_eq!(
            fs::metadata(&secret_path).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert!(!inspect_set(&operator).drift);
    }

    #[test]
    fn full_set_removes_old_fragments_and_owned_secrets() {
        let root = tempfile::tempdir().unwrap();
        let operator = root.path().join("operator.d");
        let secrets = root.path().join("secrets");
        let old_secret = secrets.join("old/key");
        let mut old = fragment("old", "{}", "{}");
        old.secrets.push(OperatorNixSecretFile {
            path: old_secret.display().to_string(),
            mode: 0,
            content: vec![1],
        });
        write_set(&operator, &secrets, 1, &[old]).unwrap();
        write_set(&operator, &secrets, 2, &[fragment("new", "{}", "{}")]).unwrap();
        assert!(!operator.join("old.nix").exists());
        assert!(!secrets.join("old").exists());
        assert!(operator.join("new.nix").is_file());
    }

    #[test]
    fn drift_detects_content_missing_and_extra_files() {
        let root = tempfile::tempdir().unwrap();
        let operator = root.path().join("operator.d");
        let secrets = root.path().join("secrets");
        write_set(&operator, &secrets, 1, &[fragment("a", "old", "{}")]).unwrap();
        assert!(!inspect_set(&operator).drift);
        fs::write(operator.join("a.nix"), "edited").unwrap();
        assert!(inspect_set(&operator).fragments[0].drift);
        fs::write(operator.join("a.nix"), "old").unwrap();
        fs::write(operator.join("unexpected.nix"), "{}").unwrap();
        assert!(inspect_set(&operator).drift);
        fs::remove_file(operator.join("unexpected.nix")).unwrap();
        fs::remove_file(operator.join("a.json")).unwrap();
        assert!(inspect_set(&operator).drift);
    }

    #[test]
    fn unsafe_names_and_secret_traversal_are_disabled() {
        let root = tempfile::tempdir().unwrap();
        let operator = root.path().join("operator.d");
        let secrets = root.path().join("secrets");
        for name in ["../escape", "a/b", "/absolute", "-option", ".."] {
            assert!(write_set(&operator, &secrets, 1, &[fragment(name, "{}", "{}")]).is_err());
        }
        let mut bad = fragment("safe", "{}", "{}");
        bad.secrets.push(OperatorNixSecretFile {
            path: secrets.join("safe/../../escaped").display().to_string(),
            mode: 0o400,
            content: vec![],
        });
        assert!(write_set(&operator, &secrets, 1, &[bad]).is_err());
        assert!(!root.path().join("escaped").exists());
    }

    #[test]
    fn malformed_params_and_duplicate_names_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let operator = root.path().join("operator.d");
        let secrets = root.path().join("secrets");
        assert!(write_set(&operator, &secrets, 1, &[fragment("a", "{}", "{not json")]).is_err());
        assert!(write_set(
            &operator,
            &secrets,
            1,
            &[fragment("a", "{}", "{}"), fragment("a", "{}", "{}")]
        )
        .is_err());
    }

    #[test]
    fn check_refuses_non_flake_hosts_with_stable_message() {
        let root = tempfile::tempdir().unwrap();
        let paths = OperatorNixPaths {
            host_dir: root.path().join("host"),
            operator_dir: root.path().join("live/operator.d"),
            secrets_root: root.path().join("live/secrets"),
            backup_root: root.path().join("backups"),
            generation_file: root.path().join("generation"),
            status_file: root.path().join("status"),
            current_system: root.path().join("current"),
        };
        fs::create_dir_all(&paths.host_dir).unwrap();
        assert_eq!(
            check(
                &paths,
                &root.path().join("staging"),
                &root.path().join("staging-secrets"),
                &[],
                false
            )
            .unwrap_err(),
            FLAKE_REQUIRED
        );
    }

    #[test]
    fn backup_records_only_owned_secret_directories() {
        let root = tempfile::tempdir().unwrap();
        let operator = root.path().join("operator.d");
        let secrets = root.path().join("secrets");
        write_set(&operator, &secrets, 1, &[fragment("old", "{}", "{}")]).unwrap();
        fs::create_dir_all(secrets.join("old")).unwrap();
        fs::write(secrets.join("old/key"), "old").unwrap();
        fs::create_dir_all(secrets.join("unrelated")).unwrap();
        let backup = root.path().join("backup");
        backup_set(&operator, &secrets, &backup, &[fragment("new", "{}", "{}")]).unwrap();
        let names = fs::read_to_string(backup.join("secret-names")).unwrap();
        assert!(names.lines().any(|n| n == "old"));
        assert!(names.lines().any(|n| n == "new"));
        assert!(!names.contains("unrelated"));
        assert_eq!(
            fs::read_to_string(backup.join("secrets/old/key")).unwrap(),
            "old"
        );
        assert!(backup.join("secrets-absent/new").is_file());
    }
}
