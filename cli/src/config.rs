use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Profile {
    pub server_url: Option<String>,
    pub token: Option<String>,
    pub registry: Option<String>,

    /// Cached OIDC refresh token (stored after `auth login`).
    #[serde(default)]
    pub oidc_refresh_token: Option<String>,
    /// Unix timestamp (seconds) when the OIDC access token expires.
    #[serde(default)]
    pub oidc_expires_at: Option<i64>,
    /// OIDC provider name used at login — forwarded on refresh so the server
    /// selects the correct provider in multi-provider deployments.
    #[serde(default)]
    pub oidc_provider: Option<String>,

    /// Path to a Kubernetes service account token file; read fresh on every request.
    #[serde(default)]
    pub kubernetes_token_path: Option<String>,
}

impl Profile {
    /// True if the OIDC access token expires within the next 120 seconds.
    pub fn is_token_expiring_soon(&self) -> bool {
        match self.oidc_expires_at {
            Some(exp) => Utc::now().timestamp() >= exp - 120,
            None => false,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ConfigFile {
    /// The profile used when `-P` is not given (`profile use`); absent means
    /// `default`. An older CLI ignores the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default)]
    pub default: Profile,
    #[serde(default)]
    pub profiles: HashMap<String, Profile>,
}

/// Resolved connection settings after merging config file + CLI overrides.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub server_url: String,
    pub token: Option<String>,
    pub registry: Option<String>,
}

impl ConfigFile {
    pub fn config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("batlehub")
            .join("config.toml")
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&content).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating config dir {}", parent.display()))?;
            // The file below is 0600, but a 0755 directory around it still
            // tells every other local user which servers and profiles exist.
            // `contract.rs` already restricts its own parent this way.
            restrict_dir_to_owner(parent);
        }
        let content = toml::to_string_pretty(self).context("serializing config")?;
        // This file holds live bearer/OIDC/k8s tokens.
        crate::contract::write_private_file(&path, content.as_bytes())
    }

    /// The profile in use: `-P`, else `current`, else `None` for `default`.
    pub fn selected<'a>(&'a self, explicit: Option<&'a str>) -> Option<&'a str> {
        explicit
            .or(self.current.as_deref())
            .filter(|n| *n != "default")
    }

    pub fn resolve(
        &self,
        profile: Option<&str>,
        server_override: Option<String>,
        token_override: Option<String>,
        registry_override: Option<String>,
    ) -> ResolvedConfig {
        let base = match profile.filter(|n| *n != "default") {
            Some(name) => self.profiles.get(name).cloned().unwrap_or_default(),
            None => self.default.clone(),
        };

        let server_url = server_override
            .or(base.server_url)
            .unwrap_or_else(|| "http://localhost:8080".to_string());

        let token = token_override.or(base.token);
        let registry = registry_override.or(base.registry);

        ResolvedConfig {
            server_url,
            token,
            registry,
        }
    }
}

/// Restrict `path` to owner-only (`0700`) on Unix. Best-effort, as above.
#[cfg(unix)]
fn restrict_dir_to_owner(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_dir_to_owner(_path: &std::path::Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_default(url: &str, token: &str) -> ConfigFile {
        ConfigFile {
            current: None,
            default: Profile {
                server_url: Some(url.to_string()),
                token: Some(token.to_string()),
                registry: None,
                ..Default::default()
            },
            profiles: HashMap::new(),
        }
    }

    #[test]
    fn resolve_uses_default_when_no_profile() {
        let cfg = cfg_with_default("http://example.com", "tok");
        let r = cfg.resolve(None, None, None, None);
        assert_eq!(r.server_url, "http://example.com");
        assert_eq!(r.token.as_deref(), Some("tok"));
    }

    #[test]
    fn cli_overrides_win_over_default() {
        let cfg = cfg_with_default("http://example.com", "tok");
        let r = cfg.resolve(
            None,
            Some("http://other.com".into()),
            Some("override".into()),
            None,
        );
        assert_eq!(r.server_url, "http://other.com");
        assert_eq!(r.token.as_deref(), Some("override"));
    }

    #[test]
    fn resolve_uses_named_profile() {
        let mut cfg = ConfigFile::default();
        cfg.profiles.insert(
            "prod".into(),
            Profile {
                server_url: Some("http://prod.example.com".into()),
                token: Some("prod-tok".into()),
                registry: None,
                ..Default::default()
            },
        );
        let r = cfg.resolve(Some("prod"), None, None, None);
        assert_eq!(r.server_url, "http://prod.example.com");
    }

    #[test]
    fn fallback_to_localhost_when_empty() {
        let cfg = ConfigFile::default();
        let r = cfg.resolve(None, None, None, None);
        assert_eq!(r.server_url, "http://localhost:8080");
        assert!(r.token.is_none());
    }

    /// `profile use` writes a top-level `current`; the loader ignores keys it
    /// does not know, which is what lets an older CLI read the file.
    #[test]
    fn current_selects_a_profile_and_unknown_keys_are_ignored() {
        let cfg: ConfigFile = toml::from_str(
            "current = \"prod\"\nfrom_the_future = 1\n[default]\nserver_url = \"http://d\"\n\
             [profiles.prod]\nserver_url = \"http://p\"\n",
        )
        .unwrap();
        assert_eq!(cfg.selected(None), Some("prod"));
        assert_eq!(cfg.selected(Some("default")), None);
        assert_eq!(
            cfg.resolve(cfg.selected(None), None, None, None).server_url,
            "http://p"
        );
        assert_eq!(
            cfg.resolve(Some("default"), None, None, None).server_url,
            "http://d"
        );
    }

    #[test]
    fn token_expiring_soon_when_within_threshold() {
        let profile = Profile {
            oidc_expires_at: Some(Utc::now().timestamp() + 60),
            ..Default::default()
        };
        assert!(profile.is_token_expiring_soon());
    }

    #[test]
    fn token_already_expired_is_expiring_soon() {
        let profile = Profile {
            oidc_expires_at: Some(Utc::now().timestamp() - 1),
            ..Default::default()
        };
        assert!(profile.is_token_expiring_soon());
    }

    #[test]
    fn token_not_expiring_when_far_future() {
        let profile = Profile {
            oidc_expires_at: Some(Utc::now().timestamp() + 3600),
            ..Default::default()
        };
        assert!(!profile.is_token_expiring_soon());
    }

    #[test]
    fn token_not_expiring_when_no_expiry_set() {
        let profile = Profile::default();
        assert!(!profile.is_token_expiring_soon());
    }

    #[cfg(unix)]
    #[test]
    fn restrict_dir_to_owner_sets_0700() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("batlehub");
        std::fs::create_dir(&nested).unwrap();
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755)).unwrap();

        restrict_dir_to_owner(&nested);

        let mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn private_file_is_0600_from_creation_and_replaces_a_wider_one() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let tmp = dir
            .path()
            .join(format!("config.toml.tmp{}", std::process::id()));
        std::fs::write(&tmp, "stale").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o666)).unwrap();

        crate::contract::write_private_file(&path, b"new").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert!(!tmp.exists());
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_leaves_an_existing_directory_alone() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::contract::create_private_dir(dir.path()).unwrap();
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "{mode:o}");

        let fresh = dir.path().join("state");
        crate::contract::create_private_dir(&fresh).unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{mode:o}");
    }
}
