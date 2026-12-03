//! Declarative YAML for [`DiskLayout`](https://github.com/rtacconi/kcore) manifests.
//!
//! The controller and node-agent still consume **Nix** that defines `disko.devices`.
//! This crate turns a structured, reviewed YAML document into that Nix string so
//! operators never hand-author Nix for the common cases.
//!
//! # Example YAML
//!
//! ```yaml
//! spec:
//!   nodeId: node-a
//!   diskLayout:
//!     disks:
//!       - name: data1
//!         device: /dev/nvme1n1
//!         gpt:
//!           partitions:
//!             - name: kcore0
//!               size: "100%"
//!               content:
//!                 type: filesystem
//!                 format: ext4
//!                 mountpoint: /var/lib/kcore/volumes1
//! ```

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Top-level `spec.diskLayout` body (under `kind: DiskLayout`).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiskLayoutBody {
    /// One entry per whole disk (`disko.devices.disk.<name>`).
    pub disks: Vec<YamlDisk>,
    /// Optional empty `lvm_vg` stubs (e.g. when partitions use `lvm_pv`).
    #[serde(default)]
    pub lvm_volume_groups: Vec<YamlLvmVg>,
    /// Optional empty `zpool` stubs for ZFS member partitions.
    #[serde(default)]
    pub zfs_pools: Vec<YamlZfsPool>,
    /// Software RAID arrays (`disko.devices.mdadm.<name>`).
    #[serde(default)]
    pub mdadm: Vec<YamlMdadm>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct YamlDisk {
    /// Attribute name under `disko.devices.disk` (must be a valid Nix identifier).
    pub name: String,
    /// Block device path, e.g. `/dev/nvme1n1`.
    pub device: String,
    pub gpt: YamlGpt,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct YamlGpt {
    pub partitions: Vec<YamlPartition>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct YamlPartition {
    pub name: String,
    /// e.g. `100%`, `512M`
    pub size: String,
    /// GPT type code such as `EF00` for ESP.
    #[serde(default, rename = "type")]
    pub gpt_type: Option<String>,
    pub content: DiskContent,
}

/// Disk / partition / array contents supported by the YAML emitter (disko-compatible).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DiskContent {
    Filesystem {
        format: String,
        #[serde(default)]
        mountpoint: Option<String>,
        #[serde(default)]
        mount_options: Vec<String>,
    },
    #[serde(rename = "lvm_pv")]
    LvmPv {
        vg: String,
    },
    Zfs {
        pool: String,
    },
    Mdraid {
        name: String,
    },
    Luks {
        name: String,
        #[serde(default, rename = "passwordFile")]
        password_file: Option<String>,
        #[serde(default)]
        settings: Option<LuksSettings>,
        content: Box<DiskContent>,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct LuksSettings {
    #[serde(default)]
    pub allow_discards: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct YamlLvmVg {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct YamlZfsPool {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct YamlMdadm {
    pub name: String,
    pub level: u32,
    #[serde(default = "default_mdadm_metadata")]
    pub metadata: String,
    pub content: DiskContent,
}

fn default_mdadm_metadata() -> String {
    "1.2".to_string()
}

/// Data-array backend used by [`raid1_install_layout`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RaidDataBackend {
    Filesystem,
    Lvm { vg: String },
    Zfs { pool: String },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EmitError {
    #[error("diskLayout.disks must not be empty")]
    EmptyDisks,
    #[error("disk `{0}`: at least one GPT partition is required")]
    NoPartitions(String),
    #[error("invalid Nix identifier `{0}`: use letters, digits, underscore; must not start with a digit")]
    BadIdentifier(String),
    #[error("disk `{0}`: device must be an absolute /dev/ path")]
    BadDevicePath(String),
    #[error("duplicate disk name `{0}`")]
    DuplicateDiskName(String),
    #[error("partition `{0}` on disk `{1}`: size must not be empty")]
    EmptyPartitionSize(String, String),
    #[error("raid layout requires at least two disks")]
    TooFewRaidDisks,
    #[error("unsupported RAID level `{0}` (only level 1 is supported)")]
    UnsupportedRaidLevel(u32),
    #[error("osSize must not be empty")]
    EmptyOsSize,
    #[error("duplicate mdadm array name `{0}`")]
    DuplicateMdadmName(String),
}

/// Build a RAID1 OS+data layout for `NodeInstall` / `install-to-disk`.
///
/// Each disk gets ESP + `os` + `data` partitions. The `os` and `data` partitions
/// join level-1 arrays. The OS array is LUKS + ext4 `/`; the data array follows
/// `backend`.
pub fn raid1_install_layout(
    disks: &[String],
    os_size: &str,
    backend: RaidDataBackend,
    luks_password_file: &str,
) -> Result<DiskLayoutBody, EmitError> {
    if disks.len() < 2 {
        return Err(EmitError::TooFewRaidDisks);
    }
    if os_size.trim().is_empty() {
        return Err(EmitError::EmptyOsSize);
    }
    for d in disks {
        validate_dev_path(d)?;
    }

    let mut yaml_disks = Vec::with_capacity(disks.len());
    for (i, device) in disks.iter().enumerate() {
        let name = format!("raid{i}");
        let esp_mount = if i == 0 {
            Some("/boot".to_string())
        } else {
            None
        };
        yaml_disks.push(YamlDisk {
            name,
            device: device.clone(),
            gpt: YamlGpt {
                partitions: vec![
                    YamlPartition {
                        name: "ESP".into(),
                        size: "512M".into(),
                        gpt_type: Some("EF00".into()),
                        content: DiskContent::Filesystem {
                            format: "vfat".into(),
                            mountpoint: esp_mount,
                            mount_options: if i == 0 {
                                vec!["umask=0077".into()]
                            } else {
                                vec![]
                            },
                        },
                    },
                    YamlPartition {
                        name: "os".into(),
                        size: os_size.trim().to_string(),
                        gpt_type: None,
                        content: DiskContent::Mdraid { name: "os".into() },
                    },
                    YamlPartition {
                        name: "data".into(),
                        size: "100%".into(),
                        gpt_type: None,
                        content: DiskContent::Mdraid {
                            name: "data".into(),
                        },
                    },
                ],
            },
        });
    }

    let data_content = match &backend {
        RaidDataBackend::Filesystem => DiskContent::Filesystem {
            format: "ext4".into(),
            mountpoint: Some("/var/lib/kcore/volumes".into()),
            mount_options: vec![],
        },
        RaidDataBackend::Lvm { vg } => DiskContent::LvmPv { vg: vg.clone() },
        RaidDataBackend::Zfs { pool } => DiskContent::Zfs { pool: pool.clone() },
    };

    let mut lvm_volume_groups = Vec::new();
    let mut zfs_pools = Vec::new();
    match &backend {
        RaidDataBackend::Lvm { vg } => lvm_volume_groups.push(YamlLvmVg { name: vg.clone() }),
        RaidDataBackend::Zfs { pool } => zfs_pools.push(YamlZfsPool { name: pool.clone() }),
        RaidDataBackend::Filesystem => {}
    }

    Ok(DiskLayoutBody {
        disks: yaml_disks,
        lvm_volume_groups,
        zfs_pools,
        mdadm: vec![
            YamlMdadm {
                name: "os".into(),
                level: 1,
                metadata: default_mdadm_metadata(),
                content: DiskContent::Luks {
                    name: "cryptroot".into(),
                    password_file: Some(luks_password_file.to_string()),
                    settings: Some(LuksSettings {
                        allow_discards: true,
                    }),
                    content: Box::new(DiskContent::Filesystem {
                        format: "ext4".into(),
                        mountpoint: Some("/".into()),
                        mount_options: vec![],
                    }),
                },
            },
            YamlMdadm {
                name: "data".into(),
                level: 1,
                metadata: default_mdadm_metadata(),
                content: data_content,
            },
        ],
    })
}

/// Emit a Nix expression whose top-level sets `disko.devices` for disko.
pub fn emit_disko_devices_nix(body: &DiskLayoutBody) -> Result<String, EmitError> {
    if body.disks.is_empty() {
        return Err(EmitError::EmptyDisks);
    }
    let mut seen = std::collections::BTreeSet::new();
    for d in &body.disks {
        if !seen.insert(d.name.clone()) {
            return Err(EmitError::DuplicateDiskName(d.name.clone()));
        }
        validate_ident(&d.name)?;
        validate_dev_path(&d.device)?;
        if d.gpt.partitions.is_empty() {
            return Err(EmitError::NoPartitions(d.name.clone()));
        }
        for p in &d.gpt.partitions {
            validate_ident(&p.name)?;
            if p.size.trim().is_empty() {
                return Err(EmitError::EmptyPartitionSize(
                    p.name.clone(),
                    d.name.clone(),
                ));
            }
            validate_content(&p.content)?;
        }
    }
    let mut seen_md = std::collections::BTreeSet::new();
    for m in &body.mdadm {
        if !seen_md.insert(m.name.clone()) {
            return Err(EmitError::DuplicateMdadmName(m.name.clone()));
        }
        validate_ident(&m.name)?;
        if m.level != 1 {
            return Err(EmitError::UnsupportedRaidLevel(m.level));
        }
        validate_content(&m.content)?;
    }
    for v in &body.lvm_volume_groups {
        validate_ident(&v.name)?;
    }
    for z in &body.zfs_pools {
        validate_ident(&z.name)?;
    }

    let mut out = String::new();
    out.push_str("{ disko.devices = {\n");
    out.push_str("  disk = {\n");
    for disk in &body.disks {
        out.push_str(&format!("    {} = {{\n", disk.name));
        out.push_str("      type = \"disk\";\n");
        out.push_str(&format!("      device = {};\n", nix_string(&disk.device)));
        out.push_str("      content = {\n");
        out.push_str("        type = \"gpt\";\n");
        out.push_str("        partitions = {\n");
        for part in &disk.gpt.partitions {
            out.push_str(&format!("          {} = {{\n", part.name));
            out.push_str(&format!("            size = {};\n", nix_string(&part.size)));
            if let Some(t) = &part.gpt_type {
                if !t.trim().is_empty() {
                    out.push_str(&format!("            type = {};\n", nix_string(t.trim())));
                }
            }
            out.push_str("            content = ");
            out.push_str(&emit_content(&part.content)?);
            out.push_str(";\n");
            out.push_str("          };\n");
        }
        out.push_str("        };\n");
        out.push_str("      };\n");
        out.push_str("    };\n");
    }
    out.push_str("  };\n");

    if !body.mdadm.is_empty() {
        out.push_str("  mdadm = {\n");
        for array in &body.mdadm {
            out.push_str(&format!("    {} = {{\n", array.name));
            out.push_str("      type = \"mdadm\";\n");
            out.push_str(&format!("      level = {};\n", array.level));
            out.push_str(&format!(
                "      metadata = {};\n",
                nix_string(&array.metadata)
            ));
            out.push_str("      content = ");
            out.push_str(&emit_content(&array.content)?);
            out.push_str(";\n");
            out.push_str("    };\n");
        }
        out.push_str("  };\n");
    }

    if !body.lvm_volume_groups.is_empty() {
        out.push_str("  lvm_vg = {\n");
        for vg in &body.lvm_volume_groups {
            out.push_str(&format!("    {} = {{\n", vg.name));
            out.push_str("      type = \"lvm_vg\";\n");
            out.push_str("      lvs = { };\n");
            out.push_str("    };\n");
        }
        out.push_str("  };\n");
    }

    if !body.zfs_pools.is_empty() {
        out.push_str("  zpool = {\n");
        for pool in &body.zfs_pools {
            out.push_str(&format!("    {} = {{\n", pool.name));
            out.push_str("      type = \"zpool\";\n");
            out.push_str("      datasets = { };\n");
            out.push_str("    };\n");
        }
        out.push_str("  };\n");
    }

    out.push_str("}; }");
    Ok(out)
}

fn validate_content(c: &DiskContent) -> Result<(), EmitError> {
    match c {
        DiskContent::Filesystem { mountpoint, .. } => {
            if let Some(mp) = mountpoint {
                if mp.is_empty() {
                    return Err(EmitError::BadIdentifier(mp.clone()));
                }
            }
            Ok(())
        }
        DiskContent::LvmPv { vg } => validate_ident(vg),
        DiskContent::Zfs { pool } => validate_ident(pool),
        DiskContent::Mdraid { name } => validate_ident(name),
        DiskContent::Luks { name, content, .. } => {
            validate_ident(name)?;
            validate_content(content)
        }
    }
}

fn emit_content(c: &DiskContent) -> Result<String, EmitError> {
    Ok(match c {
        DiskContent::Filesystem {
            format,
            mountpoint,
            mount_options,
        } => {
            let mut s = format!("{{ type = \"filesystem\"; format = {};", nix_string(format));
            if let Some(mp) = mountpoint {
                s.push_str(&format!(" mountpoint = {};", nix_string(mp)));
            }
            if !mount_options.is_empty() {
                s.push_str(" mountOptions = [");
                for opt in mount_options {
                    s.push_str(&format!(" {} ", nix_string(opt)));
                }
                s.push(']');
                s.push(';');
            }
            s.push_str(" }");
            s
        }
        DiskContent::LvmPv { vg } => {
            format!("{{ type = \"lvm_pv\"; vg = {}; }}", nix_string(vg))
        }
        DiskContent::Zfs { pool } => {
            format!("{{ type = \"zfs\"; pool = {}; }}", nix_string(pool))
        }
        DiskContent::Mdraid { name } => {
            format!("{{ type = \"mdraid\"; name = {}; }}", nix_string(name))
        }
        DiskContent::Luks {
            name,
            password_file,
            settings,
            content,
        } => {
            let mut s = format!("{{ type = \"luks\"; name = {};", nix_string(name));
            if let Some(pf) = password_file {
                s.push_str(&format!(" passwordFile = {};", nix_string(pf)));
            }
            if let Some(settings) = settings {
                if settings.allow_discards {
                    s.push_str(" settings = { allowDiscards = true; };");
                }
            }
            s.push_str(&format!(" content = {}; }}", emit_content(content)?));
            s
        }
    })
}

fn validate_ident(s: &str) -> Result<(), EmitError> {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return Err(EmitError::BadIdentifier(s.to_string()));
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(EmitError::BadIdentifier(s.to_string()));
    }
    if first.is_ascii_digit() {
        return Err(EmitError::BadIdentifier(s.to_string()));
    }
    for ch in chars {
        if !(ch.is_ascii_alphanumeric() || ch == '_') {
            return Err(EmitError::BadIdentifier(s.to_string()));
        }
    }
    Ok(())
}

fn validate_dev_path(s: &str) -> Result<(), EmitError> {
    if !s.starts_with("/dev/") || s.len() < 6 {
        return Err(EmitError::BadDevicePath(s.to_string()));
    }
    Ok(())
}

/// Escape a string for use inside Nix double quotes.
fn nix_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii() => out.push(c),
            c => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_ext4() -> DiskLayoutBody {
        DiskLayoutBody {
            disks: vec![YamlDisk {
                name: "data1".into(),
                device: "/dev/nvme1n1".into(),
                gpt: YamlGpt {
                    partitions: vec![YamlPartition {
                        name: "kcore0".into(),
                        size: "100%".into(),
                        gpt_type: None,
                        content: DiskContent::Filesystem {
                            format: "ext4".into(),
                            mountpoint: Some("/var/lib/kcore/volumes1".into()),
                            mount_options: vec![],
                        },
                    }],
                },
            }],
            lvm_volume_groups: vec![],
            zfs_pools: vec![],
            mdadm: vec![],
        }
    }

    #[test]
    fn emit_contains_disko_devices_and_device() {
        let nix = emit_disko_devices_nix(&minimal_ext4()).unwrap();
        assert!(nix.contains("disko.devices"));
        assert!(nix.contains("device = \"/dev/nvme1n1\""));
        assert!(nix.contains("type = \"filesystem\""));
        assert!(nix.contains("/var/lib/kcore/volumes1"));
    }

    #[test]
    fn extract_target_devices_compatible() {
        let nix = emit_disko_devices_nix(&minimal_ext4()).unwrap();
        assert!(nix.contains("device = \"/dev/nvme1n1\""));
    }

    #[test]
    fn rejects_invalid_disk_name() {
        let mut b = minimal_ext4();
        b.disks[0].name = "123bad".into();
        assert!(emit_disko_devices_nix(&b).is_err());
    }

    #[test]
    fn lvm_vg_and_zpool_emit() {
        let body = DiskLayoutBody {
            disks: vec![YamlDisk {
                name: "data1".into(),
                device: "/dev/sdb".into(),
                gpt: YamlGpt {
                    partitions: vec![YamlPartition {
                        name: "pv0".into(),
                        size: "100%".into(),
                        gpt_type: None,
                        content: DiskContent::LvmPv {
                            vg: "vg_kcore".into(),
                        },
                    }],
                },
            }],
            lvm_volume_groups: vec![YamlLvmVg {
                name: "vg_kcore".into(),
            }],
            zfs_pools: vec![],
            mdadm: vec![],
        };
        let nix = emit_disko_devices_nix(&body).unwrap();
        assert!(nix.contains("lvm_vg"));
        assert!(nix.contains("lvm_pv"));
    }

    #[test]
    fn raid1_install_emits_mdadm_level_1() {
        let body = raid1_install_layout(
            &["/dev/nvme0n1".into(), "/dev/nvme1n1".into()],
            "100G",
            RaidDataBackend::Filesystem,
            "/tmp/luks/password",
        )
        .unwrap();
        let nix = emit_disko_devices_nix(&body).unwrap();
        assert!(nix.contains("type = \"mdadm\""));
        assert!(nix.contains("level = 1"));
        assert!(nix.contains("type = \"mdraid\""));
        assert!(nix.contains("device = \"/dev/nvme0n1\""));
        assert!(nix.contains("device = \"/dev/nvme1n1\""));
        assert!(nix.contains("cryptroot"));
        assert!(nix.contains("/var/lib/kcore/volumes"));
    }

    #[test]
    fn raid1_requires_two_disks() {
        let err = raid1_install_layout(
            &["/dev/nvme0n1".into()],
            "100G",
            RaidDataBackend::Filesystem,
            "/tmp/luks/password",
        )
        .unwrap_err();
        assert_eq!(err, EmitError::TooFewRaidDisks);
    }

    #[test]
    fn rejects_raid_level_other_than_1() {
        let mut body = minimal_ext4();
        body.mdadm.push(YamlMdadm {
            name: "arr".into(),
            level: 5,
            metadata: "1.2".into(),
            content: DiskContent::Filesystem {
                format: "ext4".into(),
                mountpoint: Some("/data".into()),
                mount_options: vec![],
            },
        });
        assert_eq!(
            emit_disko_devices_nix(&body).unwrap_err(),
            EmitError::UnsupportedRaidLevel(5)
        );
    }
}
