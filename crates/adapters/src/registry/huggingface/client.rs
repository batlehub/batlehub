use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde::Deserialize;

use super::super::http_client::{
    encode_path, fetch_linked_text, new_http_client, next_link, no_redirect_client_pair,
    percent_encode, to_registry_error, CappedBody, UpstreamClient, UpstreamHttpOptions,
    UpstreamRequest,
};
use super::models::{RefsView, RevisionView, TreeEntryView};
use batlehub_core::{
    entities::{MetadataReadme, PackageId, PackageMetadata, ReadmeFormat, RefKind},
    error::CoreError,
    ports::{
        FetchedArtifact, ForgeCommit, ForgeRegistry, HfError, HfRef, HfRefs, HfRevision,
        HfTreePage, HfTreeQuery, HfUpstreamRefusal, HuggingfaceUpstream, RegistryClient,
        ResolvedTarget,
    },
};

/// The most of one Hub document read into memory (RFC 0058 §5.2, §14 q57):
/// a `revision` lists every file of the commit in `siblings`.
const DOCUMENT_CAP: usize = 32 * 1024 * 1024;

/// A file body that sends nothing for this long is cut: a stall counts as a
/// reset on this kind, before the client's own 10 s read timeout fires
/// (RFC 0058 §5.3 L2). Until resume lands (phase 3) the cut fails the fill.
const BODY_IDLE: std::time::Duration = std::time::Duration::from_secs(10);

/// `stream`, ended with an error once no chunk arrives for `idle`.
fn idle_cut(
    stream: batlehub_core::ports::ByteStream,
    idle: std::time::Duration,
) -> batlehub_core::ports::ByteStream {
    use futures::StreamExt as _;
    Box::pin(futures::stream::unfold(
        Some(stream),
        move |state| async move {
            let mut stream = state?;
            match tokio::time::timeout(idle, stream.next()).await {
                Ok(Some(item)) => Some((item, Some(stream))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(CoreError::Registry(format!(
                        "the Hub sent nothing for {} s; the transfer was cut",
                        idle.as_secs()
                    ))),
                    None,
                )),
            }
        },
    ))
}

/// The longest `X-Error-Code` / `X-Error-Message` kept from upstream.
const ERROR_HEADER_MAX: usize = 512;

/// The Hugging Face Hub (RFC 0058 §5.1, §6.3).
///
/// `PackageId { name: "org/repo" | "datasets/org/repo", version: <commit>,
/// artifact: Some(<path>) }`. Every request is one [`UpstreamClient`]: the
/// configured credential goes to the Hub's API and `resolve` routes and to
/// the same-origin `307` of a small file, and a cross-origin hop — the LFS
/// file's `302` to the CDN — is re-sent without it, through a resolver that
/// refuses private addresses.
pub struct HuggingfaceRegistryClient {
    http: UpstreamClient,
    /// The Hub's root, e.g. `https://huggingface.co` (no trailing slash).
    base_url: String,
    basic_auth: Option<(String, String)>,
    /// The model card's read (`fetch_linked_readme`): the credential on the
    /// Hub's origin only, every redirect checked by hand.
    readme: (reqwest::Client, reqwest::Client),
}

/// A repository name split into the URL pieces the Hub uses.
struct RepoPath<'a> {
    /// `models` or `datasets`, after `/api/`.
    api: &'static str,
    /// `""` or `datasets/`, before the id in a `resolve` URL.
    prefix: &'static str,
    /// `org/name`, or a legacy `name`.
    id: &'a str,
}

fn repo_path(name: &str) -> Result<RepoPath<'_>, CoreError> {
    let (api, prefix, id) = match name.strip_prefix("datasets/") {
        Some(id) => ("datasets", "datasets/", id),
        None => ("models", "", name),
    };
    let segments: Vec<&str> = id.split('/').collect();
    if segments.len() > 2 || segments.iter().any(|s| s.is_empty()) {
        return Err(CoreError::InvalidInput(format!(
            "'{name}' is not a Hugging Face repository: expected 'org/name' or \
             'datasets/org/name'"
        )));
    }
    Ok(RepoPath { api, prefix, id })
}

fn parse_time(s: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s?)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// The licence the model card declares (`cardData.license`), what
/// `license_gate` reads (RFC 0058 §5.5). A list is kept whole, joined with
/// ` OR `, so it matches no single allowed licence: the refusing direction.
pub(super) fn card_license(revision: &serde_json::Value) -> Option<String> {
    match &revision["cardData"]["license"] {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        serde_json::Value::Array(list) => {
            let names: Vec<&str> = list.iter().filter_map(serde_json::Value::as_str).collect();
            (!names.is_empty()).then(|| names.join(" OR "))
        }
        _ => None,
    }
}

