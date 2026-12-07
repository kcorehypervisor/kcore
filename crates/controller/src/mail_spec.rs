//! MailServer resource spec.
//!
//! CamelCase JSON documents stored as `spec_json`. Parsed with
//! `deny_unknown_fields` so a typo never silently drops a setting.
//! Domains, accounts and DKIM keys stay in Stalwart; this spec only covers
//! what [`modules/kcore-mail.nix`] owns.

use serde::{Deserialize, Serialize};

/// Path the controller writes and the Nix module points at.
pub const ADMIN_SECRET_PATH: &str = "/etc/kcore/mail/admin-secret";

const FORBIDDEN_HTTP_PORTS: &[u16] = &[25, 80, 443, 465, 587, 993, 4190];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MailServerSpec {
    /// Registered kcoreOS node that runs Stalwart. Immutable after create.
    pub node: String,
    /// Public name: SMTP banner, TLS certificate, web admin URL.
    pub hostname: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_hostnames: Vec<String>,
    pub acme: MailAcme,
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    #[serde(default)]
    pub manage_sieve: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MailAcme {
    pub email: String,
    #[serde(default)]
    pub staging: bool,
}

fn default_http_port() -> u16 {
    8080
}

pub fn parse_mail_server(json: &str) -> Result<MailServerSpec, String> {
    let mut spec: MailServerSpec = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if spec.http_port == 0 {
        spec.http_port = default_http_port();
    }
    Ok(spec)
}

pub fn validate_mail_server(spec: &MailServerSpec) -> Result<(), String> {
    if spec.node.trim().is_empty() {
        return Err("node is required".into());
    }
    if spec.hostname.trim().is_empty() {
        return Err("hostname is required".into());
    }
    validate_hostname(&spec.hostname)?;
    for h in &spec.extra_hostnames {
        validate_hostname(h)?;
    }
    if spec.acme.email.trim().is_empty() {
        return Err("acme.email is required".into());
    }
    if !spec.acme.email.contains('@')
        || spec
            .acme
            .email
            .chars()
            .any(|c| c.is_control() || c == '"' || c == '\\' || c == '$')
    {
        return Err("acme.email is not a usable address".into());
    }
    if FORBIDDEN_HTTP_PORTS.contains(&spec.http_port) {
        return Err(format!(
            "httpPort {} conflicts with a mail or ACME listener",
            spec.http_port
        ));
    }
    if nix_unsafe(&spec.hostname)
        || spec.extra_hostnames.iter().any(|h| nix_unsafe(h))
        || nix_unsafe(&spec.node)
    {
        return Err("hostname, extraHostnames and node must be Nix-safe strings".into());
    }
    Ok(())
}

fn validate_hostname(name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 253 {
        return Err("hostname is empty or too long".into());
    }
    if name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return Err(format!("hostname {name:?} is not a DNS name"));
    }
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("hostname {name:?} has an empty or long label"));
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!("hostname {name:?} has an invalid label"));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(format!("hostname {name:?} has a hyphen-edged label"));
        }
    }
    Ok(())
}

fn nix_unsafe(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() || c == '"' || c == '\\' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> MailServerSpec {
        MailServerSpec {
            node: "node-a".into(),
            hostname: "mail.example.com".into(),
            extra_hostnames: vec!["autoconfig.example.com".into()],
            acme: MailAcme {
                email: "postmaster@example.com".into(),
                staging: true,
            },
            http_port: 8080,
            manage_sieve: false,
        }
    }

    #[test]
    fn round_trips_and_defaults() {
        let json = r#"{
            "node": "node-a",
            "hostname": "mail.example.com",
            "acme": { "email": "postmaster@example.com" }
        }"#;
        let spec = parse_mail_server(json).unwrap();
        validate_mail_server(&spec).unwrap();
        assert_eq!(spec.http_port, 8080);
        assert!(!spec.manage_sieve);
        assert!(!spec.acme.staging);
        assert!(spec.extra_hostnames.is_empty());
    }

    #[test]
    fn rejects_unknown_fields() {
        let err = parse_mail_server(
            r#"{"node":"n","hostname":"mail.example.com","acme":{"email":"a@b.c"},"enable":true}"#,
        )
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn rejects_forbidden_http_port() {
        let mut spec = sample();
        spec.http_port = 25;
        assert!(validate_mail_server(&spec)
            .unwrap_err()
            .contains("httpPort"));
    }

    #[test]
    fn rejects_bad_hostname() {
        let mut spec = sample();
        spec.hostname = "mail example.com".into();
        assert!(validate_mail_server(&spec)
            .unwrap_err()
            .contains("invalid label"));
    }

    #[test]
    fn example_manifest_parses() {
        let yaml = include_str!("../../../examples/mail/server.yaml");
        // Strip the leading comment block until the first non-comment line.
        let body: String = yaml
            .lines()
            .skip_while(|l| l.starts_with('#') || l.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let value: serde_yaml::Value = serde_yaml::from_str(&body).unwrap();
        assert_eq!(value["kind"].as_str(), Some("MailServer"));
        let spec_json = serde_json::to_string(&value["spec"]).unwrap();
        let spec = parse_mail_server(&spec_json).unwrap();
        validate_mail_server(&spec).unwrap();
        assert_eq!(spec.node, "node-a");
        assert!(spec.acme.staging);
    }
}
