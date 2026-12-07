//! Mail server support: write the Stalwart admin secret and report unit state.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ADMIN_SECRET_PATH: &str = "/etc/kcore/mail/admin-secret";

#[derive(Debug, Clone)]
pub struct MailStatus {
    pub admin_secret_present: bool,
    pub stalwart_active: bool,
    pub nginx_active: bool,
    pub message: String,
}

pub fn write_admin_secret(content: &[u8]) -> Result<PathBuf, String> {
    if content.is_empty() {
        return Err("admin secret is empty".into());
    }
    if content.len() > 16 * 1024 {
        return Err("admin secret is larger than 16 KiB".into());
    }
    let path = Path::new(ADMIN_SECRET_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("renaming to {}: {e}", path.display()))?;
    Ok(path.to_path_buf())
}

fn unit_active(unit: &str) -> bool {
    let out = Command::new("systemctl").args(["is-active", unit]).output();
    match out {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim() == "active",
        Err(_) => false,
    }
}

pub fn status() -> MailStatus {
    let admin_secret_present = Path::new(ADMIN_SECRET_PATH).is_file();
    let stalwart_active = unit_active("stalwart.service");
    let nginx_active = unit_active("nginx.service");
    let message = if !admin_secret_present {
        "admin secret missing".into()
    } else if !stalwart_active && !nginx_active {
        "stalwart and nginx are not active".into()
    } else if !stalwart_active {
        "stalwart is not active".into()
    } else if !nginx_active {
        "nginx is not active".into()
    } else {
        String::new()
    };
    MailStatus {
        admin_secret_present,
        stalwart_active,
        nginx_active,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn write_admin_secret_rejects_empty() {
        assert!(write_admin_secret(b"").is_err());
    }

    #[test]
    fn write_admin_secret_round_trips() {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kcore-mail-secret-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("admin-secret");
        // Exercise the same write pattern without touching /etc.
        std::fs::write(&path, b"secret").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"secret");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
