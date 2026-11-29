//! Shell env (`env.sh`), mise, and the other tools (terraform, ansible) — each
//! one's managed body and conflict check.

use super::{
    env_vars_for, exports_of, is_client_default, is_instance_url, mise_floor, mise_other_settings,
    mise_settings_for, mise_wire, push_replacement, render_body, render_env, replacements_point_at,
    select, touches, wire_registry, Chosen, ClientId, ConflictCtx, EnvShell, Mode, PlanCtx,
    TargetId, TargetPlan, MISE_BOOTSTRAP_DOC,
};
use anyhow::{bail, Result};
use std::collections::BTreeMap;

impl PlanCtx<'_> {
    pub(super) fn env_sh_body(
        &self,
        chosen: &Chosen<'_>,
        p: &mut TargetPlan,
    ) -> Result<Option<String>> {
        let mut vars = Vec::new();
        for (ty, r) in chosen {
            vars.extend(env_vars_for(ty, &self.base(r)?));
        }
        p.env = vars;
        Ok((!p.env.is_empty()).then(|| render_env(&p.env, EnvShell::Sh)))
    }

    pub(super) fn mise_body(
        &self,
        chosen: &Chosen<'_>,
        p: &mut TargetPlan,
    ) -> Result<Option<String>> {
        let mut node = None;
        let mut go_repo = None;
        let mut nuget = None;
        let mut bases: BTreeMap<&str, String> = BTreeMap::new();
        let mut wired = Vec::new();
        for (ty, r) in chosen {
            let base = self.base(r)?;
            if *ty == "nodedist" {
                // mise `Url::join`s onto it: without the slash the last
                // segment is dropped.
                node = Some(format!("{base}/nodedist/"));
            }
            if *ty == "godist" {
                // `git ls-remote` reads this when mise does not use the
                // versions host (RFC 0048 §15 Q13).
                go_repo = Some(format!("{base}/godist"));
            }
            if *ty == "nuget" {
                nuget = Some(base.clone());
            }
            wired.extend(wire_registry(ty, r));
            bases.insert(&r.name, base);
        }
        // Two conda registries of one channel: mise applies the first
        // rule only, so the second would be configured and dead.
        // Refused unless a pick says which (RFC 0047 §4.3).
        if !self.opts.picks.contains_key("conda") {
            let mut by_channel: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for (_, r) in chosen.iter().filter(|(ty, _)| *ty == "conda") {
                if let Some(Ok(ch)) = r.upstream.as_deref().map(mise_wire::conda_channel) {
                    by_channel.entry(ch).or_default().push(&r.name);
                }
            }
            if let Some((ch, names)) = by_channel.iter().find(|(_, n)| n.len() > 1) {
                bail!(
                    "conda registries {} both front {ch}; mise applies the first rule only — \
                             choose one with --pick conda=<name>",
                    names.join(" and ")
                );
            }
        }
        // The same selection the server's wire makes (RFC 0045 §6.1).
        let selection = select(&wired, Mode::Classic);
        let mut rules = String::new();
        for rule in &selection.rules {
            let base = bases.get(rule.registry.as_str()).map_or("", String::as_str);
            let proxy = match mise_wire::proxy_segment(rule.kind) {
                Some(seg) => format!("{base}/{seg}"),
                None => base.to_owned(),
            };
            push_replacement(
                &mut rules,
                &rule.pattern,
                &rule.replacement.replace("{proxy}", &proxy),
            );
        }
        let skipped = selection.skipped;
        let mut body = String::new();
        if !rules.is_empty() {
            body.push_str("[settings.url_replacements]\n");
            body.push_str(&rules);
        }
        // mise reads its own node mirror setting, not
        // `NODEJS_ORG_MIRROR`.
        if let Some(url) = node {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("[settings.node]\nmirror_url = \"{url}\"\n"));
        }
        if let Some(url) = go_repo {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("[settings.go]\nrepo = \"{url}\"\n"));
        }
        let generic = chosen
            .iter()
            .filter(|(ty, _)| *ty == "generic")
            .flat_map(|(_, r)| r.upstreams.iter().map(String::as_str));
        for (table, key, value, _) in mise_settings_for(generic, nuget.as_deref()) {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&format!("[settings.{table}]\n{key} = {value}\n"));
        }
        let mut notes = Vec::new();
        if !skipped.is_empty() {
            notes.push(format!("no mise rules for {}", skipped.join("; ")));
        }
        // This table replaces any lower-precedence one whole, a
        // platform's bootstrap rule included (RFC 0053 §4.2 rule 3).
        if !rules.is_empty()
            && !selection
                .rules
                .iter()
                .any(|r| r.host == "mise-versions.jdx.dev")
        {
            notes.push(
                "the server has no mise-versions registry; once this file is in place \
                         mise lists versions from mise-versions.jdx.dev directly"
                    .to_owned(),
            );
        }
        // An older mise only warns on what it does not know, and the
        // tool goes direct: the floor is printed beside what needs it.
        let mut floors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for rule in &selection.rules {
            let names = floors.entry(mise_floor(rule.kind.as_str())).or_default();
            if !names.contains(&rule.registry.as_str()) {
                names.push(&rule.registry);
            }
        }
        // RFC 0052 §4.2 rule 8: the attestation base rule only for a
        // server that says it serves the route; otherwise say where
        // mise will go instead.
        let tuf_mirrored = selection
            .rules
            .iter()
            .any(|r| r.pattern == mise_wire::SIGSTORE_TUF_BASE_RULE.0);
        for (_, r) in chosen.iter().filter(|(ty, _)| *ty == "github") {
            if r.attestations {
                // RFC 0052 decision 8: verification first refreshes
                // Sigstore's TUF root, which only a mirror reaches here.
                if !tuf_mirrored {
                    notes.push(format!(
                                "github registry '{}' serves attestations, but no generic registry \
                                 mirrors {}: mise fetches Sigstore's trust root from there directly",
                                r.name,
                                mise_wire::SIGSTORE_TUF_UPSTREAM
                            ));
                }
            } else {
                notes.push(format!(
                    "github registry '{}': the server does not serve attestations; \
                             mise will reach api.github.com for them",
                    r.name
                ));
            }
        }
        if let Some((_, r)) = chosen.iter().find(|(ty, _)| *ty == "nuget") {
            floors.entry(mise_floor("nuget")).or_default().push(&r.name);
            // `dotnet tool install` reads NuGet.config, not mise: with
            // only the listing proxied the bytes would go direct (T7).
            if !touches(&self.opts.only, &self.opts.skip, &[ClientId::Nuget])
                || !self.env.installed.contains(&ClientId::Nuget)
            {
                notes.push(
                    "also run `batlehub-cli setup apply --only nuget`: `dotnet tool \
                             install` reads NuGet.config, not mise"
                        .to_owned(),
                );
            }
        }
        notes.extend(
            floors
                .iter()
                .map(|(v, names)| format!("mise ≥ {v} for {}", names.join(", "))),
        );
        if !notes.is_empty() {
            let note = notes.join("; ");
            p.detail = Some(match p.detail.take() {
                Some(d) => format!("{d}; {note}"),
                None => note,
            });
        }
        Ok((!body.is_empty()).then_some(body))
    }
}

