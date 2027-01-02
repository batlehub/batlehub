use crate::registry::http_client::CappedBody;
use async_trait::async_trait;
use chrono::DateTime;
use futures::TryStreamExt;
use serde::Deserialize;

use batlehub_core::{
    entities::{MetadataLinks, PackageId, PackageMetadata},
    error::CoreError,
    ports::{DocumentKind, FetchedArtifact, RegistryClient, UpstreamPackage, VersionDocument},
};

use super::http_client::{
    cache_control, encode_path, ensure_same_origin, fetch_json_document, fetch_text_document,
    new_http_client, no_redirect_client_pair, percent_encode, to_registry_error,
    UpstreamHttpOptions,
};

/// crates.io (or compatible) registry client.
///
/// Supported `PackageId` conventions:
/// - `version = "latest"`   → resolve via crates.io API (max_version)
/// - `version = "1.2.3"`    → specific version metadata
/// - `artifact = Some("dl")` → stream the `.crate` file for that version
pub struct CargoRegistryClient {
    http: super::http_client::UpstreamClient,
    base_url: String,
    /// Sparse-index base (`https://index.crates.io`), which is a *different*
    /// host from the API `base_url` (`https://crates.io`). Carried here so the
    /// index can be served through `ProxyService` — authorised, audited and
    /// filtered — rather than by a bare GET beside it.
    index_url: Option<String>,
    /// The index's `config.json` `dl` template, read once.
    dl_template: tokio::sync::OnceCell<String>,
    basic_auth: Option<(String, String)>,
    /// The `.crate` download pair, redirects off: [`super::ssrf`] walks every
    /// hop, credentialed only while it stays on the API or index origin. The
    /// download host is named by `config.json`'s `dl`, which is upstream data.
    dl_credentialed: reqwest::Client,
    dl_plain: reqwest::Client,
}

impl CargoRegistryClient {
    pub fn new(base_url: impl Into<String>, opts: &UpstreamHttpOptions) -> Result<Self, CoreError> {
        let http = new_http_client(Some(10), opts)?;
        let (dl_credentialed, dl_plain) = no_redirect_client_pair(opts)?;
        Ok(Self {
            http,
            base_url: base_url.into(),
            index_url: None,
            dl_template: tokio::sync::OnceCell::new(),
            basic_auth: opts.basic_auth.clone(),
            dl_credentialed,
            dl_plain,
        })
    }

    /// Point this client at the registry's sparse index.
    ///
    /// Separate from `new` because the index is configured independently of the
    /// API upstream (`index_url` in `[[registries]]`, defaulted per upstream),
    /// and a cargo registry in local-only mode has no index to proxy at all.
    pub fn with_index_url(mut self, index_url: impl Into<String>) -> Self {
        self.index_url = Some(index_url.into());
        self
    }

    fn get(&self, url: &str) -> crate::registry::http_client::UpstreamRequest {
        self.http.basic_auth_get(&self.basic_auth, url)
    }

    /// The `.crate` URL for an upstream-supplied `dl_path`, refused unless it
    /// stays on `base_url`'s origin: `dl_path` is upstream data, and a plain
    /// concatenation turns `.evil.example/x` into another host that receives
    /// this registry's credentials.
    fn dl_url(&self, dl_path: &str) -> Result<String, CoreError> {
        let url = format!("{}{}", self.base_url, dl_path);
        ensure_same_origin(&url, &self.base_url)?;
        Ok(url)
    }
}

/// The sparse index path for a crate name, per cargo's own layout.
///
/// `1/a`, `2/ab`, `3/a/abc`, then `ab/cd/abcdef`. Lower-cased, because the
/// index is stored that way and cargo lower-cases before looking a crate up.
pub fn sparse_index_path(name: &str) -> String {
    let lower = name.to_lowercase();
    match lower.chars().count() {
        0 => lower,
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", &lower[..1]),
        _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4]),
    }
}

