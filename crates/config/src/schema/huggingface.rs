//! Validation and warnings for `huggingface` registries (RFC 0058 §4.3).

use anyhow::{bail, Result};
use batlehub_core::entities::RegistryKind;

use super::warnings::{self, ConfigWarning};
use super::{AppConfig, RegistryConfig, RegistryMode};
use crate::schema::registry::{HuggingfaceAccess, HuggingfaceConfig, HuggingfacePolicy};

impl AppConfig {
    /// The hard errors of RFC 0058 §4.3; the transfer-budget minimum is in
    /// `memory.rs`, beside the budget.
    pub(super) fn validate_registry_huggingface(
        &self,
        registry: &RegistryConfig,
        kind: RegistryKind,
    ) -> Result<()> {
        let name = &registry.name;
        if kind != RegistryKind::Huggingface {
            if registry.huggingface.is_some() {
                bail!(
                    "registry '{name}': [registries.huggingface] is only meaningful on a \
                     huggingface registry, not {kind}"
                );
            }
            return Ok(());
        }
        let hf = registry.huggingface.clone().unwrap_or_default();

        if registry.mode == RegistryMode::Local
            && (!registry.upstreams.is_empty() || registry.upstream_auth.is_some())
        {
            bail!(
                "registry '{name}': a local huggingface registry never asks the Hub; remove \
                 'upstreams' and '[registries.upstream_auth]' (a token configured here is a \
                 secret with no use)"
            );
        }
        // One Hub per registry: a fan-out answers neither `forge()` (ref
        // resolution) nor the Hub's documents, and a tree cursor one Hub issued
        // means nothing to another.
        if registry.upstreams.len() > 1 {
            bail!(
                "registry '{name}': a huggingface registry reads one Hub; name one upstream, \
                 not {}",
                registry.upstreams.len()
            );
        }
        for upstream in &registry.upstreams {
            let url = url::Url::parse(upstream).map_err(|e| {
                anyhow::anyhow!("registry '{name}': upstream '{upstream}' is not a URL: {e}")
            })?;
            if !matches!(url.path(), "" | "/") {
                bail!(
                    "registry '{name}': a huggingface upstream is the Hub's root (e.g. \
                     'https://huggingface.co'), not '{upstream}': the client builds every path \
                     from the root, so a path here would be doubled"
                );
            }
        }
        if hf.repo_types.is_empty() {
            bail!(
                "registry '{name}': [registries.huggingface] repo_types = [] serves nothing; \
                 name \"model\", \"dataset\" or both"
            );
        }
        if hf.xet_above_bytes > HuggingfacePolicy::HTTP_CEILING_BYTES {
            bail!(
                "registry '{name}': xet_above_bytes = {} is above {}: a file between the two \
                 would be offered over HTTP, which huggingface_hub refuses",
                hf.xet_above_bytes,
                HuggingfacePolicy::HTTP_CEILING_BYTES
            );
        }
        let Some(max) = registry.max_artifact_size_bytes else {
            bail!(
                "registry '{name}': a huggingface registry needs 'max_artifact_size_bytes': the \
                 instance default (500 MiB) refuses the weights of almost every model, and a \
                 limit in the hundreds of GB is a disk decision to make, not to inherit"
            );
        };
        if max > HuggingfacePolicy::HUB_FILE_LIMIT_BYTES {
            bail!(
                "registry '{name}': max_artifact_size_bytes = {max} is above the Hub's own \
                 per-file limit ({}): no such file exists upstream",
                HuggingfacePolicy::HUB_FILE_LIMIT_BYTES
            );
        }
        // The xorb URLs of §5.4.2 are signed with this key (§14 q59). A local
        // registry serves no Xet (its files stop at xet_above_bytes), so only
        // a registry that reads the Hub needs it.
        if registry.mode != RegistryMode::Local && self.server.signed_urls.is_none() {
            bail!(
                "registry '{name}': a huggingface registry that reads the Hub needs a \
                 [server.signed_urls] secret: the Xet read side signs every xorb URL it hands \
                 out with it"
            );
        }
        if registry
            .integrity
            .as_ref()
            .is_some_and(|i| i.verify_on_serve)
        {
            bail!(
                "registry '{name}': verify_on_serve re-hashes the whole file before its first \
                 byte, which outlasts the client's 10 s timeout; the fill's SHA-256 is the check"
            );
        }
        Ok(())
    }

