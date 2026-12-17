//! The integrity check of a Hugging Face Xet file as the console shows it
//! (RFC 0058 §4.5, §14 q61): read from `hf_file_passes`, never polled.

use std::collections::HashMap;

use serde::Serialize;
use utoipa::ToSchema;

use batlehub_core::ports::{HfIntegrityRow, HfIntegrityState};
use batlehub_core::services::hot_config::HotConfigLock;

/// Where a file's integrity check is, in the order a file goes through it,
/// the two failures apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityStateDto {
    /// The Xet hash runs; the file's last term is held.
    Verifying,
    /// Released; the SHA-256 audit runs behind.
    Auditing,
    Verified,
    XetHashMismatch,
    Sha256Mismatch,
}

impl From<HfIntegrityState> for IntegrityStateDto {
    fn from(s: HfIntegrityState) -> Self {
        match s {
            HfIntegrityState::Verifying => Self::Verifying,
            HfIntegrityState::Auditing => Self::Auditing,
            HfIntegrityState::Verified => Self::Verified,
            HfIntegrityState::XetHashMismatch => Self::XetHashMismatch,
            HfIntegrityState::Sha256Mismatch => Self::Sha256Mismatch,
        }
    }
}

/// The badge of a commit or a repository: its least advanced Xet file, a
/// failure first.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct IntegrityDto {
    pub state: IntegrityStateDto,
    /// The file's path in its repository.
    pub file: String,
    /// Percent of the running stage hashed, as of its last checkpoint;
    /// absent once the check has ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
}

/// Percent of `size` the running stage of `row` has hashed.
pub(crate) fn percent(row: &HfIntegrityRow) -> Option<u8> {
    let running = matches!(
        row.pass.integrity(),
        HfIntegrityState::Verifying | HfIntegrityState::Auditing
    );
    let size = row.origin.size;
    (running && size > 0).then(|| {
        let p = u128::from(row.pass.progress().min(size)) * 100 / u128::from(size);
        u8::try_from(p).unwrap_or(100)
    })
}

/// The badge of `rows`, `None` when there is none.
pub(crate) fn badge<'a>(
    rows: impl IntoIterator<Item = &'a HfIntegrityRow>,
) -> Option<IntegrityDto> {
    rows.into_iter()
        .min_by_key(|r| r.pass.integrity())
        .map(|r| IntegrityDto {
            state: r.pass.integrity().into(),
            file: r.origin.path.clone(),
            progress: percent(r),
        })
}

/// The Xet file passes of `repositories`' read commits, one row per
/// (commit, file); empty off a `huggingface` registry, and on a failed read
/// (the badge is an indicator, the page still answers).
pub(crate) async fn rows(
    hot: &HotConfigLock,
    registry: &str,
    repositories: &[String],
) -> Vec<HfIntegrityRow> {
    let store = {
        let hot = hot.read().await;
        if !hot.huggingface.contains_key(registry) {
            return Vec::new();
        }
        hot.huggingface_hosted.clone()
    };
    store
        .commit_integrity(registry, repositories)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(registry, error = %e, "integrity: the badge read failed");
            Vec::new()
        })
}

/// [`badge`] of each group of `rows`, grouped by `key`.
pub(crate) fn badges_by<K: std::hash::Hash + Eq>(
    rows: &[HfIntegrityRow],
    key: impl Fn(&HfIntegrityRow) -> K,
) -> HashMap<K, IntegrityDto> {
    let mut grouped: HashMap<K, Vec<&HfIntegrityRow>> = HashMap::new();
    for r in rows {
        grouped.entry(key(r)).or_default().push(r);
    }
    grouped
        .into_iter()
        .filter_map(|(k, rs)| badge(rs).map(|b| (k, b)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use batlehub_core::ports::{HfFilePass, HfPassOrigin, HfPassVerdict};

    fn row(path: &str, pass: HfFilePass) -> HfIntegrityRow {
        HfIntegrityRow {
            registry: "hf".to_owned(),
            file_hash: "0".repeat(64),
            origin: HfPassOrigin {
                repository: "org/m".to_owned(),
                commit: "c".to_owned(),
                path: path.to_owned(),
                size: 200,
            },
            pass,
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn the_badge_shows_a_failure_first_then_the_least_advanced_file() {
        use HfPassVerdict::{Mismatch, Verified};
        let verifying = row(
            "a",
            HfFilePass {
                offset: 50,
                ..HfFilePass::default()
            },
        );
        let auditing = row(
            "b",
            HfFilePass {
                verdict: Some(Verified),
                audit_offset: 150,
                ..HfFilePass::default()
            },
        );
        let verified = row(
            "c",
            HfFilePass {
                verdict: Some(Verified),
                audit_verdict: Some(Verified),
                ..HfFilePass::default()
            },
        );
        let b = badge([&verified, &auditing, &verifying]).expect("badge");
        assert_eq!(
            (b.state, b.file.as_str(), b.progress),
            (IntegrityStateDto::Verifying, "a", Some(25))
        );
        let b = badge([&verified, &auditing]).expect("badge");
        assert_eq!(
            (b.state, b.progress),
            (IntegrityStateDto::Auditing, Some(75))
        );
        let b = badge([&verified]).expect("badge");
        assert_eq!((b.state, b.progress), (IntegrityStateDto::Verified, None));
        let failed = row(
            "d",
            HfFilePass {
                verdict: Some(Mismatch),
                audit_verdict: Some(Mismatch),
                ..HfFilePass::default()
            },
        );
        let b = badge([&verifying, &failed]).expect("badge");
        assert_eq!(
            (b.state, b.file.as_str()),
            (IntegrityStateDto::Sha256Mismatch, "d")
        );
        assert!(badge(std::iter::empty()).is_none());
    }
}