/// Fill cargo's `dl` template for one version, per the sparse-registry spec:
/// no marker at all means `{dl}/{crate}/{version}/download`.
fn expand_dl(dl: &str, name: &str, version: &str, cksum: &str) -> String {
    const MARKERS: [&str; 5] = [
        "{crate}",
        "{version}",
        "{prefix}",
        "{lowerprefix}",
        "{sha256-checksum}",
    ];
    if !MARKERS.iter().any(|m| dl.contains(m)) {
        return format!("{}/{name}/{version}/download", dl.trim_end_matches('/'));
    }
    let prefix = |n: &str| {
        let path = sparse_index_path(n);
        path.rsplit_once('/')
            .map_or_else(String::new, |(p, _)| p.to_owned())
    };
    // sparse_index_path lower-cases; `{prefix}` keeps the name's own case.
    let lower = prefix(name);
    let cased = match name.len() {
        0..=3 => lower.clone(),
        _ => format!("{}/{}", &name[..2], &name[2..4]),
    };
    dl.replace("{crate}", name)
        .replace("{version}", version)
        .replace("{prefix}", &cased)
        .replace("{lowerprefix}", &lower)
        .replace("{sha256-checksum}", cksum)
}

// ── Serde types ───────────────────────────────────────────────────────────────

/// One line of a sparse index entry, the fields a download needs.
#[derive(Debug, Deserialize)]
struct IndexLine {
    vers: String,
    cksum: String,
    #[serde(default)]
    yanked: bool,
    #[serde(default)]
    pubtime: Option<String>,
}

#[derive(Debug, Deserialize)]
struct IndexConfig {
    dl: String,
}

#[derive(Debug, Deserialize)]
struct CratesIoResponse {
    #[serde(rename = "crate")]
    krate: CrateInfo,
    versions: Vec<CrateVersion>,
}

#[derive(Debug, Deserialize)]
struct CrateInfo {
    max_version: String,
    /// crates.io carries these on the crate, not the version: `Cargo.toml`'s
    /// `[package] repository` and `homepage` as of the most recent publish.
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CrateVersion {
    num: String,
    #[serde(rename = "dl_path")]
    dl_path: String,
    checksum: Option<String>,
    created_at: Option<String>,
    yanked: bool,
}

// ── RegistryClient impl ───────────────────────────────────────────────────────

#[async_trait]
impl RegistryClient for CargoRegistryClient {
    fn registry_type(&self) -> &str {
        "cargo"
    }

    /// The sparse index, as for a download: it carries the date, checksum and
    /// yank flag the rules read, and the API's `links` are only for display.
    async fn resolve_metadata_for_scan(
        &self,
        pkg: &PackageId,
    ) -> Result<PackageMetadata, CoreError> {
        match self.resolve_from_index(pkg).await? {
            Some(meta) => Ok(meta),
            None => self.resolve_metadata(pkg).await,
        }
    }

    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        // A download resolves from the sparse index: crates.io's API answers
        // about one request a second to a client like this one, and a build's
        // first fetch asks for hundreds of crates at once.
        if pkg.artifact.as_deref() == Some("dl") {
            if let Some(meta) = self.resolve_from_index(pkg).await? {
                return Ok(meta);
            }
        }
        let resp = self.fetch_crate_info(&pkg.name).await?;
        let version = Self::resolve_version(&resp, pkg)?;
        let resolved_version = version.num.clone();

        let download_url = if pkg.artifact.as_deref() == Some("dl") {
            // dl_path is a relative path like /api/v1/crates/serde/1.0.0/download
            Some(self.dl_url(&version.dl_path)?)
        } else {
            None
        };