    /// The `huggingface.*` warnings of RFC 0058 §4.3.
    pub(super) fn huggingface_warnings(&self, out: &mut Vec<ConfigWarning>) {
        for (index, reg) in self.registries.iter().enumerate() {
            if reg.registry_type != RegistryKind::Huggingface {
                continue;
            }
            let at = |field: &str| format!("registries[{index}].{field}");
            let name = &reg.name;
            let hf = reg
                .huggingface
                .clone()
                .unwrap_or_else(HuggingfaceConfig::default);
            let reads_upstream = reg.mode != RegistryMode::Local;
            if reads_upstream && reg.upstream_auth.is_none() {
                // The Hub answers an anonymous caller `401` for a name it does
                // not have, which the claim check cannot read (§5.7).
                let hybrid = if reg.mode == RegistryMode::Hybrid {
                    "; and creating a repository here answers 503 unless the creator holds \
                     huggingface:repo:claim, because the Hub's 401 cannot tell a free name \
                     from a hidden one without a token whoami-v2 accepts"
                } else {
                    ""
                };
                out.push(ConfigWarning::new(
                    warnings::HUGGINGFACE_ANONYMOUS_UPSTREAM,
                    at("upstream_auth"),
                    format!(
                        "registry '{name}' reads the Hub anonymously: gated and private \
                         repositories answer 401, and the anonymous rate limit is shared with \
                         everything else behind this site's address{hybrid}"
                    ),
                ));
            }
            if let Some(max) = reg
                .max_artifact_size_bytes
                .filter(|m| *m > hf.xet_above_bytes)
            {
                out.push(ConfigWarning::new(
                    warnings::HUGGINGFACE_XET_ONLY_ABOVE_CEILING,
                    at("max_artifact_size_bytes"),
                    format!(
                        "registry '{name}' admits files up to {max} bytes, above xet_above_bytes \
                         = {}: those reach only clients with hf_xet (the default install); with \
                         HF_HUB_DISABLE_XET=1 the client refuses them as too large for the \
                         regular download method",
                        hf.xet_above_bytes
                    ),
                ));
            }
            let publishes = reg.mode != RegistryMode::Proxy;
            if publishes && reg.quota.is_none() && reg.namespaces.iter().all(|n| n.quota.is_none())
            {
                out.push(ConfigWarning::new(
                    warnings::HUGGINGFACE_PUBLISH_WITHOUT_QUOTA,
                    at("quota"),
                    format!(
                        "registry '{name}' takes publishes with no quota on it or any of its \
                         namespaces: one upload_folder of a 70B checkpoint is 140 GB, and staged \
                         bytes are bounded only by their 24 h lifetime"
                    ),
                ));
            }
            if reads_upstream && reg.cache.max_size_bytes.is_none() && reg.cache.idle_days.is_none()
            {
                out.push(ConfigWarning::new(
                    warnings::HUGGINGFACE_UNBOUNDED_CACHE,
                    at("cache"),
                    format!(
                        "registry '{name}' has no cache.max_size_bytes and no cache.idle_days: \
                         the cache grows until the disk is full, at hundreds of GiB per model"
                    ),
                ));
            }
            if !reg.cache.warm_packages.is_empty() && reg.path_allow.is_empty() {
                out.push(ConfigWarning::new(
                    warnings::HUGGINGFACE_UNBOUNDED_WARM,
                    at("cache.warm_packages"),
                    format!(
                        "registry '{name}' warms repositories with no path_allow: every file \
                         of each is fetched, and one GGUF repository can be terabytes"
                    ),
                ));
            }
            if hf.private == HuggingfaceAccess::Allow {
                out.push(ConfigWarning::new(
                    warnings::HUGGINGFACE_PRIVATE_REDISTRIBUTION,
                    at("huggingface.private"),
                    format!(
                        "registry '{name}' serves private repositories: every read grant reads \
                         what the upstream token can, private organisations included; scope the \
                         token to the repositories meant to be served"
                    ),
                ));
            }
            if hf.gated == HuggingfaceAccess::Allow {
                out.push(ConfigWarning::new(
                    warnings::HUGGINGFACE_GATED_REDISTRIBUTION,
                    at("huggingface.gated"),
                    format!(
                        "registry '{name}' serves gated repositories to every read grant, under \
                         the terms the token's account accepted: that is redistribution, which \
                         the model's licence may not allow"
                    ),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use batlehub_core::entities::FormatAction;

    const BASE: &str = r#"
        [database]
        type = "postgresql"
        url = "postgresql://localhost/test"

        [storage]
        type = "filesystem"
        path = "/tmp/batlehub-test"

        [server]
        host = "127.0.0.1"
        port = 8080

        [server.signed_urls]
        secret = "0123456789abcdef0123456789abcdef"
    "#;

    fn parse(extra: &str) -> std::result::Result<AppConfig, String> {
        toml::from_str::<AppConfig>(&format!("{BASE}\n{extra}")).map_err(|e| e.to_string())
    }

    /// A huggingface registry valid as written, plus `extra` lines in its block.
    fn hf(extra: &str) -> String {
        format!(
            "[[registries]]\nname = \"hf\"\ntype = \"huggingface\"\n\
             max_artifact_size_bytes = 50_000_000_000\n{extra}\n"
        )
    }

    fn refused(toml: &str) -> String {
        parse(toml)
            .expect("parses")
            .validate()
            .expect_err("should be refused")
            .to_string()
    }

    fn codes(toml: &str) -> Vec<String> {
        let cfg = parse(toml).expect("parses");
        cfg.validate().expect("valid");
        cfg.warnings().into_iter().map(|w| w.code).collect()
    }

    const QUIET: &str = "[registries.upstream_auth]\ntype = \"bearer\"\ntoken = \"t\"\n\
                         [registries.cache]\nmax_size_bytes = 1_000_000_000_000\n";

    #[test]
    fn a_bounded_authenticated_registry_is_valid_and_quiet() {
        let c = codes(&hf(QUIET));
        assert!(
            !c.iter().any(|c| c.starts_with("huggingface.")),
            "unexpected: {c:?}"
        );
    }

    #[test]
    fn an_absent_table_resolves_to_the_closed_defaults() {
        let cfg = parse(&hf("")).expect("parses");
        let reg = &cfg.registries[0];
        let policy = reg
            .huggingface
            .clone()
            .unwrap_or_default()
            .resolve(false, &[]);
        assert_eq!(policy.repo_types, vec![HuggingfaceRepoType::Model]);
        assert_eq!(policy.gated, HuggingfaceAccess::Deny);
        assert_eq!(policy.private, HuggingfaceAccess::Deny);
        assert_eq!(policy.pickle, FormatAction::Warn);
        assert_eq!(policy.remote_code, FormatAction::Warn);
        assert_eq!(policy.xet_above_bytes, 50_000_000_000);
    }

    use crate::schema::registry::HuggingfaceRepoType;

    #[test]
    fn absent_format_actions_deny_under_a_quarantine_and_an_explicit_one_stands() {
        let cfg =
            parse(&hf("[registries.huggingface]\nremote_code = \"ignore\"\n")).expect("parses");
        let policy = cfg.registries[0]
            .huggingface
            .clone()
            .unwrap_or_default()
            .resolve(true, &[]);
        assert_eq!(policy.pickle, FormatAction::Deny);
        assert_eq!(policy.remote_code, FormatAction::Ignore);
    }

    #[test]
    fn a_huggingface_table_on_another_kind_is_refused() {
        let err = refused(
            "[[registries]]\nname = \"n\"\ntype = \"npm\"\n[registries.huggingface]\ngated = \"allow\"\n",
        );
        assert!(
            err.contains("only meaningful on a huggingface registry"),
            "{err}"
        );
    }

    #[test]
    fn a_local_registry_with_an_upstream_or_a_token_is_refused() {
        let err = refused(&hf(
            "mode = \"local\"\nupstreams = [\"https://huggingface.co\"]",
        ));
        assert!(err.contains("never asks the Hub"), "{err}");
        let err = refused(&hf(
            "mode = \"local\"\n[registries.upstream_auth]\ntype = \"bearer\"\ntoken = \"t\"",
        ));
        assert!(err.contains("never asks the Hub"), "{err}");
    }

    #[test]
    fn a_hybrid_registry_needs_no_upstream_and_another_kind_still_does() {
        parse(&hf("mode = \"hybrid\""))
            .expect("parses")
            .validate()
            .expect("a hybrid huggingface registry defaults to the Hub");
        let err = refused("[[registries]]\nname = \"n\"\ntype = \"npm\"\nmode = \"hybrid\"\n");
        assert!(
            err.contains("hybrid mode requires at least one upstream"),
            "{err}"
        );
    }

    #[test]
    fn a_missing_size_limit_is_refused() {
        let err = refused("[[registries]]\nname = \"hf\"\ntype = \"huggingface\"\n");
        assert!(err.contains("needs 'max_artifact_size_bytes'"), "{err}");
    }

    #[test]
    fn xet_above_bytes_past_the_http_ceiling_is_refused() {
        let err = refused(&hf(
            "[registries.huggingface]\nxet_above_bytes = 50_000_000_001",
        ));
        assert!(err.contains("which huggingface_hub refuses"), "{err}");
    }

    #[test]
    fn a_limit_past_the_hub_file_limit_is_refused() {
        let err = refused(
            "[[registries]]\nname = \"hf\"\ntype = \"huggingface\"\n\
             max_artifact_size_bytes = 500_000_000_001\n",
        );
        assert!(err.contains("the Hub's own per-file limit"), "{err}");
    }

    /// RFC 0058 §15 row 7: the phase-1 cap is lifted, with the warning.
    #[test]
    fn a_limit_above_xet_above_bytes_is_admitted_and_warned() {
        let xet_only =
            |c: &[String]| c.contains(&warnings::HUGGINGFACE_XET_ONLY_ABOVE_CEILING.to_owned());
        assert!(xet_only(&codes(&format!(
            "[[registries]]\nname = \"hf\"\ntype = \"huggingface\"\n\
             max_artifact_size_bytes = 500_000_000_000\n{QUIET}"
        ))));
        assert!(xet_only(&codes(&hf(&format!(
            "{QUIET}[registries.huggingface]\nxet_above_bytes = 1_000"
        )))));
        // At the threshold: nothing to say.
        assert!(!xet_only(&codes(&hf(QUIET))));
    }

    /// §4.3, §14 q59: the xorb URLs are signed with `[server.signed_urls]`.
    #[test]
    fn a_registry_reading_the_hub_without_a_signing_key_is_refused() {
        let toml = format!(
            "[database]\ntype = \"postgresql\"\nurl = \"postgresql://localhost/test\"\n\
             [storage]\ntype = \"filesystem\"\npath = \"/tmp/t\"\n\
             [server]\nhost = \"127.0.0.1\"\nport = 8080\n{}",
            hf("")
        );
        let cfg = toml::from_str::<AppConfig>(&toml).expect("parses");
        let err = cfg.validate().expect_err("refused").to_string();
        assert!(err.contains("needs a [server.signed_urls] secret"), "{err}");
        // A local registry serves no Xet and needs none.
        let local = toml.replace(
            "max_artifact_size_bytes",
            "mode = \"local\"\nmax_artifact_size_bytes",
        );
        toml::from_str::<AppConfig>(&local)
            .expect("parses")
            .validate()
            .expect("valid");
    }

    #[test]
    fn empty_or_unknown_repo_types_are_refused() {
        let err = refused(&hf("[registries.huggingface]\nrepo_types = []"));
        assert!(err.contains("serves nothing"), "{err}");
        let err = parse(&hf("[registries.huggingface]\nrepo_types = [\"space\"]"))
            .expect_err("space is not a repo type");
        assert!(err.contains("unknown variant `space`"), "{err}");
    }

    #[test]
    fn a_typo_in_a_vocabulary_or_a_key_is_refused_at_parse() {
        for line in [
            "gated = \"allwo\"",
            "private = \"yes\"",
            "pickle = \"block\"",
            "remote_code = \"off\"",
            "pikcle = \"deny\"",
        ] {
            parse(&hf(&format!("[registries.huggingface]\n{line}")))
                .expect_err(&format!("{line} must not parse"));
        }
    }

    #[test]
    fn verify_on_serve_is_refused() {
        let err = refused(&hf("[registries.integrity]\nverify_on_serve = true"));
        assert!(err.contains("outlasts the client's 10 s timeout"), "{err}");
    }

    #[test]
    fn an_upstream_with_a_path_is_refused_and_the_root_is_not() {
        let err = refused(&hf("upstreams = [\"https://huggingface.co/api\"]"));
        assert!(err.contains("would be doubled"), "{err}");
        parse(&hf("upstreams = [\"https://huggingface.co/\"]"))
            .expect("parses")
            .validate()
            .expect("valid");
    }

    #[test]
    fn a_second_upstream_is_refused() {
        let err = refused(&hf(
            "upstreams = [\"https://huggingface.co\", \"https://hf-mirror.com\"]",
        ));
        assert!(err.contains("reads one Hub"), "{err}");
    }

    #[test]
    fn refs_and_path_allow_are_admitted_here_and_refused_on_npm() {
        let ok =
            hf("path_allow = [\"**/*.safetensors\"]\n[registries.refs]\nmutable_refs = \"deny\"");
        parse(&ok).expect("parses").validate().expect("valid");

        let err = refused("[[registries]]\nname = \"n\"\ntype = \"npm\"\npath_allow = [\"*\"]\n");
        assert!(err.contains("'path_allow' is only supported"), "{err}");
        let err = refused(
            "[[registries]]\nname = \"n\"\ntype = \"npm\"\n[registries.refs]\nmutable_refs = \"deny\"\n",
        );
        assert!(err.contains("speaks git refs"), "{err}");
    }

    #[test]
    fn a_version_range_in_an_allowlist_is_refused_on_commit_keyed_kinds() {
        let err = refused(&hf("[[registries.rules]]\nkind = \"package_allowlist\"\n\
             packages = [{ name = \"Qwen/*\", versions = [\">=1\"] }]"));
        assert!(err.contains("keyed by commit"), "{err}");
    }

    #[test]
    fn each_warning_fires_on_its_condition() {
        let anonymous = codes(&hf("[registries.cache]\nidle_days = 30"));
        assert!(anonymous.contains(&warnings::HUGGINGFACE_ANONYMOUS_UPSTREAM.to_owned()));
        assert!(!anonymous.contains(&warnings::HUGGINGFACE_UNBOUNDED_CACHE.to_owned()));

        let unbounded = codes(&hf(
            "[registries.upstream_auth]\ntype = \"bearer\"\ntoken = \"t\"",
        ));
        assert!(unbounded.contains(&warnings::HUGGINGFACE_UNBOUNDED_CACHE.to_owned()));
        assert!(!unbounded.contains(&warnings::HUGGINGFACE_ANONYMOUS_UPSTREAM.to_owned()));

        let warm = codes(&hf(&format!(
            "{QUIET}warm_packages = [\"Qwen/Qwen3-8B@main\"]"
        )));
        assert!(warm.contains(&warnings::HUGGINGFACE_UNBOUNDED_WARM.to_owned()));
        let bounded_warm = codes(&hf(&format!(
            "path_allow = [\"**/*.json\"]\n{QUIET}warm_packages = [\"Qwen/Qwen3-8B@main\"]"
        )));
        assert!(!bounded_warm.contains(&warnings::HUGGINGFACE_UNBOUNDED_WARM.to_owned()));

        let open = codes(&hf(&format!(
            "{QUIET}[registries.huggingface]\nprivate = \"allow\"\ngated = \"allow\""
        )));
        assert!(open.contains(&warnings::HUGGINGFACE_PRIVATE_REDISTRIBUTION.to_owned()));
        assert!(open.contains(&warnings::HUGGINGFACE_GATED_REDISTRIBUTION.to_owned()));
    }

    #[test]
    fn a_local_registry_is_not_told_about_its_upstream_or_cache() {
        let c = codes(&hf("mode = \"local\""));
        assert!(!c.contains(&warnings::HUGGINGFACE_ANONYMOUS_UPSTREAM.to_owned()));
        assert!(!c.contains(&warnings::HUGGINGFACE_UNBOUNDED_CACHE.to_owned()));
    }

    #[test]
    fn a_publishing_registry_without_a_quota_is_warned() {
        let quota =
            |c: &[String]| c.contains(&warnings::HUGGINGFACE_PUBLISH_WITHOUT_QUOTA.to_owned());
        assert!(quota(&codes(&hf("mode = \"local\""))));
        assert!(quota(&codes(&hf(&format!(
            "mode = \"hybrid\"\nupstreams = [\"https://huggingface.co\"]\n{QUIET}"
        )))));
        assert!(!quota(&codes(&hf(QUIET))));
        let ns_quota = "mode = \"local\"\n[[registries.namespaces]]\nmatch = \"acme\"\n\
             [registries.namespaces.quota]\nmax_storage_bytes_per_user = 1";
        assert!(!quota(&codes(&hf(ns_quota))));
    }
}
