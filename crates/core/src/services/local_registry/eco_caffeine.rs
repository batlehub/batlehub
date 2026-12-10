//! Caffeine packs (RFC 0055): the publish validator and the reads.
//!
//! The archive is read by the [`PackArchiver`] port (codec-free core); what is
//! here needs the database: whether each `requires` entry is held and visible
//! to the publisher, and the version rows as caffeine reads them.

use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;

use super::{CoreError, Identity, LocalRegistryService, PublishValidator};
use crate::entities::{Action, PackageId, PublishedPackage, Verdict};
use crate::ports::{PackArchiver, PackMeta, PackRequire};

/// The edge check of a caffeine coordinate, for a clean `400` before anything
/// else: one path segment, not `-` (the `-/…` routes' prefix), and a semver
/// version (RFC 0055 §4.3, §15 r22).
pub fn validate_caffeine_coordinate(name: &str, version: &str) -> Result<(), CoreError> {
    super::validate_publish_coordinate(name, version)?;
    if name == "-" || name.contains('/') {
        return Err(CoreError::InvalidInput(format!(
            "'{name}' is not a pack name"
        )));
    }
    semver::Version::parse(version)
        .map_err(|e| CoreError::InvalidInput(format!("version {version} is not semver: {e}")))?;
    Ok(())
}

/// The caffeine [`PublishValidator`]: the archive's own rules, then every hub
/// `requires` entry held here and visible to the publisher.
pub struct CaffeineValidator {
    svc: Arc<LocalRegistryService>,
    archiver: Arc<dyn PackArchiver>,
    caller: Identity,
    /// `index_metadata.provenance`: `{"kind": "publish"}` for a `PUT`, the
    /// forge, repo, ref and commit for an import (RFC 0055 §4.2).
    provenance: serde_json::Value,
}

impl CaffeineValidator {
    pub fn new(
        svc: Arc<LocalRegistryService>,
        archiver: Arc<dyn PackArchiver>,
        caller: Identity,
    ) -> Arc<Self> {
        Self::with_provenance(
            svc,
            archiver,
            caller,
            serde_json::json!({ "kind": "publish" }),
        )
    }

    /// The same validator, recording where the archive came from.
    pub fn with_provenance(
        svc: Arc<LocalRegistryService>,
        archiver: Arc<dyn PackArchiver>,
        caller: Identity,
        provenance: serde_json::Value,
    ) -> Arc<Self> {
        Arc::new(Self {
            svc,
            archiver,
            caller,
            provenance,
        })
    }
}

#[async_trait::async_trait]
impl PublishValidator for CaffeineValidator {
    async fn validate(
        &self,
        artifact: &Bytes,
        package: &PackageId,
    ) -> Result<serde_json::Value, CoreError> {
        let (archiver, bytes) = (Arc::clone(&self.archiver), artifact.clone());
        let (name, version) = (package.name.clone(), package.version.clone());
        let meta = tokio::task::spawn_blocking(move || archiver.validate(&bytes, &name, &version))
            .await
            .map_err(|e| CoreError::Other(anyhow::anyhow!("validating the pack: {e}")))??;
        self.svc
            .check_requires(&package.registry, &meta, &self.caller)
            .await?;
        Ok(serde_json::json!({
            "size": artifact.len(),
            "description": meta.description,
            "keywords": meta.keywords,
            "requires": meta.requires,
            "provenance": self.provenance,
        }))
    }
}

/// [`LocalRegistryService::caffeine_pack`]'s answer.
pub struct CaffeinePack {
    /// `best_latest` over the listed versions that are not yanked; `None`
    /// when none qualifies.
    pub latest: Option<String>,
    /// Newest first: visible, listed, unblocked and not held by a verdict.
    pub versions: Vec<PublishedPackage>,
}

/// What keeps a version from being served, as its metadata reports it.
pub enum CaffeineHold {
    Verdict(Box<Verdict>),
    /// The verdict store could not be read: held, failing closed.
    Unknown,
}

/// What a caffeine registry tells its clients about git sources (RFC 0055
/// §4.3): advice the client applies, not a control. Absent from config: allow,
/// any host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaffeineGitPolicy {
    pub deny_direct_git: bool,
    /// With git allowed: the hosts clients may fetch from; empty means any.
    pub allowed_git_hosts: Vec<String>,
}

/// One `-/search` row (RFC 0055 §4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaffeineSearchHit {
    pub name: String,
    pub description: Option<String>,
    pub latest: String,
    pub publisher: Option<String>,
}