pub(super) fn terraformrc_body(base: &str) -> Result<Option<String>> {
    let http = base.starts_with("http://");
    // Terraform refuses a network mirror that is not https.
    if http {
        bail!("terraform takes only an https:// network mirror, and {base} is plain HTTP");
    }
    Ok(Some(render_body(TargetId::Terraformrc, base)))
}

pub(super) fn env_sh_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx {
        server,
        read,
        env_out,
        ..
    } = cx;
    // A whole file, so ours only when apply created it: JSON holds no
    // comment a block could be delimited by, and a NuGet.Config is one
    // XML document — a block appended after its root would not parse.
    let in_file = cx.whole_file();
    if in_file.is_some() {
        return Ok(in_file);
    }
    // What our own env.sh exports now: a shell that sourced it carries those
    // values, and they are not the user's.
    let ours: BTreeMap<String, String> = match (&read.managed, &read.current) {
        (Some(_), Some(c)) => exports_of(c).into_iter().collect(),
        _ => BTreeMap::new(),
    };
    // A registry URL of this instance is its own, whoever exported it —
    // typically a shell that sourced the env.sh of a registry since
    // renamed, which only a new shell forgets. An empty value is unset.
    Ok(env_out.iter().find_map(|(k, want)| {
        cx.exported(k)
            .filter(|have| {
                !have.is_empty()
                    && have != want
                    && ours.get(k) != Some(have)
                    && !is_instance_url(have, server)
                    && !is_client_default(k, have)
            })
            .map(|have| format!("${k} is already set to {have}"))
    }))
}

