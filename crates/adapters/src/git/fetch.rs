//! The mirror fetch (RFC 0056 §5.4, §6.3): protocol v2 over gix-transport's
//! blocking reqwest client, run on a blocking thread.
//!
//! * Only `http::connect` is ever called, on an `https://` remote the mirror
//!   checked when it was built.
//! * The forge credential is a configured header, so it goes to `remote`
//!   and nowhere else: no redirect is ever followed (§14 q15). A configured
//!   request hook is always installed for that reason, credential or not —
//!   with one, gix-transport answers any redirect with an error, which is
//!   what tells [`GitMirrorError::Redirected`] apart from a broken upstream.
//! * The `authenticate` callback never runs a credential helper: a forge that
//!   asks for a credential is a repository the mirror cannot read.
//! * The registry's proxy and CA bundle reach gix-transport's own reqwest
//!   client through `configure_client`, as `apply_upstream_tls` applies them
//!   to every other upstream client.

use std::io::Read as _;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gix_hash::ObjectId;
use gix_protocol::fetch::{Arguments, Response};
use gix_protocol::handshake::Ref;
use gix_protocol::transport::client::blocking_io::http;
use gix_protocol::transport::client::blocking_io::ExtendedBufRead as _;
use gix_protocol::transport::client::TransportWithoutIO as _;
use gix_protocol::transport::{Protocol, Service};

use batlehub_core::ports::GitMirrorError;

use super::packs::{ingest, IngestBounds, Ingested, PackSet};
use crate::registry::http_client::UpstreamHttpOptions;

/// A refresh's whole budget in time (§5.4).
pub(super) const DEADLINE: Duration = Duration::from_secs(600);

/// At most this many `have` lines: the tips a refresh already holds.
const MAX_HAVES: usize = 256;

/// More advertised refs than this and the repository is too large (§14 q10).
pub(super) const MAX_REFS: usize = super::snapshot::MAX_REFS;

/// Where and how one repository is fetched.
#[derive(Clone)]
pub(super) struct Remote {
    /// `https://{host}/{repo}.git`.
    pub url: String,
    /// `Authorization: …`, sent to `url`'s host only.
    pub headers: Vec<String>,
    pub http: UpstreamHttpOptions,
}

/// What the forge advertised under the refresh's patterns.
pub(super) struct Listed {
    /// `HEAD`'s target, when it is a symref to a valid name.
    pub head: Option<String>,
    pub refs: Vec<(String, ObjectId)>,
}

/// List the refs under `patterns`, then fetch what `held` lacks of them,
/// sending `held`'s tips as haves, and index it in memory.
pub(super) fn fetch(
    remote: &Remote,
    patterns: &[String],
    held: &PackSet,
    haves: &[ObjectId],
    bounds: IngestBounds<'_>,
) -> Result<(Listed, Option<Ingested>), GitMirrorError> {
    use gix_pack::Find as _;

    let started = Instant::now();
    let interrupt = bounds.interrupt;
    let url = gix_url::parse(gix_protocol::transport::bstr::BStr::new(
        remote.url.as_str(),
    ))
    .map_err(|_| GitMirrorError::Upstream)?;
    let mut transport = http::connect::<http::reqwest::Remote>(url, Protocol::V2, false);
    transport
        .configure(&options(remote))
        .map_err(|e| classify(&e))?;
    let mut progress = gix_utils::progress::Discard;
    let handshake = gix_protocol::handshake(
        &mut transport,
        Service::UploadPack,
        |_| Ok(None),
        Vec::new(),
        &mut progress,
    )
    .map_err(|e| classify(&e))?;
    if handshake.server_protocol_version != Protocol::V2 {
        tracing::warn!(remote = %redact(&remote.url), "git mirror: the forge does not speak protocol v2");
        return Err(GitMirrorError::Upstream);
    }
    let mut prefixes = gix_protocol::ls_refs::RefPrefixes::new();
    prefixes.extend(
        patterns
            .iter()
            .map(|p| p.split('*').next().unwrap_or(p).into())
            .chain(std::iter::once("HEAD".into())),
    );
    let advertised =
        gix_protocol::LsRefsCommand::new(Some(prefixes), &handshake.capabilities, agent())
            .invoke_blocking(&mut transport, &mut progress, false)
            .map_err(|e| classify(&e))?;
    let listed = listed(advertised, patterns)?;

    let mut wants: Vec<ObjectId> = listed
        .refs
        .iter()
        .map(|(_, id)| *id)
        .filter(|id| !held.contains(id))
        .collect();
    wants.sort();
    wants.dedup();
    if wants.is_empty() {
        return Ok((listed, None));
    }
    if started.elapsed() > DEADLINE || interrupt.load(Ordering::Relaxed) {
        return Err(GitMirrorError::Upstream);
    }

    let mut features =
        gix_protocol::Command::Fetch.default_features(Protocol::V2, &handshake.capabilities);
    features.push(agent());
    Response::check_required_features(Protocol::V2, &features).map_err(|e| classify(&e))?;
    let mut args = Arguments::new(Protocol::V2, features, false);
    args.add_feature("no-progress");
    for want in &wants {
        args.want(want);
    }
    for have in haves.iter().take(MAX_HAVES) {
        args.have(have);
    }
    let mut reader = args
        .send(&mut transport, true)
        .map_err(|e| classify(&gix_error::Error::from_error(e)))?;
    let response = Response::from_line_reader(Protocol::V2, &mut reader, true, false)
        .map_err(|e| classify(&e))?;
    // Sideband decoding starts after the section headers, as in gix's own fetch.
    reader.set_progress_handler(Some(Box::new(move |_, _| {
        if interrupt.load(Ordering::Relaxed) || started.elapsed() > DEADLINE {
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    })));
    if !response.has_pack() {
        return Err(GitMirrorError::Upstream);
    }
    let mut pack = Deadline {
        inner: &mut reader,
        started,
    };
    let ingested = ingest(&mut std::io::BufReader::new(&mut pack), held, bounds)?;
    // The response's closing flush: what the stream still holds is not ours.
    let _ = std::io::copy(&mut pack.take(64 * 1024), &mut std::io::sink());
    Ok((listed, Some(ingested)))
}

/// The pack stream, failing once the refresh is past its deadline.
struct Deadline<'a, R> {
    inner: &'a mut R,
    started: Instant,
}

