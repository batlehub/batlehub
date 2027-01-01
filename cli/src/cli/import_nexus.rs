//! `batlehub-cli import nexus` (RFC 0059 §4.4): copy a Nexus hosted
//! repository into a BatleHub registry, as the caller, through the ordinary
//! publish routes.
//!
//! The Nexus credential stays on this machine: it is read from
//! `NEXUS_PASSWORD` or `~/.netrc` and sent only to the `--from` origin. Each
//! asset is checked against the checksum Nexus reports before it is
//! published, and each name's versions go lowest first, so `monotonic` takes a
//! whole history.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use batlehub_core::entities::RegistryKind;
use batlehub_core::services::version_order::VersionScheme;
use clap::Args;
use futures::StreamExt as _;
use reqwest::{header, Url};
use serde::Deserialize;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::api::admin::{ImportFailureDto, ImportReportDto};
use crate::api::{publish::with_maven_checksums, BatleHubClient};
use crate::exit::{ApiError, CliError, ExitCode};

/// An artifact larger than this is refused rather than held in memory; the
/// server's own publish ceiling is the same.
const MAX_ASSET_BYTES: u64 = 500 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Args)]
pub struct NexusImportArgs {
    /// The Nexus base URL, e.g. https://nexus.example.com
    #[arg(long)]
    pub from: String,
    /// The Nexus hosted repository to copy
    #[arg(long)]
    pub repository: String,
    /// The Nexus user; its password is read from NEXUS_PASSWORD or ~/.netrc
    #[arg(long)]
    pub nexus_user: Option<String>,
    /// The BatleHub registry that receives the versions
    #[arg(long)]
    pub registry: String,
    /// List what would be copied, and copy nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Resume from this Nexus continuationToken, as printed by an earlier run
    #[arg(long)]
    pub since: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Repository {
    format: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    items: Vec<Component>,
    continuation_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Component {
    #[serde(default)]
    group: Option<String>,
    name: String,
    version: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asset {
    download_url: String,
    path: String,
    #[serde(default)]
    checksum: BTreeMap<String, String>,
}

/// A component with the token of the page it was listed on, which is what a
/// resumed run passes to `--since`.
struct Listed {
    component: Component,
    page: Option<String>,
}

/// The formats an import can copy, as the BatleHub kind that receives them.
fn kind_of_format(format: &str) -> Option<RegistryKind> {
    Some(match format {
        "maven2" => RegistryKind::Maven,
        "npm" => RegistryKind::Npm,
        "pypi" => RegistryKind::Pypi,
        "nuget" => RegistryKind::Nuget,
        "rubygems" => RegistryKind::Rubygems,
        _ => return None,
    })
}

/// A Nexus client that sends its credential to one origin only.
struct Nexus {
    http: reqwest::Client,
    base: Url,
    auth: Option<(String, String)>,
}

impl Nexus {
    fn new(from: &str, user: Option<String>) -> Result<Self> {
        let base = Url::parse(from.trim_end_matches('/'))
            .with_context(|| format!("--from {from} is not a URL"))?;
        let auth = match user {
            Some(user) => {
                let password = std::env::var("NEXUS_PASSWORD")
                    .ok()
                    .or_else(|| netrc_password(&base, &user))
                    .ok_or_else(|| {
                        CliError::new(
                            ExitCode::Usage,
                            format!("no password for {user}: set NEXUS_PASSWORD or add a ~/.netrc entry for {}", base.host_str().unwrap_or("")),
                        )
                    })?;
                Some((user, password))
            }
            None => None,
        };
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("batlehub-cli/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self { http, base, auth })
    }

    fn same_origin(&self, url: &Url) -> bool {
        url.scheme() == self.base.scheme()
            && url.host_str() == self.base.host_str()
            && url.port_or_known_default() == self.base.port_or_known_default()
    }

    /// GET `url`, following redirects; the credential goes only to `--from`'s
    /// origin, so a redirect to a blob store is followed without it.
    async fn get(&self, url: Url) -> Result<reqwest::Response> {
        let mut url = url;
        for _ in 0..=MAX_REDIRECTS {
            let mut req = self.http.get(url.clone());
            if let (Some((user, password)), true) = (&self.auth, self.same_origin(&url)) {
                req = req.basic_auth(user, Some(password));
            }
            let resp = req.send().await.with_context(|| format!("GET {url}"))?;
            if !resp.status().is_redirection() {
                if !resp.status().is_success() {
                    bail!("GET {url}: Nexus answered {}", resp.status());
                }
                return Ok(resp);
            }
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|l| l.to_str().ok())
                .ok_or_else(|| anyhow::anyhow!("GET {url}: a redirect without Location"))?;
            url = url.join(location)?;
        }
        bail!("GET {url}: more than {MAX_REDIRECTS} redirects")
    }

    fn api(&self, path: &str) -> Result<Url> {
        Ok(Url::parse(&format!(
            "{}/service/rest/v1/{path}",
            self.base.as_str().trim_end_matches('/')
        ))?)
    }

    async fn repository(&self, name: &str) -> Result<Repository> {
        let url = self.api(&format!("repositories/{name}"))?;
        Ok(self.get(url).await?.json().await?)
    }

    async fn components(&self, repository: &str, since: Option<String>) -> Result<Vec<Listed>> {
        let mut out = Vec::new();
        let mut token = since;
        loop {
            let mut url = self.api("components")?;
            url.query_pairs_mut().append_pair("repository", repository);
            if let Some(t) = &token {
                url.query_pairs_mut().append_pair("continuationToken", t);
            }
            let page: Page = self.get(url).await?.json().await?;
            out.extend(page.items.into_iter().map(|component| Listed {
                component,
                page: token.clone(),
            }));
            match page.continuation_token {
                Some(next) if Some(&next) != token.as_ref() => token = Some(next),
                _ => return Ok(out),
            }
        }
    }

    /// The asset's bytes, bounded, and checked against the digest Nexus gives.
    async fn download(&self, asset: &Asset) -> Result<Vec<u8>> {
        let url = Url::parse(&asset.download_url)
            .or_else(|_| self.base.join(&asset.download_url))
            .with_context(|| format!("{}: bad downloadUrl", asset.path))?;
        let resp = self.get(url).await?;
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() as u64 + chunk.len() as u64 > MAX_ASSET_BYTES {
                bail!("{}: larger than {MAX_ASSET_BYTES} bytes", asset.path);
            }
            body.extend_from_slice(&chunk);
        }
        verify(asset, &body)?;
        Ok(body)
    }
}

fn verify(asset: &Asset, body: &[u8]) -> Result<()> {
    let (algo, want, got) = if let Some(want) = asset.checksum.get("sha256") {
        ("sha256", want, hex::encode(Sha256::digest(body)))
    } else if let Some(want) = asset.checksum.get("sha1") {
        ("sha1", want, hex::encode(Sha1::digest(body)))
    } else {
        bail!(
            "{}: Nexus gave no sha256 or sha1 to check it against",
            asset.path
        );
    };
    if !want.eq_ignore_ascii_case(&got) {
        bail!(
            "{}: {algo} mismatch (Nexus {want}, downloaded {got})",
            asset.path
        );
    }
    Ok(())
}

/// `password` of the `~/.netrc` entry for `base`'s host and `user`.
fn netrc_password(base: &Url, user: &str) -> Option<String> {
    let home = std::env::var_os("HOME")?;
    let text = std::fs::read_to_string(Path::new(&home).join(".netrc")).ok()?;
    netrc_lookup(&text, base.host_str()?, user)
}

fn netrc_lookup(text: &str, host: &str, user: &str) -> Option<String> {
    let mut words = text.split_whitespace();
    let (mut machine, mut login, mut password) = (None, None, None);
    let hit = |m: &Option<&str>, l: &Option<&str>| *m == Some(host) && *l == Some(user);
    while let Some(word) = words.next() {
        match word {
            "machine" => {
                if hit(&machine, &login) {
                    return password.map(str::to_owned);
                }
                (machine, login, password) = (words.next(), None, None);
            }
            "login" => login = words.next(),
            "password" => password = words.next(),
            _ => {}
        }
    }
    hit(&machine, &login)
        .then_some(password?)
        .map(str::to_owned)
}

/// The name BatleHub stores a Nexus component under.
fn batlehub_name(kind: RegistryKind, c: &Component) -> String {
    let group = c.group.as_deref().filter(|g| !g.is_empty());
    match (kind, group) {
        (RegistryKind::Maven, Some(g)) => format!("{g}:{}", c.name),
        (RegistryKind::Npm, Some(g)) => format!("@{}/{}", g.trim_start_matches('@'), c.name),
        _ => c.name.clone(),
    }
}

/// The assets a publish of `kind` sends, in the order it sends them: Maven's
/// POM last, no checksum sidecars or metadata, which the server derives.
fn publishable(kind: RegistryKind, assets: &[Asset]) -> Vec<Asset> {
    let keep = |p: &str| match kind {
        RegistryKind::Maven => {
            !p.ends_with("maven-metadata.xml")
                && ![".sha1", ".md5", ".sha256", ".sha512", ".asc"]
                    .iter()
                    .any(|s| p.ends_with(s))
        }
        RegistryKind::Npm => p.ends_with(".tgz"),
        RegistryKind::Pypi => [".whl", ".tar.gz", ".zip", ".tar.bz2"]
            .iter()
            .any(|s| p.ends_with(s)),
        RegistryKind::Nuget => p.ends_with(".nupkg"),
        RegistryKind::Rubygems => p.ends_with(".gem"),
        _ => false,
    };
    let mut out: Vec<Asset> = assets
        .iter()
        .filter(|a| keep(&a.path))
        .cloned()
        .map(|mut a| {
            a.path = a.path.trim_start_matches('/').to_owned();
            a
        })
        .collect();
    out.sort_by_key(|a| a.path.ends_with(".pom"));
    out
}

/// Each name's versions lowest first, by the format's own order.
fn ordered(kind: RegistryKind, mut listed: Vec<Listed>) -> Vec<Listed> {
    let scheme = VersionScheme::of(kind);
    listed.sort_by(|a, b| {
        let (a, b) = (&a.component, &b.component);
        (&a.group, &a.name).cmp(&(&b.group, &b.name)).then_with(|| {
            match scheme.newest_first(&a.version, &b.version) {
                Ordering::Less => Ordering::Greater,
                Ordering::Greater => Ordering::Less,
                Ordering::Equal => Ordering::Equal,
            }
        })
    });
    listed
}

fn is_conflict(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<ApiError>()
            .is_some_and(|a| a.status == 409)
            || c.downcast_ref::<CliError>()
                .is_some_and(|c| c.exit == ExitCode::Conflict)
    })
}