/// Upstream's refusal, with the headers the client keys its errors on.
fn refusal(resp: &reqwest::Response) -> HfError {
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.chars().take(ERROR_HEADER_MAX).collect())
    };
    HfError::Upstream(HfUpstreamRefusal {
        status: resp.status().as_u16(),
        error_code: header("x-error-code"),
        error_message: header("x-error-message"),
    })
}

fn bad_document(what: &str, e: impl std::fmt::Display) -> HfError {
    HfError::Core(CoreError::Registry(format!(
        "the Hub's {what} is not the expected JSON: {e}"
    )))
}

/// The files of a `tree` or `paths-info` array.
fn entries_of(
    document: &serde_json::Value,
) -> Result<Vec<batlehub_core::ports::HfTreeEntry>, HfError> {
    let items = document
        .as_array()
        .ok_or_else(|| bad_document("tree", "not an array"))?;
    items
        .iter()
        .map(|item| {
            TreeEntryView::deserialize(item)
                .map(TreeEntryView::into_entry)
                .map_err(|e| bad_document("tree", e))
        })
        .filter_map(Result::transpose)
        .collect()
}

/// The `cursor` of an absolute `Link: <…?cursor=…>; rel="next"`.
fn next_cursor(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let link = next_link(headers)?;
    let url = reqwest::Url::parse(&link).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == "cursor")
        .map(|(_, v)| v.into_owned())
}

impl HuggingfaceRegistryClient {
    pub fn new(base_url: impl Into<String>, opts: &UpstreamHttpOptions) -> Result<Self, CoreError> {
        let http = new_http_client(Some(10), opts).map_err(CoreError::Other)?;
        let readme = no_redirect_client_pair(opts)?;
        Ok(Self::from_parts(
            base_url,
            http,
            opts.basic_auth.clone(),
            readme,
        ))
    }

    pub(super) fn from_parts(
        base_url: impl Into<String>,
        http: UpstreamClient,
        basic_auth: Option<(String, String)>,
        readme: (reqwest::Client, reqwest::Client),
    ) -> Self {
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            basic_auth,
            readme,
        }
    }

    fn api_url(&self, rp: &RepoPath<'_>, tail: &str) -> String {
        format!(
            "{}/api/{}/{}{tail}",
            self.base_url,
            rp.api,
            encode_path(rp.id)
        )
    }

    /// `/{prefix}{repo}/resolve/{quote(rev, safe="")}/{quote(path)}`, the
    /// client's own spelling (`file_download.py:290`).
    fn resolve_url(&self, rp: &RepoPath<'_>, rev: &str, path: &str) -> String {
        format!(
            "{}/{}{}/resolve/{}/{}",
            self.base_url,
            rp.prefix,
            encode_path(rp.id),
            percent_encode(rev),
            encode_path(path)
        )
    }

    fn get(&self, url: &str) -> UpstreamRequest {
        self.http.basic_auth_get(&self.basic_auth, url)
    }

    async fn send(&self, req: UpstreamRequest) -> Result<reqwest::Response, HfError> {
        let resp = req.send().await.map_err(to_registry_error)?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(refusal(&resp))
        }
    }

    async fn read_json(resp: reqwest::Response, what: &str) -> Result<serde_json::Value, HfError> {
        let body = resp.capped_bytes_within(DOCUMENT_CAP).await?;
        serde_json::from_slice(&body).map_err(|e| bad_document(what, e))
    }
}

#[async_trait]
impl HuggingfaceUpstream for HuggingfaceRegistryClient {
    async fn canonical_name(&self, repo: &str) -> Result<String, HfError> {
        let rp = repo_path(repo)?;
        if rp.id.contains('/') {
            return Ok(repo.to_owned());
        }
        // Upstream answers a legacy name with a same-origin `307` to the
        // canonical one, which the client follows; the answer's URL names it.
        // The body (the model's whole info) is never read.
        let resp = self.send(self.get(&self.api_url(&rp, ""))).await?;
        let prefix = format!("/api/{}/", rp.api);
        let id = resp
            .url()
            .path()
            .strip_prefix(&prefix)
            .map(str::to_owned)
            .filter(|id| {
                let mut parts = id.split('/');
                matches!(
                    (parts.next(), parts.next(), parts.next()),
                    (Some(o), Some(n), None)
                        if !o.is_empty() && !n.is_empty() && !id.contains('%')
                )
            });
        match id {
            Some(id) => Ok(format!("{}{id}", rp.prefix)),
            // Not renamed: the legacy name is the only one.
            None if resp.url().path() == format!("{prefix}{}", rp.id) => Ok(repo.to_owned()),
            None => Err(HfError::Core(CoreError::Registry(format!(
                "the Hub named '{repo}' by an unexpected URL"
            )))),
        }
    }