impl<R: std::io::Read> std::io::Read for Deadline<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.started.elapsed() > DEADLINE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "refresh deadline",
            ));
        }
        self.inner.read(buf)
    }
}

/// The refs `patterns` cover, each name one git accepts; refused past
/// [`MAX_REFS`].
fn listed(advertised: Vec<Ref>, patterns: &[String]) -> Result<Listed, GitMirrorError> {
    let mut head = None;
    let mut refs = Vec::new();
    for r in advertised {
        let (name, target) = match r {
            // An unborn HEAD's branch is kept too: the snapshot serves it
            // as `unborn HEAD` (§6).
            Ref::Symbolic {
                full_ref_name,
                target,
                ..
            }
            | Ref::Unborn {
                full_ref_name,
                target,
            } if full_ref_name == "HEAD" => {
                head = String::from_utf8(target.into())
                    .ok()
                    .filter(|t| super::snapshot::validate_ref_name(t).is_ok());
                continue;
            }
            Ref::Unborn { .. } => continue,
            Ref::Direct {
                full_ref_name,
                object,
            } => (full_ref_name, object),
            Ref::Peeled {
                full_ref_name, tag, ..
            } => (full_ref_name, tag),
            Ref::Symbolic {
                full_ref_name,
                tag,
                object,
                ..
            } => (full_ref_name, tag.unwrap_or(object)),
        };
        let Ok(name) = String::from_utf8(name.into()) else {
            continue;
        };
        if super::snapshot::validate_ref_name(&name).is_err() {
            tracing::warn!("git mirror: the forge advertised a ref name git refuses; skipped");
            continue;
        }
        if patterns.iter().any(|p| matches(p, &name)) {
            refs.push((name, target));
        }
        if refs.len() > MAX_REFS {
            return Err(GitMirrorError::TooLarge);
        }
    }
    refs.sort_by(|a, b| a.0.cmp(&b.0));
    refs.dedup_by(|a, b| a.0 == b.0);
    Ok(Listed { head, refs })
}

/// A `[git] refs` pattern: a name, or a name with one `*`.
pub(super) fn matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((prefix, suffix)) => {
            name.len() >= prefix.len().saturating_add(suffix.len())
                && name.starts_with(prefix)
                && name.ends_with(suffix)
        }
    }
}

fn agent() -> gix_protocol::command::Feature {
    (
        "agent",
        Some(format!("batlehub/{}", env!("CARGO_PKG_VERSION"))),
    )
}

fn options(remote: &Remote) -> http::Options {
    let tls = remote.http.clone();
    let backend = http::reqwest::Options {
        configure_client: Some(Box::new(move |builder| {
            apply_tls(builder, &tls)
                .map_err(|e| gix_error::Error::from_error(std::io::Error::other(e)))
        })),
        // Always set, even with nothing to add: see the module header.
        configure_request: Some(Box::new(|_| Ok(()))),
    };
    http::Options {
        extra_headers: remote.headers.clone(),
        follow_redirects: http::options::FollowRedirects::All,
        connect_timeout: Some(Duration::from_secs(20)),
        user_agent: Some(format!("batlehub/{}", env!("CARGO_PKG_VERSION"))),
        backend: Some(Arc::new(Mutex::new(backend))),
        ..http::Options::default()
    }
}