enum Outcome {
    Imported,
    Skipped,
}

async fn copy(
    nexus: &Nexus,
    client: &BatleHubClient,
    registry: &str,
    kind: RegistryKind,
    c: &Component,
    dir: &Path,
) -> Result<Outcome> {
    let assets = publishable(kind, &c.assets);
    if assets.is_empty() {
        bail!("no asset of this format to publish");
    }
    if kind == RegistryKind::Maven {
        // As `publish maven` sends them: each file with its sidecars, the
        // POM's sidecars before the POM, which is last and commits the version.
        let mut files = Vec::new();
        for a in &assets {
            let mut sent = with_maven_checksums(&a.path, nexus.download(a).await?);
            if a.path.ends_with(".pom") {
                sent.rotate_left(1);
            }
            files.extend(sent);
        }
        if let Some((pom, bytes)) = files.last() {
            let url = format!("/proxy/{registry}/maven2/{pom}");
            if client.maven_stored(&url, bytes).await? == Some(true) {
                return Ok(Outcome::Skipped);
            }
        }
        client.publish_maven(registry, &files).await?;
        return Ok(Outcome::Imported);
    }
    let name = batlehub_name(kind, c);
    let mut skipped = 0;
    for a in &assets {
        let bytes = nexus.download(a).await?;
        let file = a.path.rsplit('/').next().unwrap_or(&a.path);
        let path: PathBuf = dir.join(file);
        tokio::fs::write(&path, &bytes).await?;
        let sent = match kind {
            RegistryKind::Npm => client.publish_npm(registry, &name, &c.version, &path).await,
            RegistryKind::Pypi => {
                client
                    .publish_pypi(registry, &name, &c.version, &path)
                    .await
            }
            RegistryKind::Nuget => client.publish_nuget(registry, &path).await,
            RegistryKind::Rubygems => client.publish_rubygems(registry, &path).await,
            _ => bail!("{kind} cannot be imported"),
        };
        let _ = tokio::fs::remove_file(&path).await;
        match sent {
            Ok(()) => {}
            Err(e) if is_conflict(&e) => skipped += 1,
            Err(e) => return Err(e),
        }
    }
    Ok(if skipped == assets.len() {
        Outcome::Skipped
    } else {
        Outcome::Imported
    })
}