    async fn revision(&self, repo: &str, rev: &str) -> Result<HfRevision, HfError> {
        let rp = repo_path(repo)?;
        let url = self.api_url(&rp, &format!("/revision/{}", percent_encode(rev)));
        let document = Self::read_json(self.send(self.get(&url)).await?, "revision").await?;
        let view = RevisionView::deserialize(&document).map_err(|e| bad_document("revision", e))?;
        Ok(HfRevision {
            sha: view.sha.to_ascii_lowercase(),
            last_modified: parse_time(view.last_modified.as_deref()),
            document,
        })
    }

    async fn tree_page(
        &self,
        repo: &str,
        rev: &str,
        query: &HfTreeQuery,
    ) -> Result<HfTreePage, HfError> {
        let rp = repo_path(repo)?;
        let mut tail = format!("/tree/{}", percent_encode(rev));
        if let Some(path) = query.path.as_deref().filter(|p| !p.is_empty()) {
            tail.push('/');
            tail.push_str(&encode_path(path));
        }
        let mut params = Vec::new();
        if query.recursive {
            params.push("recursive=true".to_owned());
        }
        if query.expand {
            params.push("expand=true".to_owned());
        }
        if let Some(limit) = query.limit {
            params.push(format!("limit={limit}"));
        }
        if let Some(cursor) = &query.cursor {
            params.push(format!("cursor={}", percent_encode(cursor)));
        }
        if !params.is_empty() {
            tail.push('?');
            tail.push_str(&params.join("&"));
        }
        let resp = self.send(self.get(&self.api_url(&rp, &tail))).await?;
        let next_cursor = next_cursor(resp.headers());
        let document = Self::read_json(resp, "tree").await?;
        Ok(HfTreePage {
            entries: entries_of(&document)?,
            document,
            next_cursor,
        })
    }

    async fn paths_info(
        &self,
        repo: &str,
        rev: &str,
        paths: &[String],
        expand: bool,
    ) -> Result<HfTreePage, HfError> {
        let rp = repo_path(repo)?;
        let url = self.api_url(&rp, &format!("/paths-info/{}", percent_encode(rev)));
        let mut form: Vec<(&str, &str)> = paths.iter().map(|p| ("paths", p.as_str())).collect();
        if expand {
            form.push(("expand", "true"));
        }
        let mut req = self.http.post(&url).form(&form);
        if let Some((u, p)) = &self.basic_auth {
            req = req.basic_auth(u, Some(p));
        }
        let document = Self::read_json(self.send(req).await?, "paths-info").await?;
        Ok(HfTreePage {
            entries: entries_of(&document)?,
            document,
            next_cursor: None,
        })
    }

    async fn refs(&self, repo: &str) -> Result<HfRefs, HfError> {
        let rp = repo_path(repo)?;
        let url = self.api_url(&rp, "/refs?include_prs=1");
        let document = Self::read_json(self.send(self.get(&url)).await?, "refs").await?;
        let view = RefsView::deserialize(&document).map_err(|e| bad_document("refs", e))?;
        let convert = |v: Vec<super::models::RefView>| v.into_iter().map(HfRef::from).collect();
        Ok(HfRefs {
            branches: convert(view.branches),
            tags: convert(view.tags),
            pull_requests: convert(view.pull_requests),
            document,
        })
    }
}

#[async_trait]
impl RegistryClient for HuggingfaceRegistryClient {
    fn registry_type(&self) -> &str {
        "huggingface"
    }

