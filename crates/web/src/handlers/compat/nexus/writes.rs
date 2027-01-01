//! The Nexus REST writes (RFC 0059 §4.3): `POST /components` and
//! `DELETE /components/{id}`.
//!
//! An upload is rewritten into the body the format's own client sends and
//! handed to that format's native publish path, so it meets every gate a
//! native publish meets. A delete is the one local delete every other route
//! uses.

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::Arc;

use actix_multipart::Multipart;
use actix_web::http::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use actix_web::{delete, post, web, HttpRequest, HttpResponse, Responder};
use base64::Engine as _;
use batlehub_core::entities::{Identity, RegistryKind};
use batlehub_core::error::CoreError;
use batlehub_core::services::nexus_ids::NexusId;
use batlehub_core::services::LocalRegistryService;
use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use serde::Deserialize;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use utoipa::IntoParams;

use super::{disabled, not_found, Nexus};
use crate::error::AppError;
use crate::extractors::AuthIdentity;
use crate::handlers::proxy::common::{admit_publish, PublishBody, MAX_UPLOAD_BYTES};
use crate::handlers::proxy::{maven, npm, nuget, pypi, rubygems};
use crate::services::NotificationService;
use crate::{RegistryHostMap, RegistryMap, RegistryModeMap};

/// `package.json` is a few KiB; this bounds what one tarball entry may claim.
const MAX_PACKAGE_JSON: u64 = 1024 * 1024;

#[derive(Debug, Deserialize, IntoParams)]
pub struct UploadQuery {
    /// The Nexus repository to upload to.
    pub repository: String,
}

struct Field {
    filename: Option<String>,
    bytes: Bytes,
}

/// Every named field of the form, bounded by [`MAX_UPLOAD_BYTES`] in all.
async fn fields(mut form: Multipart) -> Result<HashMap<String, Field>, AppError> {
    let mut out = HashMap::new();
    let mut total: u64 = 0;
    while let Some(field) = form.next().await {
        let mut field =
            field.map_err(|e| AppError::bad_request(format!("multipart error: {e}")))?;
        let name = field.name().unwrap_or("").to_owned();
        let filename = field
            .content_disposition()
            .and_then(|cd| cd.get_filename())
            .map(str::to_owned);
        let mut buf = BytesMut::new();
        while let Some(chunk) = field.next().await {
            let chunk = chunk.map_err(|e| AppError::bad_request(format!("chunk error: {e}")))?;
            total += chunk.len() as u64;
            if total > MAX_UPLOAD_BYTES {
                return Err(AppError::from(CoreError::PayloadTooLarge(format!(
                    "upload exceeds the {MAX_UPLOAD_BYTES}-byte limit"
                ))));
            }
            buf.extend_from_slice(&chunk);
        }
        if !name.is_empty() {
            out.insert(
                name,
                Field {
                    filename,
                    bytes: buf.freeze(),
                },
            );
        }
    }
    Ok(out)
}

fn text(fields: &HashMap<String, Field>, name: &str) -> Option<String> {
    fields
        .get(name)
        .map(|f| String::from_utf8_lossy(&f.bytes).trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn asset<'f>(fields: &'f HashMap<String, Field>, name: &str) -> Result<&'f Field, AppError> {
    fields
        .get(name)
        .filter(|f| !f.bytes.is_empty())
        .ok_or_else(|| AppError::bad_request(format!("missing '{name}'")))
}

/// A `multipart/form-data` body of `parts`, as a native publish route reads it.
fn form(parts: &[(&str, Option<&str>, &[u8])]) -> Result<Multipart, AppError> {
    let mut seed = Sha256::new();
    for (_, _, bytes) in parts {
        seed.update(bytes);
    }
    // A body cannot contain a digest of itself, so the boundary never occurs in it.
    let boundary = format!("nexus-{}", &hex::encode(seed.finalize())[..32]);
    let mut body = BytesMut::new();
    for (name, filename, bytes) in parts {
        let disposition = match filename {
            Some(f) if f.contains(['"', '\r', '\n']) => {
                return Err(AppError::bad_request("invalid asset filename"))
            }
            Some(f) => format!("form-data; name=\"{name}\"; filename=\"{f}\""),
            None => format!("form-data; name=\"{name}\""),
        };
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: {disposition}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let mut headers = HeaderMap::new();
    let ct = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .map_err(|_| AppError::bad_request("invalid multipart boundary"))?;
    headers.insert(CONTENT_TYPE, ct);
    let body = body.freeze();
    Ok(Multipart::new(
        &headers,
        futures::stream::once(async move { Ok(body) }),
    ))
}

/// The tarball's `package/package.json`, as `npm publish` reads it.
fn package_json(tgz: &[u8]) -> Result<serde_json::Value, AppError> {
    let bad = |m: &str| AppError::bad_request(format!("npm.asset: {m}"));
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tgz));
    let entries = archive
        .entries()
        .map_err(|_| bad("not a gzipped tarball"))?;
    let mut found = None;
    for entry in entries {
        let entry = entry.map_err(|_| bad("not a gzipped tarball"))?;
        if entry.path().ok().as_deref() != Some(std::path::Path::new("package/package.json")) {
            continue;
        }
        if found.is_some() {
            return Err(bad("more than one package/package.json"));
        }
        let mut raw = String::new();
        entry
            .take(MAX_PACKAGE_JSON)
            .read_to_string(&mut raw)
            .map_err(|_| bad("unreadable package.json"))?;
        found = Some(raw);
    }
    let raw = found.ok_or_else(|| bad("no package/package.json"))?;
    serde_json::from_str(&raw).map_err(|e| bad(&format!("invalid package.json: {e}")))
}

