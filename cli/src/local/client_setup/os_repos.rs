//! OS and system package repositories: nix (apt, dnf, pacman and apk need no
//! per-target code beyond `render_body`) — body and conflict check.

use super::{is_key, render_body, ConflictCtx, RegistryInfo, TargetId, TargetPlan};
use anyhow::Result;

pub(super) fn nix_body(r: &RegistryInfo, base: &str, p: &mut TargetPlan) -> Result<Option<String>> {
    let mut note = "nix uses a user nix.conf's extra-substituters only for a \
                             user in the daemon's trusted-users (or a URL in its \
                             trusted-substituters): add yourself to trusted-users in /etc/nix/nix.conf"
                            .to_owned();
    if r.mode == "hybrid" {
        note.push_str(&format!(
            "; what is published to {} is signed with its own key: add \
                                 `curl {base}/nix/public-key` to extra-trusted-public-keys",
            r.name
        ));
    }
    p.detail = Some(match p.detail.take() {
        Some(d) => format!("{d}; {note}"),
        None => note,
    });
    Ok(Some(render_body(TargetId::Nix, base)))
}

pub(super) fn nix_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx { env, path, .. } = cx;
    // `substituters =` replaces the list `extra-substituters` adds to.
    let in_file = cx
        .lines()
        .any(|l| is_key(l, "substituters"))
        .then(|| format!("{path} sets substituters, which replaces what the block adds"));
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok(cx.var(&["NIX_USER_CONF_FILES"]).or_else(|| {
        env.vars
            .get("NIX_CONFIG")
            .filter(|c| c.lines().any(|l| is_key(l, "substituters")))
            .map(|_| format!("$NIX_CONFIG sets substituters, read over {path}"))
    }))
}
