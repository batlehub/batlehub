//! Forge-specific registry settings (RFC 0019 §4.1).
//!
//! `[registries.refs]` today; `[registries.raw]` and `[registries.api_reads]`
//! arrive with phase 3 and sit beside it here. All three mean something only
//! on a `github`, `gitlab` or `forgejo` registry, and validation refuses them
//! anywhere else — the same class as `index_url` on a non-cargo registry: a
//! silently ignored option is a misconfiguration that looks like a proxy bug.

use serde::{Deserialize, Serialize};

/// `[registries.refs]` — how long a ref → commit resolution is trusted.
///
/// Resolution itself always runs; it is what builds the cache key. These two
/// numbers decide how often the forge is asked again, and so how quickly a
/// moved tag or an advanced branch is noticed — and how many API calls a
/// busy registry spends noticing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct RefsConfig {
    /// How long a branch → commit resolution is trusted. Default 60 s.
    #[serde(default = "default_branch_ttl_secs")]
    pub branch_ttl_secs: u64,
    /// How long a tag → commit resolution is trusted. Tags can move; default
    /// one hour, which is also the detection latency of a moved tag.
    #[serde(default = "default_tag_ttl_secs")]
    pub tag_ttl_secs: u64,
    /// What following a branch does: `"warn"` (default) or `"deny"`. A
    /// registry that must be reproducible sets `deny` and every mutable
    /// coordinate is refused.
    #[serde(default = "default_mutable_refs")]
    pub mutable_refs: String,
    /// What a tag that has moved — and a release asset whose digest changed —
    /// does: `"deny"` (default) or `"warn"`.
    #[serde(default = "default_tag_moved")]
    pub tag_moved: String,
}

impl Default for RefsConfig {
    fn default() -> Self {
        Self {
            branch_ttl_secs: default_branch_ttl_secs(),
            tag_ttl_secs: default_tag_ttl_secs(),
            mutable_refs: default_mutable_refs(),
            tag_moved: default_tag_moved(),
        }
    }
}

fn default_branch_ttl_secs() -> u64 {
    60
}

fn default_tag_ttl_secs() -> u64 {
    3600
}

fn default_mutable_refs() -> String {
    "warn".to_owned()
}

fn default_tag_moved() -> String {
    "deny".to_owned()
}

impl RefsConfig {
    /// The two actions as core reads them; `None` when a value does not
    /// parse, which validation refuses at load.
    pub fn actions(
        &self,
    ) -> Option<(
        batlehub_core::entities::RefAction,
        batlehub_core::entities::RefAction,
    )> {
        Some((
            batlehub_core::entities::RefAction::parse(&self.mutable_refs)?,
            batlehub_core::entities::RefAction::parse(&self.tag_moved)?,
        ))
    }
}

/// The floor under `branch_ttl_secs`: below it a busy branch is re-resolved
/// on nearly every request, which is a rate-limit self-DoS (RFC 0019 §4.3).
pub const MIN_BRANCH_TTL_SECS: u64 = 10;

// ── `[registries.raw]` (RFC 0019 §4.1, phase 3) ───────────────────────────────

/// Raw file serving, **off unless written**.
///
/// Raw was implicitly on for all three forges before this section existed:
/// `raw.githubusercontent.com`, Forgejo's `raw/`, GitLab's `/-/raw/`. Turning
/// it off by default is the behaviour change RFC 0019 §9 states, and the
/// first refused request answers with a body that says exactly this.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct RawConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Ceiling on one raw file. Must be set when `enabled`, and must not
    /// exceed `[limits].max_artifact_size_bytes` — a number the global limit
    /// would silently win over is a lie.
    #[serde(default = "default_raw_max_size")]
    pub max_size_bytes: u64,
    /// `owner/repo` globs (`cli/*`). Empty allows any repository.
    #[serde(default)]
    pub repos: Vec<String>,
    /// Refuse a branch ref for raw content.
    #[serde(default)]
    pub require_pinned: bool,
    /// `"warn"` | `"deny"` | `"ignore"` for shell, PowerShell, Python and
    /// batch payloads. **Absent means `deny` on a registry with
    /// `[registries.security]`** and `warn` on any other (RFC 0019 §11 q2,
    /// decided 2026-09-04): opting into a quarantine is opting into "nothing
    /// unscanned is served", and a script passed through is the one artifact
    /// no scanner here reads.
    #[serde(default)]
    pub scripts: Option<String>,
}

impl Default for RawConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_size_bytes: default_raw_max_size(),
            repos: Vec::new(),
            require_pinned: false,
            scripts: None,
        }
    }
}

fn default_raw_max_size() -> u64 {
    10 * 1024 * 1024
}

impl RawConfig {
    /// The action for script payloads, given whether this registry has a
    /// `[registries.security]` profile.
    pub fn scripts_action(
        &self,
        has_security: bool,
    ) -> Option<batlehub_core::entities::ScriptAction> {
        match &self.scripts {
            Some(s) => batlehub_core::entities::ScriptAction::parse(s),
            None if has_security => Some(batlehub_core::entities::ScriptAction::Deny),
            None => Some(batlehub_core::entities::ScriptAction::Warn),
        }
    }

    /// The policy as the read path reads it.
    pub fn policy(&self, has_security: bool) -> batlehub_core::entities::RawPolicy {
        batlehub_core::entities::RawPolicy {
            enabled: self.enabled,
            max_size_bytes: self.max_size_bytes,
            repos: self.repos.clone(),
            require_pinned: self.require_pinned,
            scripts: self
                .scripts_action(has_security)
                .unwrap_or(batlehub_core::entities::ScriptAction::Warn),
        }
    }
}

