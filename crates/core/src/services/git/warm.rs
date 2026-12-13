//! The admin warm path (RFC 0056 §6.5, §14 q19): a registry's mirrors filled
//! ahead of time, one repository at a time, in the background, so a first
//! clone never waits on the forge behind an ingress timeout. Exempt from the
//! hourly quota of first fetches; a glob entry names no repository and is
//! skipped.

use std::sync::Arc;
use std::time::Duration;

use crate::entities::{GitRepo, GitWarmItem, GitWarmJob, GitWarmResult};
use crate::error::CoreError;
use crate::ports::GitMirrorError;

use super::refresh::Waited;
use super::{failure_text, GitFacet, GitService};

/// The longest one repository of a warm job waits on its refresh: the
/// refresh's own deadline (§5.4).
const WARM_WAIT: Duration = Duration::from_secs(600);

/// Why a warm job was not started.
#[derive(Debug, thiserror::Error)]
pub enum GitWarmError {
    #[error("registry '{0}' has no [git] facet")]
    NoFacet(String),
    #[error("'{repo}' is not listed in [registries.git].repos of '{registry}'")]
    NotListed { repo: String, registry: String },
    #[error("'{0}' is not a repository path")]
    NotARepository(String),
    #[error(transparent)]
    Store(#[from] CoreError),
}

impl GitService {
    /// Start a warm job over `names`, or over every `repos` entry that names
    /// no glob when `names` is empty. The job is saved before it starts and
    /// after every repository.
    pub async fn warm(&self, registry: &str, names: &[String]) -> Result<GitWarmJob, GitWarmError> {
        let facet = self
            .facet(registry)
            .await
            .ok_or_else(|| GitWarmError::NoFacet(registry.to_owned()))?;
        let mut repos: Vec<GitRepo> = Vec::new();
        let mut skipped = Vec::new();
        if names.is_empty() {
            for entry in &facet.repos {
                if entry.contains('*') {
                    let owner = entry.split('/').next().unwrap_or(entry);
                    skipped.push(GitWarmItem {
                        repo: entry.clone(),
                        result: GitWarmResult::Skipped,
                        bytes: None,
                        detail: Some(format!(
                            "glob: name the repositories, e.g. `git warm {registry} {owner}/<repo>`"
                        )),
                    });
                } else if let Ok(repo) = GitRepo::parse(facet.kind, registry, entry) {
                    repos.push(repo);
                }
            }
        } else {
            for name in names {
                let path = name.strip_suffix(".git").unwrap_or(name);
                let repo = GitRepo::parse(facet.kind, registry, path)
                    .map_err(|_| GitWarmError::NotARepository(name.clone()))?;
                if !facet.allows(repo.path()) {
                    return Err(GitWarmError::NotListed {
                        repo: name.clone(),
                        registry: registry.to_owned(),
                    });
                }
                repos.push(repo);
            }
        }
        repos.sort();
        repos.dedup();
        let now = chrono::Utc::now();
        let job = GitWarmJob {
            id: uuid::Uuid::new_v4().to_string(),
            registry: registry.to_owned(),
            created_at: now,
            finished_at: repos.is_empty().then_some(now),
            items: repos
                .iter()
                .map(|r| GitWarmItem {
                    repo: r.path().to_owned(),
                    result: GitWarmResult::Pending,
                    bytes: None,
                    detail: None,
                })
                .chain(skipped)
                .collect(),
        };
        let jobs = Arc::clone(&self.hot.read().await.git_warm_jobs);
        jobs.save(&job).await?;
        if !repos.is_empty() {
            let (this, job) = (GitService::new(Arc::clone(&self.hot)), job.clone());
            tokio::spawn(async move { this.run_warm(facet, job, repos).await });
        }
        Ok(job)
    }

    /// A warm job's progress, from wherever it is stored.
    pub async fn warm_job(&self, id: &str) -> Result<Option<GitWarmJob>, CoreError> {
        let jobs = Arc::clone(&self.hot.read().await.git_warm_jobs);
        jobs.get(id).await
    }

    async fn run_warm(&self, facet: Arc<GitFacet>, mut job: GitWarmJob, repos: Vec<GitRepo>) {
        let jobs = Arc::clone(&self.hot.read().await.git_warm_jobs);
        for (i, repo) in repos.iter().enumerate() {
            let item = self.warm_one(&facet, repo).await;
            tracing::info!(%repo, result = ?item.result, job = %job.id, "git warm: repository done");
            if let Some(slot) = job.items.get_mut(i) {
                *slot = item;
            }
            if let Err(e) = jobs.save(&job).await {
                tracing::warn!(job = %job.id, error = %e, "git warm: saving the progress failed");
            }
        }
        job.finished_at = Some(chrono::Utc::now());
        if let Err(e) = jobs.save(&job).await {
            tracing::warn!(job = %job.id, error = %e, "git warm: saving the end of the job failed");
        }
    }

    async fn warm_one(&self, facet: &Arc<GitFacet>, repo: &GitRepo) -> GitWarmItem {
        let item = |result, bytes, detail| GitWarmItem {
            repo: repo.path().to_owned(),
            result,
            bytes,
            detail,
        };
        let (mut policy, _, refreshes) = self.refresh_policy(facet, repo).await;
        policy.warm = true;
        let held = match facet.mirror.snapshot(repo).await {
            Ok(held) => held,
            Err(e) => return item(GitWarmResult::Failed, None, Some(failure_text(&e, repo))),
        };
        if let Some(s) = &held {
            let age = (chrono::Utc::now() - s.fetched_at)
                .to_std()
                .unwrap_or_default();
            if policy.frozen || age < policy.branch_ttl {
                return item(GitWarmResult::Fresh, Some(s.pack_bytes()), None);
            }
        }
        let since = held.as_ref().map(|s| s.fetched_at);
        match refreshes
            .wait(&facet.mirror, repo, &policy, WARM_WAIT, since)
            .await
        {
            Waited::Snapshot(s) => {
                let result = if held.is_some_and(|h| h.generation == s.generation) {
                    GitWarmResult::Fresh
                } else {
                    GitWarmResult::Updated
                };
                item(result, Some(s.pack_bytes()), None)
            }
            Waited::Failed(e @ GitMirrorError::TooLarge) => {
                item(GitWarmResult::TooLarge, None, Some(failure_text(&e, repo)))
            }
            Waited::Failed(e) => item(GitWarmResult::Failed, None, Some(failure_text(&e, repo))),
            Waited::TimedOut => item(
                GitWarmResult::Failed,
                None,
                Some("the refresh did not end within 10 minutes; it keeps running".into()),
            ),
        }
    }
}