/// The document `npm publish` sends for `tgz`: its `package.json` as the one
/// version, with the tarball attached.
fn npm_document(tgz: &[u8]) -> Result<(String, serde_json::Value), AppError> {
    let mut manifest = package_json(tgz)?;
    let field = |k: &str| {
        manifest
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| AppError::bad_request(format!("npm.asset: package.json has no {k}")))
    };
    let (name, version) = (field("name")?, field("version")?);
    let b64 = base64::engine::general_purpose::STANDARD;
    if let Some(obj) = manifest.as_object_mut() {
        obj.insert("_id".into(), format!("{name}@{version}").into());
        obj.insert(
            "dist".into(),
            serde_json::json!({
                "shasum": hex::encode(Sha1::digest(tgz)),
                "integrity": format!("sha512-{}", b64.encode(Sha512::digest(tgz))),
            }),
        );
    }
    let base = name.rsplit('/').next().unwrap_or(&name);
    let doc = serde_json::json!({
        "_id": name,
        "name": name,
        "dist-tags": { "latest": version },
        "versions": { version.clone(): manifest },
        "_attachments": { format!("{base}-{version}.tgz"): {
            "content_type": "application/octet-stream",
            "data": b64.encode(tgz),
            "length": tgz.len(),
        }},
    });
    Ok((name, doc))
}

/// The POM Nexus writes for `maven2.generate-pom`, or for an upload with none.
fn generated_pom(group: &str, artifact: &str, version: &str, packaging: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>{}</groupId>\n  <artifactId>{}</artifactId>\n  <version>{}</version>\n  <packaging>{}</packaging>\n</project>\n",
        esc(group),
        esc(artifact),
        esc(version),
        esc(packaging)
    )
}

/// The Maven files of a `maven2.*` upload, as `(path, bytes)`, the POM last:
/// `mvn deploy`'s order, so the version row is written once its files exist.
/// The coordinate is the form's, or else the uploaded POM's.
fn maven_files(fields: &HashMap<String, Field>) -> Result<Vec<(String, Bytes)>, AppError> {
    let mut assets = Vec::new();
    let mut pom = None;
    for i in 1.. {
        let key = format!("maven2.asset{i}");
        let Some(f) = fields.get(&key) else { break };
        let ext = text(fields, &format!("{key}.extension"))
            .ok_or_else(|| AppError::bad_request(format!("missing '{key}.extension'")))?;
        let classifier = text(fields, &format!("{key}.classifier"));
        if ext == "pom" && classifier.is_none() {
            pom = Some(f.bytes.clone());
        } else {
            assets.push((ext, classifier, f.bytes.clone()));
        }
    }
    if assets.is_empty() && pom.is_none() {
        return Err(AppError::bad_request("missing 'maven2.asset1'"));
    }
    let form = |k: &str| text(fields, &format!("maven2.{k}"));
    let (group, artifact, version) = match (form("groupId"), form("artifactId"), form("version")) {
        (Some(g), Some(a), Some(v)) => (g, a, v),
        _ => {
            let pom = pom.as_deref().ok_or_else(|| {
                AppError::bad_request(
                    "maven2.groupId, artifactId and version, or a POM, are required",
                )
            })?;
            let m = maven::routing::parse_pom(pom)?;
            (m.group_id, m.artifact_id, m.version)
        }
    };
    let dir = format!("{}/{artifact}/{version}", group.replace('.', "/"));
    let mut files: Vec<(String, Bytes)> = assets
        .iter()
        .map(|(ext, classifier, bytes)| {
            let file = match classifier {
                Some(c) => format!("{artifact}-{version}-{c}.{ext}"),
                None => format!("{artifact}-{version}.{ext}"),
            };
            (format!("{dir}/{file}"), bytes.clone())
        })
        .collect();
    let generate = form("generate-pom").is_some_and(|v| v == "true");
    let pom = match pom {
        Some(p) if !generate => p,
        _ => {
            let packaging = form("packaging")
                .or_else(|| assets.first().map(|(ext, _, _)| ext.clone()))
                .unwrap_or_else(|| "jar".into());
            Bytes::from(generated_pom(&group, &artifact, &version, &packaging))
        }
    };
    files.push((format!("{dir}/{artifact}-{version}.pom"), pom));
    Ok(files)
}

