//! RFC 0056 wiring: a `GixMirror` per forge registry with `[git] enabled`,
//! on `HotConfig`, and the git sweep.
//!
//! The limits are process state, built once and shared by every mirror a
//! reload rebuilds (§6.6); only the mirrors and their facets are rebuilt.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use batlehub_adapters::git::{GitCredential, GitLimits, GixMirror, GixMirrorOptions, PgGitHeads};
use batlehub_config::schema::{AppConfig, GitConfig, RegistryConfig, UpstreamAuthConfig};
use batlehub_core::entities::RegistryKind;
use batlehub_core::ports::{GitMirror, StorageBackend};
use batlehub_core::services::git::GitFacet;

/// How often the elected replica sweeps the mirrors.
const GIT_SWEEP_INTERVAL: Duration = Duration::from_secs(900);

/// What the sweep needs of one registry, refreshed on every (re)build.
#[derive(Clone)]
pub(super) struct SweptRegistry {
    mirror: Arc<GixMirror>,
    facet: Arc<GitFacet>,
    removed_grace: Duration,
}

/// The process's git state, built once: the limits, where mirrors live,
/// and the registries the sweep walks.
#[derive(Clone)]
pub(super) struct GitStores {
    limits: Arc<GitLimits>,
    /// The budget `limits` was built with: a reload is checked against it,
    /// not against the file's `[server.git]` (restart-only).
    budget: u64,
    storage: Arc<dyn StorageBackend>,
    pool: sqlx::PgPool,
    swept: Arc<RwLock<HashMap<String, SweptRegistry>>>,
}

impl GitStores {
    pub(super) fn new(
        cfg: &AppConfig,
        storage: Arc<dyn StorageBackend>,
        pool: sqlx::PgPool,
    ) -> Self {
        let budget = cfg.server.git.memory_budget_bytes;
        Self {
            limits: GitLimits::new(budget),
            budget,
            storage,
            pool,
            swept: Arc::default(),
        }
    }

    /// Where warm jobs live: beside the head rows (§6.5).
    pub(super) fn warm_jobs(&self) -> Arc<dyn batlehub_core::ports::GitWarmJobs> {
        Arc::new(batlehub_adapters::git::PgGitWarmJobs::new(
            self.pool.clone(),
        ))
    }

    /// The facets of every registry with `[git] enabled`, each with a mirror
    /// built against the shared limits.
    pub(super) fn build(&self, cfg: &AppConfig) -> anyhow::Result<HashMap<String, Arc<GitFacet>>> {
        let mut facets = HashMap::new();
        let mut swept = HashMap::new();
        for reg in &cfg.registries {
            let Some(git) = reg.git.as_ref().filter(|g| g.enabled) else {
                continue;
            };
            if !git.fits_budget(self.budget) {
                anyhow::bail!(
                    "registry '{}': 2 × git.max_repo_bytes + 16 MiB exceeds the running \
                     [server.git] memory_budget_bytes = {}; the budget changes only on a restart",
                    reg.name,
                    self.budget
                );
            }
            let remote = git_remote(reg, git)?;
            let options = GixMirrorOptions {
                remote: remote.clone(),
                credential: credential(reg),
                http: crate::builders::upstream_options(reg, cfg.proxy.as_ref()),
            };
            let mirror = Arc::new(
                GixMirror::new(
                    options,
                    Arc::clone(&self.storage),
                    self.pool.clone(),
                    Arc::clone(&self.limits),
                )
                .map_err(|e| anyhow::anyhow!("registry '{}': git mirror: {e}", reg.name))?,
            );
            let facet = Arc::new(GitFacet {
                kind: reg.registry_type,
                mirror: Arc::clone(&mirror) as Arc<dyn GitMirror>,
                repos: git.repos.clone(),
                refs: git.refs.clone(),
                max_repo_bytes: git.max_repo_bytes,
                remote,
            });
            swept.insert(
                reg.name.clone(),
                SweptRegistry {
                    mirror,
                    facet: Arc::clone(&facet),
                    removed_grace: days(git.removed_grace_days),
                },
            );
            facets.insert(reg.name.clone(), facet);
        }
        *self
            .swept
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = swept;
        Ok(facets)
    }

    /// Sweep every mirror on the replica holding [`GIT_SWEEP_LEADER_KEY`],
    /// consolidate what it reports, and set `batlehub_git_mirror_bytes`.
    ///
    /// [`GIT_SWEEP_LEADER_KEY`]: batlehub_adapters::git::sweep::GIT_SWEEP_LEADER_KEY
    pub(super) fn spawn_sweep(&self) {
        use batlehub_core::ports::LeaderLock;
        let leader = batlehub_adapters::db::PgAdvisoryLeader::new(
            self.pool.clone(),
            batlehub_adapters::git::sweep::GIT_SWEEP_LEADER_KEY,
        );
        let this = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(GIT_SWEEP_INTERVAL);
            loop {
                ticker.tick().await;
                match leader.try_lead().await {
                    Ok(true) => this.sweep_once().await,
                    Ok(false) => {}
                    Err(e) => tracing::warn!(error = %e, "git sweep: leader election failed"),
                }
            }
        });
    }

    async fn sweep_once(&self) {
        let swept = self
            .swept
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let heads = PgGitHeads::new(self.pool.clone());
        let off = days(GitConfig::default().removed_grace_days);
        let removal_grace =
            |repo: &batlehub_core::entities::GitRepo| match swept.get(repo.registry()) {
                Some(r) if r.facet.allows(repo.path()) => None,
                Some(r) => Some(r.removed_grace),
                None => Some(off),
            };
        let report = batlehub_adapters::git::sweep::sweep(
            &heads,
            self.storage.as_ref(),
            batlehub_adapters::git::sweep::SWEEP_GRACE,
            &removal_grace,
        )
        .await;
        for repo in report.to_consolidate {
            if let Some(r) = swept.get(repo.registry()) {
                if let Err(e) = r.mirror.consolidate(&repo).await {
                    tracing::warn!(%repo, error = %e, "git sweep: consolidation failed");
                }
            }
        }
        let rows = match heads.list().await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "git sweep: listing the mirrors for the gauge failed");
                return;
            }
        };
        let mut bytes: HashMap<String, u64> = swept.keys().map(|k| (k.clone(), 0)).collect();
        for (registry, path, _) in rows {
            let Some(r) = swept.get(&registry) else {
                continue;
            };
            let Ok(repo) = batlehub_core::entities::GitRepo::parse(r.facet.kind, &registry, &path)
            else {
                continue;
            };
            if let Ok(Some(s)) = r.mirror.snapshot(&repo).await {
                let total = bytes.entry(registry).or_default();
                *total = total.saturating_add(s.pack_bytes());
            }
        }
        for (registry, total) in bytes {
            metrics::gauge!("batlehub_git_mirror_bytes", "registry" => registry).set(total as f64);
        }
    }
}

