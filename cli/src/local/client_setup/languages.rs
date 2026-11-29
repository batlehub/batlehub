//! Language package managers: cargo, npm/pnpm, yarn, pip, uv, go, conda, gem, NuGet,
//! Maven and Composer — each one's managed body and conflict check.

use super::{
    absolute_var, agrees, first_file_with, npm_var, pnpm_global_rcs, rc_exports_any_case,
    render_body, render_maven, render_nuget, same_file, ConflictCtx, Marker, MavenMirror, PlanCtx,
    ReadTarget, RegistryInfo, TargetId,
};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

impl PlanCtx<'_> {
    /// Maven's `settings.xml` mirror or NuGet's `NuGet.Config` source.
    pub(super) fn maven_nuget_body(
        &self,
        id: TargetId,
        r: &RegistryInfo,
        base: &str,
        read: &ReadTarget,
        marker: &mut Marker,
    ) -> Result<Option<String>> {
        // An XML comment may not contain `--`, and the name goes in
        // the marker comment.
        if r.name.contains("--") {
            bail!(
                "registry name {:?} contains `--`, which an XML comment cannot hold",
                r.name
            );
        }
        if id == TargetId::Nuget {
            return Ok(Some(render_nuget(&r.name, base)));
        }
        let mirror_of = self
            .opts
            .maven_mirror_of
            .map(|m| m.mirror_of().to_owned())
            // Read back from a marker anyone can edit, and written into
            // `<mirrorOf>`: kept only when it is a value `apply` writes.
            .or_else(|| {
                read.managed
                    .as_ref()
                    .and_then(|m| m.mirror_of.clone())
                    .filter(|m| {
                        [
                            MavenMirror::Central,
                            MavenMirror::External,
                            MavenMirror::All,
                        ]
                        .iter()
                        .any(|v| v.mirror_of() == m)
                    })
            })
            .unwrap_or_else(|| "central".to_owned());
        let body = render_maven(&r.name, base, &mirror_of);
        marker.mirror_of = Some(mirror_of);
        Ok(Some(body))
    }
}

pub(super) fn composer_body(base: &str) -> Result<Option<String>> {
    let http = base.starts_with("http://");
    // Composer refuses plain HTTP unless `secure-http` is off,
    // which it can only be for every host at once.
    if http {
        bail!(
            "composer refuses the plain-HTTP {base} unless `secure-http` is turned off \
                         for every host; set it yourself if you mean to"
        );
    }
    Ok(Some(render_body(TargetId::Composer, base)))
}

pub(super) fn cargo_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx {
        env, path, user, t, ..
    } = cx;
    let in_file = {
        let doc: toml::Table = toml::from_str(user)
            .with_context(|| format!("{path} is not valid TOML; fix it before running apply"))?;
        let has = |table: &str, key: &str| {
            doc.get(table)
                .and_then(|v| v.as_table())
                .is_some_and(|t| t.contains_key(key))
        };
        if has("source", "crates-io") || has("source", "batlehub") || has("registries", "batlehub")
        {
            Some(format!("{path} already sets [source.crates-io], [source.batlehub] or [registries.batlehub]"))
        } else {
            None
        }
    };
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok({
        let legacy = env.cargo_home.join("config");
        // cargo recommends symlinking `config` to `config.toml` for old
        // toolchains: then both are this file.
        if legacy.is_file() && !same_file(&legacy, &t.path) {
            Some(format!(
                "{} exists and cargo reads it instead of {path}",
                legacy.display()
            ))
        } else {
            // Only what replaces the block's own keys: a token for
            // another registry (`CARGO_REGISTRIES_MYCO_TOKEN`) does not.
            cx.var(&[
                "CARGO_SOURCE_CRATES_IO_REPLACE_WITH",
                "CARGO_SOURCE_BATLEHUB_REGISTRY",
                "CARGO_REGISTRIES_BATLEHUB_INDEX",
            ])
        }
    })
}