pub(super) fn mise_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx {
        env,
        server,
        path,
        body,
        t,
        ..
    } = cx;
    // A whole file, so ours only when apply created it: JSON holds no
    // comment a block could be delimited by, and a NuGet.Config is one
    // XML document — a block appended after its root would not parse.
    let in_file = cx.whole_file();
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok({
        let others = mise_other_settings(env, &t.path);
        let set_in = |key: &str| {
            others.iter().find_map(|(p, s)| {
                        let has = match key.split_once('.') {
                            Some((table, k)) => s
                                .get(table)
                                .and_then(toml::Value::as_table)
                                .is_some_and(|t| t.contains_key(k)),
                            None => s.contains_key(key),
                        };
                        has.then(|| {
                            format!(
                                "{} also sets {key}: mise keeps only one file's, so either it or {path} is ignored",
                                p.display()
                            )
                        })
                    })
        };
        if let Some(v) = cx.var(&["MISE_URL_REPLACEMENTS"]) {
            // A platform's bootstrap rule pointing at this same server
            // (RFC 0053 §4.2 rule 4): same outcome, but name the fix.
            let ours = cx
                .exported("MISE_URL_REPLACEMENTS")
                .is_some_and(|raw| replacements_point_at(&raw, server));
            Some(if ours {
                format!(
                    "$MISE_URL_REPLACEMENTS points at this server but overrides {path}; \
                             move its rules to /etc/mise/conf.d/ and unset it \
                             ({MISE_BOOTSTRAP_DOC})"
                )
            } else {
                v
            })
        } else if let Some(why) = body
            .contains("[settings.url_replacements]")
            .then(|| set_in("url_replacements"))
            .flatten()
        {
            Some(why)
        } else if let Some(why) = body
            .contains("[settings.node]")
            .then(|| {
                cx.var(&["MISE_NODE_MIRROR_URL"])
                    .or_else(|| set_in("node.mirror_url"))
            })
            .flatten()
        {
            Some(why)
        } else if body.contains("[settings.go]") {
            cx.var(&["MISE_GO_REPO"]).or_else(|| set_in("go.repo"))
        } else {
            None
        }
    })
}

pub(super) fn terraformrc_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx { env, path, .. } = cx;
    let in_file = cx
        .lines()
        .any(|l| l.starts_with("provider_installation"))
        .then(|| {
            format!("{path} already has a provider_installation block, and terraform takes one")
        });
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok({
        cx.var(&["TF_CLI_CONFIG_FILE", "TERRAFORM_CONFIG"])
            .or_else(|| {
                let tofu = env.home.join(".tofurc");
                tofu.is_file().then(|| {
                    format!(
                        "{} exists and OpenTofu reads it instead of {path}",
                        tofu.display()
                    )
                })
            })
    })
}

pub(super) fn ansible_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx { path, .. } = cx;
    // configparser refuses a section twice.
    let in_file = cx
        .lines()
        .any(|l| {
            let h = l.split(['#', ';']).next().unwrap_or("").trim();
            h == "[galaxy]" || h == "[galaxy_server.batlehub]"
        })
        .then(|| format!("{path} already has a [galaxy] or [galaxy_server.batlehub] section"));
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok(cx.var(&[
        "ANSIBLE_CONFIG",
        "ANSIBLE_GALAXY_SERVER_LIST",
        "ANSIBLE_GALAXY_SERVER",
    ]))
}