fn days(d: u32) -> Duration {
    Duration::from_secs(u64::from(d).saturating_mul(86_400))
}

/// `[git] remote`, else the forge's web host derived from its API upstream
/// (§4.1): `api.github.com` → `github.com`, a GitHub Enterprise base without
/// `/api/v3`, GitLab without `/api/v4`, Forgejo without `/api/v1`.
fn git_remote(reg: &RegistryConfig, git: &GitConfig) -> anyhow::Result<String> {
    if let Some(remote) = &git.remote {
        return Ok(remote.clone());
    }
    let upstream = crate::builders::default_upstreams(reg.registry_type, reg)
        .into_iter()
        .next()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "registry '{}': no upstream to derive git.remote from",
                reg.name
            )
        })?;
    let base = upstream.trim_end_matches('/');
    Ok(match reg.registry_type {
        RegistryKind::Github if base.contains("api.github.com") => "https://github.com".to_owned(),
        RegistryKind::Github => base.trim_end_matches("/api/v3").to_owned(),
        RegistryKind::Gitlab => base.trim_end_matches("/api/v4").to_owned(),
        RegistryKind::Forgejo => base.trim_end_matches("/api/v1").to_owned(),
        _ => base.to_owned(),
    })
}

/// The forge credential, as a header to the remote only. A custom header
/// credential has no git form and is not sent. GitHub's and GitLab's git
/// endpoints refuse a bearer (401), so their token goes as Basic.
fn credential(reg: &RegistryConfig) -> Option<GitCredential> {
    match &reg.upstream_auth {
        Some(UpstreamAuthConfig::Bearer(b)) => Some(match reg.registry_type {
            RegistryKind::Github => GitCredential::Basic {
                username: "x-access-token".into(),
                password: b.token.clone(),
            },
            RegistryKind::Gitlab => GitCredential::Basic {
                username: "oauth2".into(),
                password: b.token.clone(),
            },
            _ => GitCredential::Bearer(b.token.clone()),
        }),
        Some(UpstreamAuthConfig::Basic(b)) => Some(GitCredential::Basic {
            username: b.username.clone(),
            password: b.password.clone(),
        }),
        Some(UpstreamAuthConfig::Header(_)) | None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(kind: &str, upstream: Option<&str>) -> RegistryConfig {
        #[derive(serde::Deserialize)]
        struct W {
            registries: Vec<RegistryConfig>,
        }
        let up = upstream.map_or(String::new(), |u| format!("upstreams = [\"{u}\"]"));
        let w: W = toml::from_str(&format!(
            "[[registries]]\ntype = \"{kind}\"\nname = \"r\"\n{up}\n"
        ))
        .unwrap();
        w.registries.into_iter().next().unwrap()
    }

    #[test]
    fn a_bearer_goes_as_basic_where_the_forge_git_refuses_it() {
        let with_token = |kind| {
            let mut r = reg(kind, None);
            r.upstream_auth = toml::from_str("type = \"bearer\"\ntoken = \"t\"").ok();
            assert!(r.upstream_auth.is_some());
            credential(&r)
        };
        let basic = |c: Option<GitCredential>, user: &str| matches!(c, Some(GitCredential::Basic { username, password }) if username == user && password == "t");
        assert!(basic(with_token("github"), "x-access-token"));
        assert!(basic(with_token("gitlab"), "oauth2"));
        assert!(matches!(with_token("forgejo"), Some(GitCredential::Bearer(t)) if t == "t"));
    }

    #[test]
    fn the_remote_is_derived_from_the_api_upstream() {
        let git = GitConfig::default();
        let remote = |kind, up| git_remote(&reg(kind, up), &git).unwrap();
        assert_eq!(remote("github", None), "https://github.com");
        assert_eq!(
            remote("github", Some("https://ghe.example/api/v3")),
            "https://ghe.example"
        );
        assert_eq!(remote("gitlab", None), "https://gitlab.com");
        assert_eq!(
            remote("gitlab", Some("https://gl.example/api/v4/")),
            "https://gl.example"
        );
        assert_eq!(
            remote("forgejo", Some("https://codeberg.org/api/v1")),
            "https://codeberg.org"
        );
        let explicit = GitConfig {
            remote: Some("https://git.example".into()),
            ..GitConfig::default()
        };
        assert_eq!(
            git_remote(&reg("github", None), &explicit).unwrap(),
            "https://git.example"
        );
    }
}