        let published_at = version
            .created_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));

        let extra = serde_json::json!({
            "resolved_version": resolved_version,
            "dl_path": version.dl_path,
            "yanked": version.yanked,
            "links": MetadataLinks::new(
                resp.krate.repository.as_deref(),
                resp.krate.homepage.as_deref(),
            ),
        });

        Ok(PackageMetadata {
            id: PackageId {
                version: resolved_version,
                ..pkg.clone()
            },
            published_at,
            download_url,
            checksum: version.checksum.clone(),
            is_signed: None,
            extra,
            cache_control: None,
        })
    }

    /// The sparse index entry for one crate: newline-delimited JSON, one line
    /// per version.
    ///
    /// This is the document `cargo` resolves every dependency against, and
    /// routing it here is what puts it behind the rule chain, the audit trail
    /// and the metadata cache — none of which it went through when the handler
    /// fetched it with a bare `reqwest` GET.
    async fn fetch_version_document(
        &self,
        package: &str,
        kind: DocumentKind,
    ) -> Result<VersionDocument, CoreError> {
        if kind == DocumentKind::CRATE_INFO {
            let url = format!("{}/api/v1/crates/{}", self.base_url, encode_path(package));
            return fetch_json_document(self.get(&url), &format!("crate document for '{package}'"))
                .await;
        }
        if kind != DocumentKind::Versions {
            return Err(CoreError::NotSupported(format!(
                "cargo has no '{kind}' listing document"
            )));
        }
        let Some(index) = self.index_url.as_deref() else {
            return Err(CoreError::NotSupported(
                "this cargo registry has no sparse index configured".to_owned(),
            ));
        };
        let url = format!(
            "{}/{}",
            index.trim_end_matches('/'),
            encode_path(&sparse_index_path(package))
        );
        fetch_text_document(
            self.get(&url),
            &format!("cargo sparse index for '{package}'"),
            "text/plain; charset=utf-8",
        )
        .await
    }

    async fn list_versions(&self, package: &str) -> Result<Vec<String>, CoreError> {
        let resp = self.fetch_crate_info(package).await?;
        // Return non-yanked versions sorted oldest-first (crates.io returns newest-first).
        let mut versions: Vec<String> = resp
            .versions
            .into_iter()
            .filter(|v| !v.yanked)
            .map(|v| v.num)
            .collect();
        versions.reverse();
        Ok(versions)
    }

    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        if let Some(meta) = self.resolve_from_index(pkg).await? {
            if let Some(url) = meta.download_url.as_deref() {
                return self.stream_crate(url).await;
            }
        }
        let resp = self.fetch_crate_info(&pkg.name).await?;
        let version = Self::resolve_version(&resp, pkg)?;
        let url = self.dl_url(&version.dl_path)?;
        self.stream_crate(&url).await
    }

    /// The `.crate` from the URL `resolve_metadata` already found, so a first
    /// download costs no second lookup.
    async fn fetch_artifact_resolved(
        &self,
        pkg: &PackageId,
        resolved: &PackageMetadata,
    ) -> Result<Option<FetchedArtifact>, CoreError> {
        match (pkg.artifact.as_deref(), resolved.download_url.as_deref()) {
            (Some("dl"), Some(url)) => self.stream_crate(url).await.map(Some),
            _ => Ok(None),
        }
    }

    async fn search_packages(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<UpstreamPackage>, CoreError> {
        #[derive(Deserialize)]
        struct SearchResponse {
            crates: Vec<SearchCrate>,
        }
        #[derive(Deserialize)]
        struct SearchCrate {
            name: String,
            max_version: String,
            description: Option<String>,
        }

        let url = format!(
            "{}/api/v1/crates?q={}&per_page={}",
            self.base_url,
            percent_encode(query),
            limit.min(100),
        );
        let res = self.get(&url).send().await.map_err(to_registry_error)?;

        if !res.status().is_success() {
            return Ok(vec![]);
        }

        let body: SearchResponse = res.json().await.map_err(to_registry_error)?;

        Ok(body
            .crates
            .into_iter()
            .map(|c| UpstreamPackage {
                name: c.name,
                latest_version: c.max_version,
                description: c.description,
            })
            .collect())
    }
}

impl CargoRegistryClient {
    /// GET one `.crate`. Credentials go only to the API or index origin: the
    /// download host is named by upstream data (`dl` or `dl_path`), so an
    /// off-origin host — `static.crates.io` for crates.io — is fetched with no
    /// credential and refused when it resolves to a private address, on the
    /// first request and every redirect. `self.http` was not enough: it only
    /// left out the basic auth, and carries the bearer and `custom_header` as
    /// default headers.
    async fn stream_crate(&self, url: &str) -> Result<FetchedArtifact, CoreError> {
        tracing::debug!(url = %url, "fetching cargo crate");
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| CoreError::Registry(format!("invalid crate download URL '{url}': {e}")))?;
        let trusted: Vec<String> = std::iter::once(self.base_url.clone())
            .chain(self.index_url.clone())
            .collect();
        let response = super::ssrf::fetch_following_redirects_trusting(
            &self.dl_credentialed,
            &self.dl_plain,
            &self.basic_auth,
            &trusted,
            parsed,
        )
        .await?
        .error_for_status()
        .map_err(to_registry_error)?;