/// `[registries.api_reads]` — the typed read-only JSON routes to add beside
/// the release listing (RFC 0019 §4.1).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct ApiReadsConfig {
    /// `tags`, `commits`, `branches`, `repository` (GitHub only, ADR-0003).
    /// Nothing else is accepted: `contents`
    /// and `git/blobs` are raw by another door, and an unknown family would
    /// proxy writes.
    #[serde(default)]
    pub families: Vec<String>,
}

impl ApiReadsConfig {
    pub fn parsed(&self) -> Option<Vec<batlehub_core::entities::ApiReadFamily>> {
        self.families
            .iter()
            .map(|f| batlehub_core::entities::ApiReadFamily::parse(f))
            .collect()
    }
}

/// A `repos` entry is `owner/repo`, each half a literal or `*`.
pub fn valid_repo_glob(pattern: &str) -> bool {
    let Some((owner, repo)) = pattern.split_once('/') else {
        return false;
    };
    let seg_ok = |s: &str| {
        !s.is_empty()
            && (s == "*"
                || s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    };
    seg_ok(owner) && seg_ok(repo) && !pattern.contains("..")
}

// ── `[registries.git]` (RFC 0056 §4.1) ────────────────────────────────────────

const MIB: u64 = 1024 * 1024;

/// What one resolving object costs the byte budget beside a repository's packs
/// (the per-object inflation cap, RFC 0056 §14 q10, q21).
pub const GIT_RESOLVING_OBJECT_BYTES: u64 = 16 * MIB;

/// `[registries.git]` — clones served from mirrored forge repositories (RFC
/// 0056). **Off unless written**: absent, or `enabled = false`, every git path
/// answers the registry's `404` and nothing is fetched.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Repository globs: `owner/repo` on GitHub and Forgejo,
    /// `group[/subgroup…]/repo` on GitLab, each segment a literal or `*`.
    /// **Empty is an error when enabled, not "any"**: every entry is a mirror
    /// in storage and a fetch upstream. `"*/*"` is accepted and warned.
    #[serde(default)]
    pub repos: Vec<String>,
    /// The ref namespaces mirrored and advertised; only patterns under
    /// `refs/heads/` and `refs/tags/`. Default both, whole.
    #[serde(default = "default_git_refs")]
    pub refs: Vec<String>,
    /// The cap on one repository's packs, in bytes. Default 120 MiB; `2 ×
    /// max_repo_bytes + 16 MiB` must fit `[server.git] memory_budget_bytes`.
    #[serde(default = "default_max_repo_bytes")]
    pub max_repo_bytes: u64,
    /// The git host, `https://` only (the mirror fetch carries the forge
    /// token). Absent: derived from the registry's `upstream`.
    #[serde(default)]
    pub remote: Option<String>,
    /// How long a repository dropped from `repos` keeps its mirror before the
    /// git sweep deletes it (RFC 0056 §14 q12). Default 30.
    #[serde(default = "default_removed_grace_days")]
    pub removed_grace_days: u32,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            repos: Vec::new(),
            refs: default_git_refs(),
            max_repo_bytes: default_max_repo_bytes(),
            remote: None,
            removed_grace_days: default_removed_grace_days(),
        }
    }
}

fn default_git_refs() -> Vec<String> {
    vec!["refs/heads/*".to_owned(), "refs/tags/*".to_owned()]
}

fn default_max_repo_bytes() -> u64 {
    120 * MIB
}

fn default_removed_grace_days() -> u32 {
    30
}

/// `[server.git]` — process-wide git serving settings (RFC 0056 §6.6).
/// Restart-only: the budget is built once and shared.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitServerConfig {
    /// Bytes of packs held in memory at once by every git path together.
    /// Default 256 MiB, inside the chart's default 512Mi (§14 q9, q22).
    #[serde(default = "default_memory_budget_bytes")]
    pub memory_budget_bytes: u64,
}

impl Default for GitServerConfig {
    fn default() -> Self {
        Self {
            memory_budget_bytes: default_memory_budget_bytes(),
        }
    }
}

fn default_memory_budget_bytes() -> u64 {
    256 * MIB
}

impl GitConfig {
    /// Whether `max_repo_bytes` can ever be consolidated inside `budget`:
    /// twice the repository plus one resolving object (§14 q9).
    pub fn fits_budget(&self, budget: u64) -> bool {
        self.max_repo_bytes
            .checked_mul(2)
            .and_then(|b| b.checked_add(GIT_RESOLVING_OBJECT_BYTES))
            .is_some_and(|need| need <= budget)
    }
}

/// A `[git] repos` entry (RFC 0056 §4.3, §7.3): two segments, or 2 to 20 when
/// `nested` (GitLab groups); each `*` or `[A-Za-z0-9._-]+`, never `.`, `..`
/// or `-` (so GitLab's `/-/` routes are never a repository path).
pub fn valid_git_repo_glob(pattern: &str, nested: bool) -> bool {
    let segments: Vec<&str> = pattern.split('/').collect();
    let count_ok = if nested {
        (2..=20).contains(&segments.len())
    } else {
        segments.len() == 2
    };
    count_ok
        && segments.iter().all(|s| {
            *s == "*"
                || (!s.is_empty()
                    && !matches!(*s, "." | ".." | "-")
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        })
}

/// A `[git] refs` pattern: under `refs/heads/` or `refs/tags/`, at most one
/// `*`, and nothing git refuses in a ref name.
pub fn valid_git_ref_pattern(pattern: &str) -> bool {
    let Some(rest) = pattern
        .strip_prefix("refs/heads/")
        .or_else(|| pattern.strip_prefix("refs/tags/"))
    else {
        return false;
    };
    !rest.is_empty()
        && rest.matches('*').count() <= 1
        && !rest.contains("..")
        && !rest.contains("//")
        && !rest.ends_with('/')
        && !rest
            .chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '[' | '\\'))
}
