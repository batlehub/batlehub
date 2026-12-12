//! The git client (RFC 0056 §4.1): one `insteadOf` per `[git] repos` entry
//! the caller may clone, each with an identity `pushInsteadOf` so a push still
//! goes to the forge — in `~/.gitconfig`, or as `GIT_CONFIG_*` variables.

use anyhow::{anyhow, bail, Result};

use crate::api::registry::RegistryInfo;
use batlehub_core::services::mise_wire::is_plain_http_url;

/// The registry types that can carry a `[git]` facet.
pub(super) const FORGE_TYPES: [&str; 3] = ["github", "gitlab", "forgejo"];

/// A registry the caller can clone something from.
pub(super) fn clonable(r: &RegistryInfo) -> bool {
    r.git
        .as_ref()
        .is_some_and(|g| g.enabled && !g.repos.is_empty())
}

/// One rewrite: a fetch of anything under `from` goes to `to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub to: String,
    pub from: String,
}

/// The rules for `r`, whose instance URL is `base`: the exact URL for
/// `owner/repo`, the owner prefix for `owner/*`, the whole forge for `*/*`.
/// An entry that starts with a glob (`*/ruby-build`) cannot be a prefix and
/// gets none.
pub(super) fn rules(r: &RegistryInfo, base: &str) -> Result<Vec<Rule>> {
    let Some(git) = r.git.as_ref() else {
        return Ok(Vec::new());
    };
    let remote = git
        .remote
        .as_deref()
        .ok_or_else(|| anyhow!("registry {} names no git remote", r.name))?
        .trim_end_matches('/');
    if !is_plain_http_url(remote) {
        bail!(
            "registry {} advertises the git remote {remote:?}, which is not a plain http(s) URL",
            r.name
        );
    }
    let mut out = Vec::new();
    for entry in &git.repos {
        // Written raw into a gitconfig section name and a value.
        if !entry
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '*'))
        {
            continue;
        }
        let path = if entry == "*/*" {
            String::new()
        } else if let Some(owner) = entry.strip_suffix("/*").filter(|o| !o.contains('*')) {
            format!("{owner}/")
        } else if entry.contains('*') {
            continue;
        } else {
            entry.clone()
        };
        out.push(Rule {
            to: format!("{base}/{path}"),
            from: format!("{remote}/{path}"),
        });
    }
    Ok(out)
}

/// The `~/.gitconfig` block, `None` with no rule.
pub(super) fn gitconfig_body(rules: &[Rule]) -> Option<String> {
    if rules.is_empty() {
        return None;
    }
    let mut out = String::new();
    for r in rules {
        out.push_str(&format!(
            "[url \"{}\"]\n\tinsteadOf = {}\n[url \"{}\"]\n\tpushInsteadOf = {}\n",
            r.to, r.from, r.from, r.from
        ));
    }
    Some(out.trim_end_matches('\n').to_owned())
}