    /// A commit's date (the age gate's) without a path; with one, the file's
    /// size and checksum as well (RFC 0058 §6.3).
    async fn resolve_metadata(&self, pkg: &PackageId) -> Result<PackageMetadata, CoreError> {
        let rp = repo_path(&pkg.name)?;
        let Some(path) = pkg.artifact.as_deref() else {
            let rev = self.revision(&pkg.name, &pkg.version).await?;
            // What the `gated` and `private` controls read (RFC 0058 §5.5):
            // `gated` is `false`, `"auto"` or `"manual"` upstream.
            let gated = rev.document.get("gated").is_some_and(|g| {
                !matches!(g, serde_json::Value::Bool(false) | serde_json::Value::Null)
            });
            let private = rev.document.get("private") == Some(&serde_json::Value::Bool(true));
            // The model card, when the commit has one: read later, in the
            // detached README task, through `fetch_linked_readme`.
            let readme = rev.document["siblings"]
                .as_array()
                .is_some_and(|s| s.iter().any(|f| f["rfilename"] == "README.md"))
                .then(|| {
                    let url = self.resolve_url(&rp, &rev.sha, "README.md");
                    MetadataReadme::linked(url, ReadmeFormat::Markdown)
                });
            let mut extra = serde_json::json!({
                "commit": rev.sha, "gated": gated, "private": private,
                "license": card_license(&rev.document),
            });
            if let Some(readme) = readme {
                extra["readme"] = serde_json::to_value(readme)
                    .map_err(|e| CoreError::Registry(format!("the model card's link: {e}")))?;
            }
            let mut meta = PackageMetadata::minimal(pkg.clone(), extra);
            meta.published_at = rev.last_modified;
            return Ok(meta);
        };
        let wanted = [path.to_owned()];
        let (page, rev) = futures::try_join!(
            self.paths_info(&pkg.name, &pkg.version, &wanted, false),
            self.revision(&pkg.name, &pkg.version),
        )?;
        let entry = page
            .entries
            .into_iter()
            .find(|e| e.path == path)
            .ok_or_else(|| {
                CoreError::NotFound(format!("EntryNotFound: {} has no file '{path}'", pkg.name))
            })?;
        let mut meta = PackageMetadata::minimal(
            pkg.clone(),
            serde_json::json!({
                "commit": rev.sha,
                "size": entry.size,
                "lfs": entry.lfs_oid.is_some(),
                "xetHash": entry.xet_hash,
                "license": card_license(&rev.document),
            }),
        );
        meta.published_at = rev.last_modified;
        meta.checksum = entry.checksum();
        meta.download_url = Some(self.resolve_url(&rp, &rev.sha, path));
        Ok(meta)
    }

    /// The file's bytes: `GET` on `resolve`, the same-origin `307` followed
    /// with the credential and the CDN's `302` without it, by
    /// [`UpstreamClient`]. The content is addressed by commit and `oid`, so
    /// upstream's `cache-control: no-store` is never reported (RFC 0058 §5.3 L7).
    async fn fetch_artifact(&self, pkg: &PackageId) -> Result<FetchedArtifact, CoreError> {
        let rp = repo_path(&pkg.name)?;
        let path = pkg.artifact.as_deref().ok_or_else(|| {
            CoreError::InvalidInput(format!("{}: a Hub file is named by its path", pkg.name))
        })?;
        let req = self
            .get(&self.resolve_url(&rp, &pkg.version, path))
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        let resp = self.send(req).await?;
        Ok(FetchedArtifact {
            stream: idle_cut(
                Box::pin(resp.bytes_stream().map_err(to_registry_error)),
                BODY_IDLE,
            ),
            cache_control: None,
        })
    }

    /// The commits the repository's branches and tags point at.
    async fn list_versions(&self, package: &str) -> Result<Vec<String>, CoreError> {
        let refs = self.refs(package).await?;
        let mut commits: Vec<String> = refs
            .branches
            .iter()
            .chain(&refs.tags)
            .map(|r| r.target_commit.to_ascii_lowercase())
            .collect();
        commits.sort();
        commits.dedup();
        Ok(commits)
    }

    fn forge(&self) -> Option<&dyn ForgeRegistry> {
        Some(self)
    }

    fn huggingface(&self) -> Option<&dyn HuggingfaceUpstream> {
        Some(self)
    }

    /// The model card, `README.md` at the commit, on the Hub's own origin.
    /// shortcut: no CDN host is admitted, so a card stored in LFS (rare: the
    /// Hub keeps text in git) reads as absent; widen when one is seen.
    async fn fetch_linked_readme(
        &self,
        url: &str,
        max_bytes: usize,
    ) -> Result<Option<String>, CoreError> {
        fetch_linked_text(
            &self.readme.0,
            &self.readme.1,
            &self.basic_auth,
            url,
            &self.base_url,
            &[],
            max_bytes,
        )
        .await
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    #[tokio::test]
    async fn a_body_idle_for_the_limit_is_cut_with_an_error() {
        use futures::StreamExt as _;
        let first = futures::stream::iter([Ok(bytes::Bytes::from_static(b"ab"))]);
        let stalled = first.chain(futures::stream::pending());
        let mut cut = idle_cut(Box::pin(stalled), std::time::Duration::from_millis(50));
        assert_eq!(cut.next().await.unwrap().unwrap(), "ab");
        let err = cut.next().await.unwrap().unwrap_err();
        assert!(err.to_string().contains("the Hub sent nothing"), "{err}");
        assert!(cut.next().await.is_none());
    }
}

#[cfg(test)]
mod readme_tests {
    use super::*;