/// A native publish's refusal, when it did not succeed.
fn refusal(req: &HttpRequest, resp: impl Responder) -> Option<HttpResponse> {
    let resp = resp.respond_to(req).map_into_boxed_body();
    (!resp.status().is_success()).then_some(resp)
}

/// Upload a component to a hosted Nexus repository.
///
/// The form fields are Nexus's own: `maven2.groupId`, `maven2.artifactId`,
/// `maven2.version`, `maven2.assetN` with `maven2.assetN.extension` and
/// `.classifier`, `maven2.generate-pom`, `maven2.packaging`; `npm.asset`,
/// `pypi.asset`, `nuget.asset` and `rubygems.asset` for the other formats.
#[utoipa::path(post, path = "/service/rest/v1/components", tag = "nexus-compat",
    params(UploadQuery),
    request_body(content_type = "multipart/form-data", description = "Nexus upload form"),
    responses(
        (status = 204, description = "Uploaded"),
        (status = 400, description = "A field the format needs is missing or malformed"),
        (status = 404, description = "No such repository, or one that is not hosted"),
    ),
    security(("bearer_token" = [])))]
#[post("/service/rest/v1/components")]
#[allow(clippy::too_many_arguments)]
pub async fn nexus_upload(
    req: HttpRequest,
    query: web::Query<UploadQuery>,
    upload: Multipart,
    identity: AuthIdentity,
    hosts: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
    map: web::Data<RegistryMap>,
    mode_map: web::Data<RegistryModeMap>,
    notification_svc: web::Data<Option<Arc<NotificationService>>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &hosts, &local, &identity) else {
        return Ok(disabled());
    };
    let Some(route) = n.repository(&query.repository).await else {
        return Ok(not_found("Repository not found"));
    };
    let registry = route.registry;
    let id: &Identity = &identity.0;
    admit_publish(&req, id)?;
    let fields = fields(upload).await?;
    let body = |bytes: Bytes| PublishBody::admitted(&req, id, bytes);
    let outcome = match route.kind {
        RegistryKind::Maven => {
            for (path, bytes) in maven_files(&fields)? {
                let resp = maven::proxy::publish_maven_put(
                    web::Path::from((registry.clone(), path)),
                    identity.clone(),
                    body(bytes),
                    local.clone(),
                    map.clone(),
                    mode_map.clone(),
                    notification_svc.clone(),
                )
                .await?;
                if let Some(refused) = refusal(&req, resp) {
                    return Ok(refused);
                }
            }
            None
        }
        RegistryKind::Npm => {
            let (name, doc) = npm_document(&asset(&fields, "npm.asset")?.bytes)?;
            let raw = serde_json::to_vec(&doc)
                .map_err(|e| AppError::bad_request(format!("npm.asset: {e}")))?;
            let resp = npm::write::publish_npm_publish(
                req.clone(),
                web::Path::from((registry, name)),
                body(Bytes::from(raw)),
                identity.clone(),
                map,
                mode_map,
                local,
                notification_svc,
            )
            .await?;
            refusal(&req, resp)
        }
        RegistryKind::Pypi => {
            let f = asset(&fields, "pypi.asset")?;
            let filename = f
                .filename
                .as_deref()
                .ok_or_else(|| AppError::bad_request("pypi.asset has no filename"))?;
            let (name, version) = pypi::parse_pypi_filename(filename).ok_or_else(|| {
                AppError::bad_request(format!("pypi.asset: '{filename}' is not a distribution"))
            })?;
            let sha2 = hex::encode(Sha256::digest(&f.bytes));
            let parts: [(&str, Option<&str>, &[u8]); 5] = [
                (":action", None, b"file_upload"),
                ("name", None, name.as_bytes()),
                ("version", None, version.as_bytes()),
                ("sha2", None, sha2.as_bytes()),
                ("content", Some(filename), &f.bytes),
            ];
            let multipart = form(&parts)?;
            let resp = pypi::publish::publish_pypi_publish(
                req.clone(),
                web::Path::from(registry),
                multipart,
                identity.clone(),
                local,
                map,
                mode_map,
                notification_svc,
            )
            .await?;
            refusal(&req, resp)
        }
        RegistryKind::Nuget => {
            let f = asset(&fields, "nuget.asset")?;
            let multipart = form(&[("package", Some("package.nupkg"), &f.bytes)])?;
            let resp = nuget::search_publish::publish_nuget_publish(
                req.clone(),
                web::Path::from(registry),
                multipart,
                identity.clone(),
                local,
                map,
                mode_map,
                notification_svc,
            )
            .await?;
            refusal(&req, resp)
        }
        RegistryKind::Rubygems => {
            let f = asset(&fields, "rubygems.asset")?;
            let resp = rubygems::publish::publish_gem_publish(
                req.clone(),
                web::Path::from(registry),
                body(f.bytes.clone()),
                identity.clone(),
                local,
                map,
                mode_map,
                notification_svc,
            )
            .await?;
            refusal(&req, resp)
        }
        _ => {
            return Err(AppError::bad_request(
                "this repository's format takes no REST upload; use its own client",
            ))
        }
    };
    Ok(outcome.unwrap_or_else(|| HttpResponse::NoContent().finish()))
}