/// `apply_upstream_tls`'s proxy and CA, on the blocking builder gix-transport
/// uses, with the refresh deadline as the request timeout.
fn apply_tls(
    mut builder: reqwest::blocking::ClientBuilder,
    opts: &UpstreamHttpOptions,
) -> Result<reqwest::blocking::ClientBuilder, String> {
    builder = builder.timeout(DEADLINE);
    if let Some(path) = &opts.ca_cert_path {
        let pem = std::fs::read(path).map_err(|_| "reading the CA bundle failed".to_owned())?;
        let cert = reqwest::Certificate::from_pem(&pem)
            .map_err(|_| "parsing the CA bundle failed".to_owned())?;
        builder = builder.add_root_certificate(cert);
    }
    if let Some(proxy_url) = &opts.proxy_url {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|_| "invalid proxy URL".to_owned())?;
        let proxy = match (&opts.proxy_username, &opts.proxy_password) {
            (Some(u), Some(p)) => proxy.basic_auth(u, p),
            _ => proxy,
        };
        builder = builder.proxy(
            proxy.no_proxy(
                opts.no_proxy
                    .as_deref()
                    .and_then(reqwest::NoProxy::from_string),
            ),
        );
    }
    Ok(builder)
}

/// The fixed error for what went wrong; the gix error itself, which can
/// carry the URL, is logged with it redacted (§7.3).
fn classify(err: &gix_error::Error) -> GitMirrorError {
    let mut stack: Vec<&(dyn std::error::Error + 'static)> = err.iter_errors().collect();
    let mut seen = 0usize;
    let mut verdict = None;
    while let Some(e) = stack.pop() {
        seen = seen.saturating_add(1);
        if seen > 256 {
            break;
        }
        if let Some(r) = e.downcast_ref::<reqwest::Error>() {
            if r.is_redirect() || r.status().is_some_and(|s| s.is_redirection()) {
                verdict = Some(GitMirrorError::Redirected);
                break;
            }
            if r.status()
                .is_some_and(|s| matches!(s.as_u16(), 401 | 403 | 404))
            {
                verdict.get_or_insert(GitMirrorError::NotFoundUpstream);
            }
        }
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::PermissionDenied {
                verdict.get_or_insert(GitMirrorError::NotFoundUpstream);
            }
            if let Some(inner) = io.get_ref() {
                stack.push(inner);
            }
        }
        if let Some(g) = e.downcast_ref::<gix_error::Error>() {
            stack.extend(g.iter_errors());
        }
        if let Some(source) = e.source() {
            stack.push(source);
        }
    }
    if err.is_unauthenticated() {
        verdict.get_or_insert(GitMirrorError::NotFoundUpstream);
    }
    let verdict = verdict.unwrap_or(GitMirrorError::Upstream);
    tracing::warn!(error = %redact(&format!("{err:?}")), %verdict, "git mirror: the fetch failed");
    verdict
}

/// `text` with every `scheme://userinfo@` reduced to `scheme://`, so a URL a
/// gix error quotes never logs a credential.
fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at.saturating_add(3));
        out.push_str(before);
        let host_end = after
            .find(|c: char| c == '/' || c.is_whitespace() || c == '"')
            .unwrap_or(after.len());
        let (authority, tail) = after.split_at(host_end);
        out.push_str(
            authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host),
        );
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_one_glob() {
        assert!(matches("refs/heads/*", "refs/heads/main"));
        assert!(matches("refs/tags/v*", "refs/tags/v1.0"));
        assert!(!matches("refs/tags/v*", "refs/tags/x1"));
        assert!(matches("refs/heads/main", "refs/heads/main"));
        assert!(!matches("refs/heads/main", "refs/heads/main2"));
        assert!(matches("refs/tags/*-rc", "refs/tags/1-rc"));
        assert!(!matches("refs/tags/a*a", "refs/tags/a"));
    }

    #[test]
    fn listing_filters_validates_and_reads_head() {
        let id = ObjectId::from_hex(&[b'a'; 40]).unwrap();
        let tag = ObjectId::from_hex(&[b'b'; 40]).unwrap();
        let listed = listed(
            vec![
                Ref::Symbolic {
                    full_ref_name: "HEAD".into(),
                    target: "refs/heads/main".into(),
                    tag: None,
                    object: id,
                },
                Ref::Direct {
                    full_ref_name: "refs/heads/main".into(),
                    object: id,
                },
                Ref::Direct {
                    full_ref_name: "refs/pull/1/head".into(),
                    object: id,
                },
                Ref::Direct {
                    full_ref_name: "refs/heads/a..b".into(),
                    object: id,
                },
                Ref::Peeled {
                    full_ref_name: "refs/tags/v1".into(),
                    tag,
                    object: id,
                },
            ],
            &["refs/heads/*".into(), "refs/tags/*".into()],
        )
        .unwrap();
        assert_eq!(listed.head.as_deref(), Some("refs/heads/main"));
        assert_eq!(
            listed.refs,
            vec![
                ("refs/heads/main".to_owned(), id),
                ("refs/tags/v1".to_owned(), tag)
            ]
        );
    }

    #[test]
    fn a_logged_url_loses_its_userinfo() {
        assert_eq!(
            redact("GET https://x-access-token:s3cr3t@github.com/o/r.git failed"),
            "GET https://github.com/o/r.git failed"
        );
        assert_eq!(redact("no url"), "no url");
    }
}