/// The most names one search reads (RFC 0055 §4.3, §10.3).
pub const CAFFEINE_SEARCH_CANDIDATES: usize = 2_000;
const SEARCH_MAX_WORDS: usize = 10;
const SEARCH_MAX_WORD_CHARS: usize = 64;

/// [`LocalRegistryService::caffeine_version`]'s answer.
pub struct CaffeineVersion {
    pub row: PublishedPackage,
    pub hold: Option<CaffeineHold>,
}

impl LocalRegistryService {
    /// Refuse a pack whose hub `requires` are not all held here and visible to
    /// `caller`, listing every one; absent and hidden read the same, so the
    /// check is no oracle (RFC 0055 §4.4). Checked at publish only (§15 r21).
    pub(super) async fn check_requires(
        &self,
        registry: &str,
        meta: &PackMeta,
        caller: &Identity,
    ) -> Result<(), CoreError> {
        let mut missing = Vec::new();
        for (dep, req) in &meta.requires {
            let PackRequire::Hub { hub, version } = req else {
                continue;
            };
            match self.caffeine_version(registry, hub, version, caller).await {
                Ok(_) => {}
                Err(
                    CoreError::NotFound(_)
                    | CoreError::NotFoundWithheld(_)
                    | CoreError::AccessDenied(_)
                    | CoreError::InvalidInput(_),
                ) => missing.push(format!("\n  {dep} (hub: {hub} @ {version})")),
                Err(e) => return Err(e),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        Err(CoreError::InvalidInput(format!(
            "{} {} requires packs this registry does not hold or you cannot see:{}",
            meta.name,
            meta.version,
            missing.concat()
        )))
    }

    /// `-/packs/{name}`: the versions `identity` may list, newest first, and
    /// `latest` (RFC 0055 §4.3). Yanked versions are listed and never latest;
    /// unlisted, blocked and verdict-held ones are absent. A verdict store
    /// error hides every version rather than showing an unjudged one.
    pub async fn caffeine_pack(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
    ) -> Result<CaffeinePack, CoreError> {
        self.caffeine_read_access(registry, name, identity, || {
            CoreError::NotFoundWithheld(format!(
                "pack '{name}' not found in local registry '{registry}'"
            ))
        })
        .await?;
        let versions = self
            .load_visible_versions_or_not_found(registry, name, identity, "pack")
            .await?;
        Ok(self.caffeine_listed(registry, name, versions).await)
    }

    /// The visible `versions` of one pack minus those a verdict holds, newest
    /// first, with their `latest`. A verdict store error hides every version.
    async fn caffeine_listed(
        &self,
        registry: &str,
        name: &str,
        versions: Vec<PublishedPackage>,
    ) -> CaffeinePack {
        let held = match self.caffeine_holds(registry, name).await {
            Ok(held) => held,
            Err(e) => {
                tracing::warn!(registry, pack = name, error = %e, "verdicts unreadable; hiding every version");
                return CaffeinePack {
                    latest: None,
                    versions: Vec::new(),
                };
            }
        };
        let mut versions: Vec<_> = versions
            .into_iter()
            .filter(|p| !held.contains_key(&p.version))
            .collect();
        versions
            .sort_by(|a, b| crate::services::version_order::newest_first(&a.version, &b.version));
        let candidates: Vec<String> = versions
            .iter()
            .filter(|p| !p.yanked)
            .map(|p| p.version.clone())
            .collect();
        CaffeinePack {
            latest: crate::services::blocking::best_latest(&candidates),
            versions,
        }
    }

    /// `-/policy`: what this registry's config tells clients about git, read
    /// on each request so a reload applies to the next one (RFC 0055 §4.3).
    /// Listing rights, like the reads it precedes (§15 r13).
    pub async fn caffeine_policy(
        &self,
        registry: &str,
        identity: &Identity,
    ) -> Result<CaffeineGitPolicy, CoreError> {
        crate::services::authz::authorize_listing(
            &self.hot,
            &PackageId::registry_document(registry, "_policy", "latest"),
            identity,
            Action::ReleasesList,
        )
        .await?;
        Ok(self
            .hot
            .read()
            .await
            .caffeine_policy
            .get(registry)
            .cloned()
            .unwrap_or_default())
    }

    /// `-/search` (RFC 0055 §4.3): at most `limit` packs whose `latest`
    /// matches every word of `q`, case-insensitively, as a substring of the
    /// name, the description or a keyword; the exact name first, then by name.
    ///
    /// Each candidate goes through the versions list's own path, so a pack
    /// the caller may not list, and a version yanked, unlisted, blocked or
    /// held, never shows. At most [`CAFFEINE_SEARCH_CANDIDATES`] names are
    /// read, walked in order until `limit` rows are found: each costs the
    /// per-pack listing's queries (its versions, its blocks, its verdicts),
    /// so the worst case is that times 2 000, never every row of the registry.
    /// A storage error is the caller's, never an empty answer.
    pub async fn caffeine_search(
        &self,
        registry: &str,
        q: &str,
        limit: usize,
        identity: &Identity,
    ) -> Result<Vec<CaffeineSearchHit>, CoreError> {
        let words: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
        if words.len() > SEARCH_MAX_WORDS {
            return Err(CoreError::InvalidInput(format!(
                "a search has at most {SEARCH_MAX_WORDS} words"
            )));
        }
        if let Some(w) = words
            .iter()
            .find(|w| w.chars().count() > SEARCH_MAX_WORD_CHARS)
        {
            return Err(CoreError::InvalidInput(format!(
                "a search word has at most {SEARCH_MAX_WORD_CHARS} characters: {w}"
            )));
        }
        crate::services::authz::authorize_listing(
            &self.hot,
            &PackageId::registry_document(registry, "_search", "latest"),
            identity,
            Action::ReleasesList,
        )
        .await?;
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let mut names = self.backend.list_package_names(registry).await?;
        names.sort_unstable();
        names.dedup();
        if let [word] = words.as_slice() {
            if let Some(i) = names.iter().position(|n| n.to_lowercase() == *word) {
                let exact = names.remove(i);
                names.insert(0, exact);
            }
        }
        names.truncate(CAFFEINE_SEARCH_CANDIDATES);
        let (_, grant_rows) = self.readable_packages(registry, identity).await?;

        let mut hits = Vec::new();
        for name in names {
            if hits.len() >= limit {
                break;
            }
            let versions = match self
                .load_visible_versions_in(registry, &name, identity, Some(&grant_rows))
                .await
            {
                Ok(v) => v,
                Err(
                    CoreError::AccessDenied(_)
                    | CoreError::NotFound(_)
                    | CoreError::NotFoundWithheld(_),
                ) => continue,
                Err(e) => return Err(e),
            };
            let pack = self.caffeine_listed(registry, &name, versions).await;
            let Some(row) = pack
                .latest
                .and_then(|l| pack.versions.into_iter().find(|p| p.version == l))
            else {
                continue;
            };
            let description = row.index_metadata["description"]
                .as_str()
                .map(str::to_owned);
            let mut fields = vec![name.to_lowercase()];
            fields.extend(description.as_deref().map(str::to_lowercase));
            fields.extend(
                row.index_metadata["keywords"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|k| k.as_str().map(str::to_lowercase)),
            );
            if !words.iter().all(|w| fields.iter().any(|f| f.contains(w))) {
                continue;
            }
            hits.push(CaffeineSearchHit {
                name,
                description,
                latest: row.version,
                publisher: row.published_by,
            });
        }
        Ok(hits)
    }

    /// `-/packs/{name}/{version}`: one version by coordinate, yanked and
    /// unlisted ones included, a blocked one refused, with its hold if any.
    pub async fn caffeine_version(
        &self,
        registry: &str,
        name: &str,
        version: &str,
        identity: &Identity,
    ) -> Result<CaffeineVersion, CoreError> {
        let not_found =
            || CoreError::NotFound(format!("{name} {version} is not published in '{registry}'"));
        self.caffeine_read_access(registry, name, identity, || {
            CoreError::NotFoundWithheld(format!(
                "{name} {version} is not published in '{registry}'"
            ))
        })
        .await?;
        self.check_prerelease_access(registry, version, identity)
            .await?;
        let row = self
            .get_version_meta(registry, name, version)
            .await?
            .ok_or_else(not_found)?;
        let row = self
            .filter_by_grants(registry, name, vec![row], identity, None)
            .await?
            .pop()
            .ok_or_else(not_found)?;
        if let Some(repo) = &self.package_repo {
            if repo
                .blocked_versions(registry, name)
                .await?
                .iter()
                .any(|v| v == version)
            {
                return Err(CoreError::access_denied(format!(
                    "{name} {version} is blocked"
                )));
            }
        }
        Ok(self.with_hold(row).await)
    }

    /// The read check of every pack route, with a visibility refusal answered
    /// as `absent()`, the route's own answer for a name never published: a
    /// hidden pack is absent, not forbidden (RFC 0055 §6.P obs. 11). The
    /// grants run first, so a caller refused at that tier gets the same `403`
    /// for a hidden pack as for an absent one.
    pub async fn caffeine_read_access(
        &self,
        registry: &str,
        name: &str,
        identity: &Identity,
        absent: impl FnOnce() -> CoreError,
    ) -> Result<(), CoreError> {
        self.check_read_grants(registry, name, identity, true)
            .await?;
        match self.check_visibility(registry, name, identity).await {
            Err(CoreError::AccessDenied(_)) => Err(absent()),
            other => other,
        }
    }

    /// A version as stored, with its hold, read with no rights check — for
    /// the publish answer, whose caller has just been authorised to write it.
    pub async fn caffeine_stored(
        &self,
        registry: &str,
        name: &str,
        version: &str,
    ) -> Result<CaffeineVersion, CoreError> {
        let row = self
            .get_version_meta(registry, name, version)
            .await?
            .ok_or_else(|| {
                CoreError::NotFound(format!("{name} {version} is not published in '{registry}'"))
            })?;
        Ok(self.with_hold(row).await)
    }

    async fn with_hold(&self, row: PublishedPackage) -> CaffeineVersion {
        let hold = match self.caffeine_holds(&row.registry, &row.name).await {
            Ok(mut held) => held
                .remove(&row.version)
                .map(|v| CaffeineHold::Verdict(Box::new(v))),
            Err(e) => {
                tracing::warn!(registry = %row.registry, pack = %row.name, error = %e, "verdicts unreadable; reporting a hold");
                Some(CaffeineHold::Unknown)
            }
        };
        CaffeineVersion { row, hold }
    }

    /// The verdict behind a refused archive read, when the caller may read
    /// the version at all — so the refusal can be the kind's hold answer
    /// (RFC 0055 §15 r19) without telling a stranger the version exists.
    ///
    /// The verdict gate runs first in the chain, so a version it holds is
    /// refused by it; the one miss is an exempted hold refused by another
    /// rule, which then reads as the hold.
    pub async fn caffeine_hold_behind(
        &self,
        registry: &str,
        name: &str,
        version: &str,
        identity: &Identity,
    ) -> Option<Verdict> {
        let pkg = PackageId::new(registry, name, version);
        crate::services::authz::authorize_grants_public(
            &self.hot,
            &pkg,
            identity,
            Action::ReleasesRead,
        )
        .await
        .ok()?;
        self.check_visibility(registry, name, identity).await.ok()?;
        self.caffeine_holds(registry, name)
            .await
            .ok()?
            .remove(version)
    }

    /// The versions of `name` a verdict keeps from being listed, under the
    /// registry's current `[security]` mode; empty without `[security]`.
    async fn caffeine_holds(
        &self,
        registry: &str,
        name: &str,
    ) -> Result<HashMap<String, Verdict>, CoreError> {
        let (verdicts, mode) = {
            let hot = self.hot.read().await;
            let Some(policy) = hot.security.get(registry) else {
                return Ok(HashMap::new());
            };
            (hot.verdicts.clone(), policy.mode)
        };
        let Some(verdicts) = verdicts else {
            return Ok(HashMap::new());
        };
        let now = chrono::Utc::now();
        Ok(verdicts
            .list_for_package(registry, name)
            .await?
            .into_iter()
            .filter(|v| v.hides_from_listings_under(now, mode))
            .map(|v| (v.package.version.clone(), v))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_coordinate_is_one_semver_segment_and_never_the_dash() {
        assert!(validate_caffeine_coordinate("notify", "2.1.0").is_ok());
        assert!(validate_caffeine_coordinate("notify", "2.1.0-rc.1").is_ok());
        for (name, version) in [
            ("-", "1.0.0"),
            ("a/b", "1.0.0"),
            ("..", "1.0.0"),
            ("notify", "1.0"),
            ("notify", "../../etc/x"),
            ("notify", ""),
        ] {
            assert!(
                matches!(
                    validate_caffeine_coordinate(name, version),
                    Err(CoreError::InvalidInput(_))
                ),
                "{name} {version}"
            );
        }
    }
}
