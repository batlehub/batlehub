//! `caffeine import` (RFC 0055 §4.6, §6.5): a pack from a forge registry,
//! imported as you. Not `import --tag`, which runs a registry's configured
//! release-asset imports (RFC 0021).

use anyhow::Result;
use clap::Subcommand;
use serde_json::Value;

use crate::api::BatleHubClient;
use crate::exit::{ApiError, CliError, ExitCode};

#[derive(Subcommand)]
pub enum CaffeineCommand {
    /// Import a pack from a forge registry at a tag or branch, resolved to its commit
    Import {
        /// The caffeine registry that will hold the pack
        registry: String,
        /// The forge registry (`github`, `gitlab` or `forgejo` kind) to read from
        #[arg(long)]
        from: String,
        /// `owner/repo` on that forge (GitLab: the project path)
        repo: String,
        /// A tag or a branch; a commit SHA is refused
        #[arg(long = "ref")]
        git_ref: String,
        /// The pack's folder in the repository (default: its root)
        #[arg(long)]
        subdir: Option<String>,
        /// The pack's name, as its `pack.yaml` says (default: the repo's last segment)
        #[arg(long)]
        name: Option<String>,
    },
}

pub async fn run(cmd: CaffeineCommand, client: &BatleHubClient, json: bool) -> Result<()> {
    let CaffeineCommand::Import {
        registry,
        from,
        repo,
        git_ref,
        subdir,
        name,
    } = cmd;
    let name = name.unwrap_or_else(|| repo.rsplit('/').next().unwrap_or(&repo).to_owned());
    let body = serde_json::json!({
        "from": from, "repo": repo, "ref": git_ref, "subdir": subdir, "name": name,
    });
    let resp: Value = match client
        .post(
            &format!("/api/v1/admin/registries/{registry}/caffeine/import"),
            &body,
        )
        .await
    {
        Ok(resp) => resp,
        Err(e) => return Err(with_hint(e)),
    };
    if json {
        return crate::render::data(&resp);
    }
    let pack = &resp["pack"];
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let (version, sha) = (text(&pack["version"]), text(&pack["sha256"]));
    if resp["created"] == false {
        println!(
            "imported {name} {version}: already held with the same sha256 {}…",
            short(&sha)
        );
    } else {
        let url = pack["provenance"]["url"]
            .as_str()
            .map_or_else(|| format!("{from}:{repo}"), str::to_owned);
        println!(
            "imported {name} {version} from {url} @ {} (sha256 {}…)",
            short(&text(&pack["provenance"]["commit"])),
            short(&sha)
        );
    }
    if let Some(held) = resp["held"].as_str() {
        println!("  held: {held}");
        println!("hint: batlehub-cli wait {registry}/{name}@{version}");
    }
    Ok(())
}

fn short(s: &str) -> &str {
    s.get(..8).unwrap_or(s)
}

/// The refusals whose next step the message already names (§4.6): a pack
/// named otherwise, and the dependencies to import first.
fn with_hint(e: anyhow::Error) -> anyhow::Error {
    let Some(api) = e.downcast_ref::<ApiError>() else {
        return e;
    };
    let hint = if let Some(rest) = api.message.split("is named '").nth(1) {
        rest.split('\'').next().map(|n| format!("pass --name {n}"))
    } else if api
        .message
        .contains("requires packs this registry does not hold")
    {
        let deps: Vec<&str> = api
            .message
            .lines()
            .skip(1)
            .filter_map(|l| l.trim().split(' ').next())
            .collect();
        (!deps.is_empty()).then(|| format!("import {} first", deps.join(", ")))
    } else {
        None
    };
    match hint {
        Some(hint) => CliError::new(ExitCode::from_status(api.status), api.message.clone())
            .hint(hint)
            .into(),
        None => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint_of(status: u16, message: &str) -> Option<String> {
        let e = with_hint(
            ApiError::from_body(
                status,
                &serde_json::json!({ "message": message }).to_string(),
            )
            .into(),
        );
        e.downcast_ref::<CliError>().and_then(|c| c.hint.clone())
    }

    #[test]
    fn the_hints_name_the_next_step() {
        assert_eq!(
            hint_of(
                400,
                "pack.yaml in packs/notify is named 'notifier', not 'notify'"
            )
            .as_deref(),
            Some("pass --name notifier")
        );
        assert_eq!(
            hint_of(
                400,
                "site-care 1.4.0 requires packs this registry does not hold or you cannot see:\n  \
                 tools (git: https://github.com/acme/caffeine-tools @ v0.3.0) — a hub version can \
                 only require hub packs\n  fmt (hub: fmt @ 0.4.0)"
            )
            .as_deref(),
            Some("import tools, fmt first")
        );
        assert_eq!(
            hint_of(404, "github: acme/notify has no tag or branch 'v9'"),
            None
        );
    }
}