    /// The commit's metadata links its model card when it has one, and the
    /// link is read back on the Hub's origin.
    #[tokio::test]
    async fn the_model_card_is_linked_at_the_commit_and_read() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut server = mockito::Server::new_async().await;
        for (repo, files) in [("a/card", vec!["README.md"]), ("a/none", vec![])] {
            let siblings: Vec<_> = files
                .iter()
                .map(|f| serde_json::json!({ "rfilename": f }))
                .collect();
            server
                .mock("GET", format!("/api/models/{repo}/revision/{sha}").as_str())
                .with_body(serde_json::json!({ "sha": sha, "siblings": siblings }).to_string())
                .create_async()
                .await;
        }
        server
            .mock("GET", format!("/a/card/resolve/{sha}/README.md").as_str())
            .with_body("# card")
            .create_async()
            .await;
        let client = HuggingfaceRegistryClient {
            http: new_http_client(Some(10), &UpstreamHttpOptions::default()).unwrap(),
            base_url: server.url(),
            basic_auth: None,
            // The SSRF-guarded half would refuse the loopback mock.
            readme: {
                let plain = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap();
                (plain.clone(), plain)
            },
        };
        let meta = client
            .resolve_metadata(&PackageId::new("hf", "a/card", sha))
            .await
            .unwrap();
        let found = MetadataReadme::from_extra(&meta.extra).unwrap();
        let url = found.url.unwrap();
        assert_eq!(
            url,
            format!("{}/a/card/resolve/{sha}/README.md", server.url())
        );
        assert_eq!(
            client
                .fetch_linked_readme(&url, 1024)
                .await
                .unwrap()
                .as_deref(),
            Some("# card")
        );
        let meta = client
            .resolve_metadata(&PackageId::new("hf", "a/none", sha))
            .await
            .unwrap();
        assert!(MetadataReadme::from_extra(&meta.extra).is_none());
    }
}

#[async_trait]
impl ForgeRegistry for HuggingfaceRegistryClient {
    /// Tag, then branch (a pull request's `refs/pr/N` counts as one), from
    /// one `refs` read. A ref is matched by its short name or its full one.
    async fn resolve_ref(
        &self,
        owner_repo: &str,
        git_ref: &str,
    ) -> Result<ResolvedTarget, CoreError> {
        let refs = match self.refs(owner_repo).await {
            Ok(refs) => refs,
            // A gated repository answers `refs` `401 GatedRepo` to a token that
            // has not accepted its terms, but still answers `revision`: resolve
            // there, as a branch (the mutable, warned reading), so the gated
            // policy decides and not the upstream error.
            Err(HfError::Upstream(r)) if r.is_gated() => {
                let rev = self.revision(owner_repo, git_ref).await?;
                return Ok(ResolvedTarget {
                    kind: RefKind::Branch,
                    sha: rev.sha,
                    object_date: None,
                    publisher: None,
                });
            }
            Err(e) => return Err(e.into()),
        };
        let find = |list: &[HfRef]| {
            list.iter()
                .find(|r| r.name == git_ref || r.git_ref == git_ref)
                .map(|r| r.target_commit.to_ascii_lowercase())
        };
        let (kind, sha) = if let Some(sha) = find(&refs.tags) {
            (RefKind::Tag, sha)
        } else if let Some(sha) = find(&refs.branches).or_else(|| find(&refs.pull_requests)) {
            (RefKind::Branch, sha)
        } else {
            return Err(CoreError::NotFound(format!(
                "RevisionNotFound: {owner_repo} has no ref '{git_ref}'"
            )));
        };
        Ok(ResolvedTarget {
            kind,
            sha,
            object_date: None,
            publisher: None,
        })
    }

    /// The commit's date is the `revision` document's `lastModified`.
    async fn commit(&self, owner_repo: &str, sha: &str) -> Result<ForgeCommit, CoreError> {
        let rev = self.revision(owner_repo, sha).await?;
        Ok(ForgeCommit {
            sha: rev.sha,
            committed_at: rev.last_modified,
            committer: None,
        })
    }

    fn repo_web_url(&self, owner_repo: &str) -> Option<String> {
        let rp = repo_path(owner_repo).ok()?;
        Some(format!("{}/{}{}", self.base_url, rp.prefix, rp.id))
    }
}