pub async fn run(args: NexusImportArgs, client: &BatleHubClient, json: bool) -> Result<()> {
    let nexus = Nexus::new(&args.from, args.nexus_user.clone())?;
    let repo = nexus.repository(&args.repository).await?;
    if repo.kind != "hosted" {
        bail!(
            "{} is a {} repository: only a hosted repository holds what it serves",
            args.repository,
            repo.kind
        );
    }
    let kind = kind_of_format(&repo.format).ok_or_else(|| {
        CliError::new(
            ExitCode::Usage,
            format!(
                "{} is a {} repository, which import nexus does not copy",
                args.repository, repo.format
            ),
        )
    })?;
    let target: RegistryKind = client
        .registry_kind(&args.registry)
        .await?
        .parse()
        .map_err(|e: String| anyhow::anyhow!(e))?;
    if target != kind {
        bail!(
            "{} holds {}, and {} is {target}",
            args.repository,
            repo.format,
            args.registry
        );
    }
    let listed = ordered(kind, nexus.components(&args.repository, args.since).await?);

    if args.dry_run {
        for l in &listed {
            println!(
                "would import {}@{}",
                batlehub_name(kind, &l.component),
                l.component.version
            );
        }
        println!(
            "{} version(s) in {}, nothing copied (--dry-run)",
            listed.len(),
            args.repository
        );
        return Ok(());
    }

    let dir = tempfile::tempdir()?;
    let mut report = ImportReportDto::default();
    let work = async {
        for l in &listed {
            let c = &l.component;
            let tag = format!("{}@{}", batlehub_name(kind, c), c.version);
            match copy(&nexus, client, &args.registry, kind, c, dir.path()).await {
                Ok(Outcome::Imported) => report.imported += 1,
                Ok(Outcome::Skipped) => report.skipped += 1,
                Err(e) => {
                    report.errors += 1;
                    if let Some(t) = &l.page {
                        eprintln!("{tag} failed; resume with --since {t}");
                    }
                    report.failures.push(ImportFailureDto {
                        tag,
                        asset: c.assets.first().map(|a| a.path.clone()).unwrap_or_default(),
                        error: format!("{e:#}"),
                    });
                }
            }
        }
    };
    tokio::select! {
        () = work => {}
        _ = tokio::signal::ctrl_c() => {
            let at = listed
                .get(report.imported + report.skipped + report.errors)
                .and_then(|l| l.page.clone());
            match at {
                Some(t) => eprintln!("interrupted; resume with --since {t}"),
                None => eprintln!("interrupted; re-run to resume: copied versions are skipped"),
            }
            return Err(CliError::new(ExitCode::Failure, "interrupted").into());
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Nexus import of {} into {}: imported {}, skipped {}, errors {}",
            args.repository, args.registry, report.imported, report.skipped, report.errors
        );
        for f in &report.failures {
            println!("  {}  {}", f.tag, f.error);
        }
    }
    if report.errors > 0 {
        return Err(if json {
            CliError::reported(ExitCode::Partial)
        } else {
            CliError::new(
                ExitCode::Partial,
                format!("{} version(s) did not import", report.errors),
            )
        }
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(path: &str) -> Asset {
        Asset {
            download_url: format!("http://n/{path}"),
            path: path.to_owned(),
            checksum: BTreeMap::new(),
        }
    }

    fn listed(name: &str, version: &str) -> Listed {
        Listed {
            component: Component {
                group: None,
                name: name.to_owned(),
                version: version.to_owned(),
                assets: vec![],
            },
            page: None,
        }
    }

    #[test]
    fn versions_go_lowest_first_by_the_formats_order() {
        let out = ordered(
            RegistryKind::Maven,
            vec![
                listed("a", "1.10.0"),
                listed("a", "1.9.0"),
                listed("a", "1.9.0-rc1"),
            ],
        );
        let v: Vec<&str> = out.iter().map(|l| l.component.version.as_str()).collect();
        assert_eq!(v, ["1.9.0-rc1", "1.9.0", "1.10.0"]);
    }

    #[test]
    fn maven_sends_the_pom_last_and_no_sidecars() {
        let assets = [
            asset("/org/a/x/1/x-1.pom"),
            asset("org/a/x/1/x-1.pom.sha1"),
            asset("org/a/x/1/x-1.jar"),
            asset("org/a/x/maven-metadata.xml"),
        ];
        let paths: Vec<String> = publishable(RegistryKind::Maven, &assets)
            .into_iter()
            .map(|a| a.path)
            .collect();
        assert_eq!(paths, ["org/a/x/1/x-1.jar", "org/a/x/1/x-1.pom"]);
    }

    #[test]
    fn names_carry_the_group_as_batlehub_stores_it() {
        let mut c = listed("widget", "1").component;
        c.group = Some("acme".into());
        assert_eq!(batlehub_name(RegistryKind::Npm, &c), "@acme/widget");
        assert_eq!(batlehub_name(RegistryKind::Maven, &c), "acme:widget");
        assert_eq!(batlehub_name(RegistryKind::Pypi, &c), "widget");
    }

    #[test]
    fn a_digest_mismatch_is_refused() {
        let mut a = asset("x.tgz");
        a.checksum
            .insert("sha256".into(), hex::encode(Sha256::digest(b"good")));
        assert!(verify(&a, b"good").is_ok());
        assert!(verify(&a, b"evil").is_err());
        assert!(verify(&asset("y.tgz"), b"good").is_err());
    }

    #[test]
    fn netrc_matches_host_and_login() {
        let text = "machine other login u password no\nmachine nexus.example.com login u password yes\nmachine nexus.example.com login v password no";
        assert_eq!(
            netrc_lookup(text, "nexus.example.com", "u").as_deref(),
            Some("yes")
        );
        assert_eq!(
            netrc_lookup(text, "nexus.example.com", "v").as_deref(),
            Some("no")
        );
        assert_eq!(netrc_lookup(text, "nexus.example.com", "w"), None);
    }

    #[test]
    fn the_credential_stays_on_the_from_origin() {
        let n = Nexus::new("https://nexus.example.com/", None).expect("client");
        assert!(n.same_origin(&Url::parse("https://nexus.example.com:443/x").expect("url")));
        assert!(!n.same_origin(&Url::parse("https://blobs.example.com/x").expect("url")));
        assert!(!n.same_origin(&Url::parse("http://nexus.example.com/x").expect("url")));
    }
}