pub(super) fn npmrc_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx {
        env,
        rc_user,
        path,
        body,
        t,
        ..
    } = cx;
    let in_file = cx
        .lines()
        .any(|l| {
            l.split_once('=')
                .is_some_and(|(k, _)| k.trim() == "registry")
        })
        .then(|| format!("{path} already has a registry= line"));
    if in_file.is_some() {
        return Ok(in_file);
    }
    // npm reads `npm_config_*` in any case; pnpm also its own
    // `pnpm_config_registry` and its global rc, which win over ~/.npmrc.
    Ok([
        "npm_config_registry",
        "npm_config_userconfig",
        "pnpm_config_registry",
    ]
    .iter()
    .find_map(|k| {
        npm_var(env, k)
            .filter(|(_, v)| !agrees(v, body, &t.path))
            .map(|(k, _)| k.to_owned())
            .or_else(|| rc_exports_any_case(rc_user, k, body, &t.path))
    })
    .map(|k| format!("${k} is set and overrides {path}"))
    .or_else(|| {
        pnpm_global_rcs(env)
            .into_iter()
            .find(|f| {
                std::fs::read_to_string(f).is_ok_and(|c| {
                    c.lines().any(|l| {
                        l.split_once('=')
                            .is_some_and(|(k, _)| k.trim() == "registry")
                    })
                })
            })
            .map(|f| {
                format!(
                    "{} sets registry= and pnpm reads it over {path}",
                    f.display()
                )
            })
    }))
}

pub(super) fn yarnrc_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx { path, user, .. } = cx;
    let in_file = user
        .lines()
        .any(|l| l.starts_with("npmRegistryServer:"))
        .then(|| format!("{path} already sets npmRegistryServer"));
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok(cx.var(&["YARN_NPM_REGISTRY_SERVER", "YARN_RC_FILENAME"]))
}

pub(super) fn pip_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx {
        env, path, body, t, ..
    } = cx;
    // configparser reads `[global] # mine` as the section too.
    let in_file = cx
        .lines()
        .any(|l| {
            l.strip_prefix("[global]")
                .is_some_and(|r| r.trim().is_empty() || r.trim_start().starts_with(['#', ';']))
        })
        .then(|| match body.lines().nth(1) {
            Some(ours) if cx.lines().any(|l| l == ours) => format!(
                "{path} holds batlehub's index-url in a [global] section with your own \
                         keys (pip config set rewrote it without the markers): it works, but is \
                         yours now — delete the index-url line to stop using the instance"
            ),
            _ => {
                format!("{path} has a [global] section: add the index-url line below to it by hand")
            }
        })
        // An index in another section (`[install]` wins over
        // `[global]`), or an extra one pip also asks: a version the
        // instance withholds would install from there.
        .or_else(|| {
            cx.lines()
                .filter_map(|l| l.split_once('=').map(|(k, _)| k.trim()))
                .find(|k| matches!(*k, "index-url" | "extra-index-url" | "find-links"))
                .map(|k| {
                    format!("{path} sets {k} outside the block, which pip reads with or over it")
                })
        });
    if in_file.is_some() {
        return Ok(in_file);
    }
    // PIP_CONFIG_FILE is read on top of the user file, so it overrides
    // only an index-url of its own — or every file, as `os.devnull`.
    // pip skips the user file entirely when PIP_CONFIG_FILE names one
    // that exists (`os.devnull` included).
    Ok(cx
        .var(&["PIP_INDEX_URL", "PIP_EXTRA_INDEX_URL", "PIP_FIND_LINKS"])
        .or_else(|| {
            let file = env.vars.get("PIP_CONFIG_FILE").filter(|f| !f.is_empty())?;
            (Path::new(file).exists() && !same_file(Path::new(file), &t.path))
                .then(|| format!("$PIP_CONFIG_FILE ({file}) replaces {path}"))
        }))
}

pub(super) fn uv_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx { path, user, .. } = cx;
    let in_file = {
        let doc: toml::Table = toml::from_str(user)
            .with_context(|| format!("{path} is not valid TOML; fix it before running apply"))?;
        let default_index = doc
            .get("index")
            .and_then(|v| v.as_array())
            .is_some_and(|a| {
                a.iter()
                    .any(|i| i.get("default").and_then(toml::Value::as_bool) == Some(true))
            });
        // Any other `[[index]]` is asked before the default one.
        let other_index = doc
            .get("index")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty());
        if default_index || doc.contains_key("index-url") {
            Some(format!("{path} already sets a default index"))
        } else if other_index
            || ["extra-index-url", "find-links"]
                .iter()
                .any(|k| doc.contains_key(*k))
        {
            Some(format!(
                "{path} declares another index, which uv asks before the default one"
            ))
        } else {
            None
        }
    };
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok(cx.var(&[
        "UV_EXTRA_INDEX_URL",
        "UV_FIND_LINKS",
        "UV_INDEX_URL",
        "UV_DEFAULT_INDEX",
        "UV_INDEX",
        "UV_CONFIG_FILE",
        "UV_NO_CONFIG",
    ]))
}