/// Delete a component: the version, with every file it holds.
#[utoipa::path(delete, path = "/service/rest/v1/components/{id}", tag = "nexus-compat",
    params(("id" = String, Path, description = "Component id")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 403, description = "The caller may read the component but not delete it"),
        (status = 404, description = "No such component, or not one the caller may read"),
    ),
    security(("bearer_token" = [])))]
#[delete("/service/rest/v1/components/{id}")]
pub async fn nexus_component_delete(
    req: HttpRequest,
    path: web::Path<String>,
    identity: AuthIdentity,
    hosts: web::Data<RegistryHostMap>,
    local: web::Data<Arc<LocalRegistryService>>,
) -> Result<HttpResponse, AppError> {
    let Some(n) = Nexus::new(&req, &hosts, &local, &identity) else {
        return Ok(disabled());
    };
    let Some(id) = NexusId::decode(&path, false) else {
        return Ok(not_found("Component not found"));
    };
    let (Some(route), Some(_)) = (n.repository(&id.repository).await, n.component(&id).await?)
    else {
        return Ok(not_found("Component not found"));
    };
    local
        .delete_version(&route.registry, &id.name, &id.version, &identity.0)
        .await
        .map_err(AppError::from)?;
    Ok(HttpResponse::NoContent().finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(bytes: &str) -> Field {
        Field {
            filename: None,
            bytes: Bytes::from(bytes.to_owned()),
        }
    }

    #[test]
    fn maven_upload_puts_the_pom_last_and_generates_one_when_absent() {
        let fields: HashMap<String, Field> = [
            ("maven2.groupId", "org.acme"),
            ("maven2.artifactId", "x"),
            ("maven2.version", "1.0"),
            ("maven2.asset1", "JAR"),
            ("maven2.asset1.extension", "jar"),
            ("maven2.asset2", "SRC"),
            ("maven2.asset2.extension", "jar"),
            ("maven2.asset2.classifier", "sources"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), field(v)))
        .collect();
        let files = maven_files(&fields).expect("files");
        let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            [
                "org/acme/x/1.0/x-1.0.jar",
                "org/acme/x/1.0/x-1.0-sources.jar",
                "org/acme/x/1.0/x-1.0.pom"
            ]
        );
        let pom = String::from_utf8_lossy(&files[2].1);
        assert!(pom.contains("<packaging>jar</packaging>"), "{pom}");
        assert!(pom.contains("<groupId>org.acme</groupId>"), "{pom}");
    }

    #[test]
    fn maven_upload_needs_the_coordinate() {
        let fields: HashMap<String, Field> = [("maven2.asset1", "JAR")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), field(v)))
            .collect();
        assert!(maven_files(&fields).is_err());
    }

    #[test]
    fn maven_upload_reads_the_coordinate_from_its_pom() {
        let pom = "<project><groupId>org.acme</groupId><artifactId>y</artifactId><version>2.0</version></project>";
        let fields: HashMap<String, Field> = [
            ("maven2.asset1", pom),
            ("maven2.asset1.extension", "pom"),
            ("maven2.asset2", "JAR"),
            ("maven2.asset2.extension", "jar"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), field(v)))
        .collect();
        let files = maven_files(&fields).expect("files");
        assert_eq!(files[0].0, "org/acme/y/2.0/y-2.0.jar");
        assert_eq!(
            (files[1].0.as_str(), &files[1].1[..]),
            ("org/acme/y/2.0/y-2.0.pom", pom.as_bytes())
        );
    }

    #[test]
    fn generated_pom_escapes_the_coordinate() {
        assert!(generated_pom("a<b", "x", "1", "jar").contains("a&lt;b"));
    }
}