        let cache_control = cache_control(&response);

        let stream = response.bytes_stream().map_err(to_registry_error);

        Ok(FetchedArtifact {
            stream: Box::pin(stream),
            cache_control,
        })
    }

    /// A version's metadata from the sparse index and `config.json`'s `dl`,
    /// or `None` when this registry has no index or its entry carries no
    /// `pubtime` (the age gate's date then comes from the API).
    async fn resolve_from_index(
        &self,
        pkg: &PackageId,
    ) -> Result<Option<PackageMetadata>, CoreError> {
        let Some(index) = self.index_url.as_deref() else {
            return Ok(None);
        };
        if pkg.version == "latest" {
            return Ok(None);
        }
        let index = index.trim_end_matches('/');
        let url = format!("{index}/{}", encode_path(&sparse_index_path(&pkg.name)));
        let resp = self.get(&url).send().await.map_err(to_registry_error)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CoreError::NotFound(format!("crate {} not found", pkg.name)));
        }
        let text = resp
            .error_for_status()
            .map_err(to_registry_error)?
            .capped_text()
            .await?;
        let Some(line) = text
            .lines()
            .filter_map(|l| serde_json::from_str::<IndexLine>(l).ok())
            .find(|l| l.vers == pkg.version)
        else {
            return Err(CoreError::NotFound(format!(
                "crate {}@{} not found",
                pkg.name, pkg.version
            )));
        };
        // A yank stops new resolution, not the download a lockfile pinned
        // before it: crates.io serves it, and so does this proxy.
        let Some(published_at) = line
            .pubtime
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc))
        else {
            return Ok(None);
        };
        let dl = self
            .dl_template
            .get_or_try_init(|| async {
                let config: IndexConfig = self
                    .get(&format!("{index}/config.json"))
                    .send()
                    .await
                    .map_err(to_registry_error)?
                    .error_for_status()
                    .map_err(to_registry_error)?
                    .capped_json()
                    .await?;
                Ok::<_, CoreError>(config.dl)
            })
            .await?;
        Ok(Some(PackageMetadata {
            id: pkg.clone(),
            published_at: Some(published_at),
            download_url: Some(expand_dl(dl, &pkg.name, &line.vers, &line.cksum)),
            checksum: Some(line.cksum),
            is_signed: None,
            extra: serde_json::json!({
                "resolved_version": line.vers,
                "yanked": line.yanked,
            }),
            cache_control: None,
        }))
    }

    fn resolve_version<'a>(
        resp: &'a CratesIoResponse,
        pkg: &PackageId,
    ) -> Result<&'a CrateVersion, CoreError> {
        let resolved = if pkg.version == "latest" {
            resp.krate.max_version.as_str()
        } else {
            pkg.version.as_str()
        };
        resp.versions
            .iter()
            .find(|v| v.num == resolved && !v.yanked)
            .ok_or_else(|| {
                CoreError::NotFound(format!(
                    "crate {}@{} not found or yanked",
                    pkg.name, resolved
                ))
            })
    }

    async fn fetch_crate_info(&self, name: &str) -> Result<CratesIoResponse, CoreError> {
        let url = format!("{}/api/v1/crates/{}", self.base_url, encode_path(name));
        let resp = self.get(&url).send().await.map_err(to_registry_error)?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CoreError::NotFound(format!("crate {name} not found")));
        }

        resp.error_for_status()
            .map_err(to_registry_error)?
            .capped_json::<CratesIoResponse>()
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(max: &str, versions: &[(&str, bool)]) -> CratesIoResponse {
        CratesIoResponse {
            krate: CrateInfo {
                max_version: max.to_string(),
                repository: None,
                homepage: None,
            },
            versions: versions
                .iter()
                .map(|(num, yanked)| CrateVersion {
                    num: num.to_string(),
                    dl_path: format!("/api/v1/crates/test/{}/download", num),
                    checksum: None,
                    created_at: None,
                    yanked: *yanked,
                })
                .collect(),
        }
    }

    #[test]
    fn resolve_exact_version() {
        let r = resp("1.0.1", &[("1.0.1", false), ("1.0.0", false)]);
        let pkg = PackageId::new("cargo", "serde", "1.0.0");
        assert_eq!(
            CargoRegistryClient::resolve_version(&r, &pkg).unwrap().num,
            "1.0.0"
        );
    }

    #[test]
    fn resolve_latest_uses_max_version() {
        let r = resp("1.5.0", &[("1.5.0", false), ("1.0.0", false)]);
        let pkg = PackageId::new("cargo", "serde", "latest");
        assert_eq!(
            CargoRegistryClient::resolve_version(&r, &pkg).unwrap().num,
            "1.5.0"
        );
    }

    #[test]
    fn resolve_yanked_version_returns_not_found() {
        let r = resp("1.0.0", &[("1.0.0", true)]);
        let pkg = PackageId::new("cargo", "serde", "1.0.0");
        assert!(matches!(
            CargoRegistryClient::resolve_version(&r, &pkg),
            Err(CoreError::NotFound(_))
        ));
    }

    #[test]
    fn resolve_missing_version_returns_not_found() {
        let r = resp("2.0.0", &[("2.0.0", false)]);
        let pkg = PackageId::new("cargo", "serde", "1.0.0");
        assert!(matches!(
            CargoRegistryClient::resolve_version(&r, &pkg),
            Err(CoreError::NotFound(_))
        ));
    }

    #[test]
    fn dl_url_refuses_a_dl_path_that_changes_the_host() {
        let c =
            CargoRegistryClient::new("https://crates.io", &UpstreamHttpOptions::default()).unwrap();
        assert_eq!(
            c.dl_url("/api/v1/crates/serde/1.0.0/download").unwrap(),
            "https://crates.io/api/v1/crates/serde/1.0.0/download"
        );
        assert!(c.dl_url(".evil.example/x").is_err());
        assert!(c.dl_url("@169.254.169.254/latest/meta-data/").is_err());
    }

    #[test]
    fn dl_without_markers_appends_the_default_path() {
        assert_eq!(
            expand_dl("https://static.crates.io/crates", "serde", "1.0.0", "ab"),
            "https://static.crates.io/crates/serde/1.0.0/download"
        );
    }

    #[test]
    fn dl_markers_are_filled() {
        assert_eq!(
            expand_dl(
                "https://h/{prefix}/{lowerprefix}/{crate}/{version}/{sha256-checksum}",
                "Serde",
                "1.0.0",
                "ab"
            ),
            "https://h/Se/rd/se/rd/Serde/1.0.0/ab"
        );
        assert_eq!(
            expand_dl("https://h/{prefix}/{crate}", "abc", "1", "x"),
            "https://h/3/a/abc"
        );
    }

    /// A download is resolved and fetched from the index and `dl`, with no
    /// call to the rate-limited API, and a yanked version a lockfile pins is
    /// still served.
    #[tokio::test]
    async fn a_download_never_calls_the_api() {
        let mut server = mockito::Server::new_async().await;
        let api = server
            .mock("GET", mockito::Matcher::Regex("^/api/".to_owned()))
            .expect(0)
            .create_async()
            .await;
        let _config = server
            .mock("GET", "/index/config.json")
            .with_body(format!(r#"{{"dl":"{}/dl"}}"#, server.url()))
            .expect(1)
            .create_async()
            .await;
        let _index = server
            .mock("GET", "/index/se/rd/serde")
            .with_body(concat!(
                r#"{"name":"serde","vers":"1.0.0","cksum":"aa","yanked":false,"pubtime":"2020-01-02T03:04:05Z"}"#,
                "\n",
                r#"{"name":"serde","vers":"1.0.1","cksum":"bb","yanked":true,"pubtime":"2020-01-03T03:04:05Z"}"#,
                "\n",
            ))
            .create_async()
            .await;
        let _crate = server
            .mock("GET", "/dl/serde/1.0.0/download")
            .with_body("crate-bytes")
            .create_async()
            .await;
        let client = CargoRegistryClient::new(server.url(), &UpstreamHttpOptions::default())
            .unwrap()
            .with_index_url(format!("{}/index", server.url()));

        let pkg = PackageId::new("crates", "serde", "1.0.0").with_artifact("dl");
        let meta = client.resolve_metadata(&pkg).await.unwrap();
        assert_eq!(meta.checksum.as_deref(), Some("aa"));
        assert_eq!(
            meta.published_at.map(|t| t.to_rfc3339()),
            Some("2020-01-02T03:04:05+00:00".to_owned())
        );
        let fetched = client
            .fetch_artifact_resolved(&pkg, &meta)
            .await
            .unwrap()
            .unwrap();
        let bytes: Vec<_> = fetched.stream.try_collect().await.unwrap();
        assert_eq!(bytes.concat(), b"crate-bytes");
        assert!(client.fetch_artifact(&pkg).await.is_ok());

        let yanked = PackageId::new("crates", "serde", "1.0.1").with_artifact("dl");
        let meta = client.resolve_metadata(&yanked).await.unwrap();
        assert_eq!(meta.checksum.as_deref(), Some("bb"));
        assert_eq!(meta.extra["yanked"], true);
        let missing = PackageId::new("crates", "serde", "9.9.9").with_artifact("dl");
        assert!(matches!(
            client.resolve_metadata(&missing).await,
            Err(CoreError::NotFound(_))
        ));

        // A scan job's coordinate has no `artifact`: still the index, not the API.
        let scanned = PackageId::new("crates", "serde", "1.0.1");
        let meta = client.resolve_metadata_for_scan(&scanned).await.unwrap();
        assert_eq!(meta.checksum.as_deref(), Some("bb"));
        assert!(meta.published_at.is_some());
        api.assert_async().await;
    }

    /// `config.json`'s `dl` is upstream data: a host it names off the API and
    /// index origins gets no credential, and a private one gets no request at
    /// all. Before, the bearer token rode along as a default header and
    /// `http://169.254.169.254/...` was dialled.
    #[tokio::test]
    async fn an_off_origin_dl_gets_no_token_and_no_private_request() {
        let mut server = mockito::Server::new_async().await;
        let mut elsewhere = mockito::Server::new_async().await;
        let _config = server
            .mock("GET", "/index/config.json")
            .with_body(format!(r#"{{"dl":"{}/dl"}}"#, elsewhere.url()))
            .create_async()
            .await;
        let _index = server
            .mock("GET", "/index/se/rd/serde")
            .with_body(
                r#"{"name":"serde","vers":"1.0.0","cksum":"aa","yanked":false,"pubtime":"2020-01-02T03:04:05Z"}"#,
            )
            .create_async()
            .await;
        let stolen = elsewhere
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let opts = UpstreamHttpOptions {
            bearer_token: Some("registry-secret".to_owned()),
            ..Default::default()
        };
        let client = CargoRegistryClient::new(server.url(), &opts)
            .unwrap()
            .with_index_url(format!("{}/index", server.url()));

        let pkg = PackageId::new("crates", "serde", "1.0.0").with_artifact("dl");
        let meta = client.resolve_metadata(&pkg).await.unwrap();
        assert!(
            client.fetch_artifact_resolved(&pkg, &meta).await.is_err(),
            "a loopback download host is refused"
        );
        stolen.assert_async().await;
    }

    /// The whole upstream document, untyped: postmortem reads fields
    /// (`published_by`, `repository`) the typed `CratesIoResponse` drops.
    #[tokio::test]
    async fn the_crate_info_document_is_the_upstream_json_whole() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{"crate":{"name":"serde","repository":"https://github.com/serde-rs/serde"},
            "versions":[{"num":"1.0.0","published_by":{"login":"dtolnay"}}]}"#;
        let m = server
            .mock("GET", "/api/v1/crates/serde")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;
        let c = CargoRegistryClient::new(server.url(), &Default::default()).unwrap();
        let doc = c
            .fetch_version_document("serde", DocumentKind::CRATE_INFO)
            .await
            .unwrap();
        m.assert_async().await;
        let json = doc.body.as_json().unwrap();
        assert_eq!(json["versions"][0]["published_by"]["login"], "dtolnay");
    }
}