/// The same rules as `GIT_CONFIG_*` variables, numbered from `count` (the
/// `GIT_CONFIG_COUNT` already set), and the credential as an `extraHeader`
/// on each instance URL when there is a token.
pub fn env_vars(
    rules: &[Rule],
    bases: &[String],
    count: Option<&str>,
    token: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let mut n: u32 = match count.map(str::trim) {
        None | Some("") => 0,
        Some(c) => c
            .parse()
            .map_err(|_| anyhow!("GIT_CONFIG_COUNT is {c:?}, not a number"))?,
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    for r in rules {
        pairs.push((format!("url.{}.insteadOf", r.to), r.from.clone()));
        pairs.push((format!("url.{}.pushInsteadOf", r.from), r.from.clone()));
    }
    if let Some(token) = token {
        for b in bases {
            pairs.push((
                format!("http.{b}/.extraHeader"),
                format!("Authorization: Bearer {token}"),
            ));
        }
    }
    let mut out = Vec::new();
    for (k, v) in pairs {
        out.push((format!("GIT_CONFIG_KEY_{n}"), k));
        out.push((format!("GIT_CONFIG_VALUE_{n}"), v));
        n = n
            .checked_add(1)
            .ok_or_else(|| anyhow!("GIT_CONFIG_COUNT overflows"))?;
    }
    out.push(("GIT_CONFIG_COUNT".to_owned(), n.to_string()));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::registry::RegistryGit;

    fn forge(repos: &[&str]) -> RegistryInfo {
        RegistryInfo {
            name: "github".into(),
            registry_type: "github".into(),
            mode: "proxy".into(),
            public_url: None,
            upstream: None,
            installable: None,
            attestations: false,
            upstreams: Vec::new(),
            vendor_hosts: Vec::new(),
            redirect_hosts: Vec::new(),
            git: Some(RegistryGit {
                enabled: true,
                repos: repos.iter().map(|s| (*s).to_owned()).collect(),
                remote: Some("https://github.com".into()),
            }),
        }
    }

    const BASE: &str = "https://hub.example/proxy/github";

    #[test]
    fn one_rule_per_entry_and_none_for_a_leading_glob() {
        let r = rules(
            &forge(&["rbenv/ruby-build", "asdf-vm/*", "*/ruby-build", "a\"b/c"]),
            BASE,
        )
        .unwrap();
        assert_eq!(
            r,
            vec![
                Rule {
                    to: format!("{BASE}/rbenv/ruby-build"),
                    from: "https://github.com/rbenv/ruby-build".into(),
                },
                Rule {
                    to: format!("{BASE}/asdf-vm/"),
                    from: "https://github.com/asdf-vm/".into(),
                },
            ]
        );
        let all = rules(&forge(&["*/*"]), BASE).unwrap();
        assert_eq!(all[0].from, "https://github.com/");
        assert_eq!(all[0].to, format!("{BASE}/"));
    }

    #[test]
    fn the_block_pairs_each_rule_with_a_push_rule() {
        let body = gitconfig_body(&rules(&forge(&["rbenv/ruby-build"]), BASE).unwrap()).unwrap();
        assert_eq!(
            body,
            "[url \"https://hub.example/proxy/github/rbenv/ruby-build\"]\n\
             \tinsteadOf = https://github.com/rbenv/ruby-build\n\
             [url \"https://github.com/rbenv/ruby-build\"]\n\
             \tpushInsteadOf = https://github.com/rbenv/ruby-build"
        );
        assert_eq!(gitconfig_body(&[]), None);
    }

    #[test]
    fn the_env_form_numbers_from_the_count_already_set() {
        let r = rules(&forge(&["rbenv/ruby-build"]), BASE).unwrap();
        let vars = env_vars(&r, &[BASE.to_owned()], Some("2"), Some("tok")).unwrap();
        assert_eq!(
            vars[0],
            (
                "GIT_CONFIG_KEY_2".into(),
                format!("url.{BASE}/rbenv/ruby-build.insteadOf")
            )
        );
        assert_eq!(vars[4].0, "GIT_CONFIG_KEY_4");
        assert_eq!(vars[4].1, format!("http.{BASE}/.extraHeader"));
        assert_eq!(vars[5].1, "Authorization: Bearer tok");
        assert_eq!(
            vars.last().unwrap(),
            &("GIT_CONFIG_COUNT".into(), "5".into())
        );
        assert!(env_vars(&r, &[], Some("x"), None).is_err());
        let anon = env_vars(&r, &[BASE.to_owned()], None, None).unwrap();
        assert_eq!(anon.last().unwrap().1, "2");
    }

    #[test]
    fn a_remote_that_is_not_a_plain_url_is_refused() {
        let mut r = forge(&["o/r"]);
        if let Some(g) = r.git.as_mut() {
            g.remote = Some("https://github.com\n[core]".into());
        }
        assert!(rules(&r, BASE).is_err());
    }
}