pub(super) fn go_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx { path, .. } = cx;
    let in_file = cx
        .lines()
        .any(|l| l.starts_with("GOPROXY="))
        .then(|| format!("{path} already sets GOPROXY"));
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok(cx.var(&["GOPROXY"]))
}

pub(super) fn condarc_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx {
        env, path, user, t, ..
    } = cx;
    // A top-level YAML key twice does not parse.
    let in_file = user
        .lines()
        .any(|l| l.starts_with("channels:"))
        .then(|| format!("{path} already sets channels"));
    if in_file.is_some() {
        return Ok(in_file);
    }
    Ok(cx.var(&["CONDA_CHANNELS"]).or_else(|| {
        let mut files = vec![
            env.config_dir.join("conda/.condarc"),
            env.config_dir.join("conda/condarc"),
            env.home.join(".conda/.condarc"),
            env.home.join(".conda/condarc"),
            env.home.join(".mambarc"),
        ];
        files.extend(
            ["CONDARC", "MAMBARC"]
                .iter()
                .filter_map(|k| absolute_var(&env.vars, k)),
        );
        first_file_with(&files, &t.path, |c| {
            c.lines().any(|l| l.starts_with("channels:"))
        })
        .map(|f| {
            format!(
                "{} also sets channels, which conda merges with {path}",
                f.display()
            )
        })
    }))
}

pub(super) fn gemrc_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx {
        env,
        path,
        user,
        t,
        read,
        ..
    } = cx;
    let in_file = user
        .lines()
        .any(|l| l.starts_with(":sources:"))
        .then(|| format!("{path} already sets :sources:"));
    if in_file.is_some() {
        return Ok(in_file);
    }
    // gem reads `$XDG_CONFIG_HOME/gem/gemrc` only while ~/.gemrc does
    // not exist, and the `$GEMRC` files over ~/.gemrc.
    Ok({
        let xdg = env.config_dir.join("gem/gemrc");
        if read.current.is_none() && xdg.is_file() {
            Some(format!(
                "{} exists, and creating {path} would hide it from gem",
                xdg.display()
            ))
        } else {
            let files: Vec<PathBuf> = env
                .vars
                .get("GEMRC")
                .map(|v| std::env::split_paths(v).collect())
                .unwrap_or_default();
            first_file_with(&files, &t.path, |c| {
                c.lines().any(|l| l.starts_with(":sources:"))
            })
            .map(|f| {
                format!(
                    "$GEMRC names {}, whose :sources: gem reads over {path}",
                    f.display()
                )
            })
        }
    })
}

pub(super) fn nuget_conflict(cx: &ConflictCtx<'_>) -> Result<Option<String>> {
    let ConflictCtx { path, t, read, .. } = cx;
    // A whole file, so ours only when apply created it: JSON holds no
    // comment a block could be delimited by, and a NuGet.Config is one
    // XML document — a block appended after its root would not parse.
    let in_file = cx.whole_file();
    if in_file.is_some() {
        return Ok(in_file);
    }
    // NuGet adds every `~/.nuget/config/*.config` to the user file,
    // and on a case-sensitive file system reads a `nuget.config` it
    // finds first: either would keep another source beside ours.
    Ok({
        let dir = t.path.parent().unwrap_or(Path::new(""));
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join("../config"))
            .map(|d| {
                d.filter_map(|e| Some(e.ok()?.path()))
                    .filter(|p| {
                        p.extension()
                            .is_some_and(|e| e.eq_ignore_ascii_case("config"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        first_file_with(&files, &t.path, |c| c.contains("<packageSources"))
            .map(|f| {
                format!(
                    "{} adds package sources NuGet reads with {path}",
                    f.display()
                )
            })
            .or_else(|| {
                ["nuget.config", "NuGet.config"]
                    .iter()
                    .map(|n| dir.join(n))
                    .find(|f| read.current.is_none() && f.is_file())
                    .map(|f| {
                        format!(
                            "{} exists and NuGet may read it instead of {path}",
                            f.display()
                        )
                    })
            })
    })
}
