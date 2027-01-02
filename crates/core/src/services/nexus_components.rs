//! A published version as a Nexus component (RFC 0059 §4.3): its group,
//! name and version the way Nexus spells them for the format, and its files
//! as assets at the path Nexus gives them under `/repository/<name>/`. Every
//! such path is one [`super::nexus_layout`] routes back to the native file.

use chrono::{DateTime, Utc};

use crate::entities::{PublishedPackage, RegistryKind};
use crate::services::package_group::group_of;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexusComponent {
    pub group: Option<String>,
    pub name: String,
    pub version: String,
    pub assets: Vec<NexusAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NexusAsset {
    /// Relative to `/repository/<name>/`.
    pub path: String,
    /// `None` where the version row does not record this file's digest.
    pub sha256: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub content_type: &'static str,
    pub last_modified: DateTime<Utc>,
    pub uploader: Option<String>,
}

fn meta<'a>(p: &'a PublishedPackage, key: &str) -> Option<&'a str> {
    p.index_metadata.get(key).and_then(|v| v.as_str())
}

fn content_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    [
        (".pom", "application/xml"),
        (".jar", "application/java-archive"),
        (".war", "application/java-archive"),
        (".tgz", "application/x-tgz"),
        (".tar.gz", "application/x-gzip"),
        (".tar.bz2", "application/x-bzip2"),
        (".whl", "application/zip"),
        (".zip", "application/zip"),
        (".nupkg", "application/zip"),
        (".gem", "application/x-tar"),
    ]
    .into_iter()
    .find_map(|(ext, ct)| lower.ends_with(ext).then_some(ct))
    .unwrap_or("application/octet-stream")
}

impl NexusAsset {
    fn new(p: &PublishedPackage, path: String, sha256: Option<String>, size: Option<u64>) -> Self {
        Self {
            content_type: content_type(&path),
            path,
            sha256,
            sha1: None,
            size,
            last_modified: p.published_at,
            uploader: p.published_by.clone(),
        }
    }

    /// The row's own `checksum`: the SHA-256 of its primary file.
    fn primary(p: &PublishedPackage, path: String) -> Self {
        Self::new(p, path, Some(p.checksum.clone()), None)
    }
}

/// The Maven file of `packaging`, beside the POM.
fn maven_extension(packaging: &str) -> Option<&'static str> {
    match packaging {
        "pom" => None,
        "war" => Some("war"),
        "ear" => Some("ear"),
        "aar" => Some("aar"),
        _ => Some("jar"),
    }
}

/// `p` as Nexus would list it, or `None` for a row that is not a component
/// there (a NuGet symbols row) or a kind with no published rows.
pub fn component_of(kind: RegistryKind, p: &PublishedPackage) -> Option<NexusComponent> {
    // Nexus 3.99 gives an unscoped npm package the empty group, not none.
    let group = match (kind, group_of(kind, &p.name)) {
        (RegistryKind::Npm, None) => Some(String::new()),
        (_, g) => g.map(str::to_owned),
    };
    let (name, assets) = match kind {
        RegistryKind::Maven => {
            let (g, a) = p.name.split_once(':')?;
            let dir = format!("{}/{a}/{}", g.replace('.', "/"), p.version);
            let mut assets = vec![NexusAsset::primary(
                p,
                format!("{dir}/{a}-{}.pom", p.version),
            )];
            if let Some(ext) = maven_extension(meta(p, "packaging").unwrap_or("jar")) {
                // shortcut: a Maven row records only its POM, so the packaged file is listed
                // without a digest or size; record them at deploy when a client needs them.
                assets.push(NexusAsset::new(
                    p,
                    format!("{dir}/{a}-{}.{ext}", p.version),
                    None,
                    None,
                ));
            }
            (a.to_owned(), assets)
        }
        RegistryKind::Npm => {
            let base = p.name.rsplit('/').next().unwrap_or(&p.name);
            let path = format!("{}/-/{base}-{}.tgz", p.name, p.version);
            let mut asset = NexusAsset::primary(p, path);
            asset.sha1 = p
                .index_metadata
                .pointer("/dist/shasum")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            (base.to_owned(), vec![asset])
        }
        RegistryKind::Pypi => {
            let dir = format!("packages/{}/{}", p.name, p.version);
            let primary = meta(p, "filename")
                .map_or_else(|| format!("{}-{}.tar.gz", p.name, p.version), str::to_owned);
            let mut assets = vec![NexusAsset::primary(p, format!("{dir}/{primary}"))];
            let files = p.index_metadata.get("files").and_then(|f| f.as_array());
            for f in files.into_iter().flatten() {
                let Some(file) = f.get("filename").and_then(|v| v.as_str()) else {
                    continue;
                };
                let sha = f.get("sha256").and_then(|v| v.as_str()).map(str::to_owned);
                let size = f.get("size").and_then(serde_json::Value::as_u64);
                assets.push(NexusAsset::new(p, format!("{dir}/{file}"), sha, size));
            }
            (p.name.clone(), assets)
        }
        RegistryKind::Nuget => {
            if p.name.contains('/') {
                return None;
            }
            let id = meta(p, "id").unwrap_or(&p.name).to_owned();
            let path = format!(
                "nuget/v3/flat/{}/{}/{}.{}.nupkg",
                p.name, p.version, p.name, p.version
            );
            (id, vec![NexusAsset::primary(p, path)])
        }
        RegistryKind::Rubygems => {
            let path = format!("gems/{}-{}.gem", p.name, p.version);
            (p.name.clone(), vec![NexusAsset::primary(p, path)])
        }
        RegistryKind::Goproxy => {
            let path = format!("{}/@v/{}.zip", p.name, p.version);
            (p.name.clone(), vec![NexusAsset::primary(p, path)])
        }
        RegistryKind::Conda => {
            let path = format!("{}/{}", meta(p, "subdir")?, meta(p, "filename")?);
            (p.name.clone(), vec![NexusAsset::primary(p, path)])
        }
        RegistryKind::Cargo => {
            let path = format!("{}/{}/download", p.name, p.version);
            (p.name.clone(), vec![NexusAsset::primary(p, path)])
        }
        RegistryKind::Composer => {
            let (_, package) = p.name.split_once('/')?;
            let mut asset = NexusAsset::primary(p, format!("dist/{}/{}", p.name, p.version));
            asset.sha1 = meta(p, "_batlehub_dist_sha1").map(str::to_owned);
            asset.content_type = "application/zip";
            (package.to_owned(), vec![asset])
        }
        _ => return None,
    };
    Some(NexusComponent {
        group,
        name,
        version: p.version.clone(),
        assets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::nexus_layout::nexus_layout;

    fn row(name: &str, version: &str, meta: serde_json::Value) -> PublishedPackage {
        PublishedPackage {
            registry: "r".into(),
            name: name.into(),
            version: version.into(),
            checksum: "ab".repeat(32),
            index_metadata: meta,
            yanked: false,
            yank_reason: None,
            deprecated: false,
            deprecation_message: None,
            unlisted: false,
            published_at: Utc::now(),
            published_by: None,
            signature_bytes: None,
            signature_type: None,
            visibility: crate::entities::Visibility::Public,
            retention_keep: false,
        }
    }

    fn paths(kind: RegistryKind, p: &PublishedPackage) -> Vec<String> {
        component_of(kind, p)
            .expect("a component")
            .assets
            .into_iter()
            .map(|a| a.path)
            .collect()
    }

    #[test]
    fn maven_lists_the_pom_and_the_packaged_file() {
        let p = row(
            "org.acme:lib",
            "1.0",
            serde_json::json!({"packaging": "jar"}),
        );
        let c = component_of(RegistryKind::Maven, &p).expect("component");
        assert_eq!(
            (c.group.as_deref(), c.name.as_str()),
            (Some("org.acme"), "lib")
        );
        assert_eq!(
            paths(RegistryKind::Maven, &p),
            [
                "org/acme/lib/1.0/lib-1.0.pom",
                "org/acme/lib/1.0/lib-1.0.jar"
            ]
        );
        assert_eq!(c.assets[0].sha256.as_deref(), Some(p.checksum.as_str()));
        assert_eq!(c.assets[1].sha256, None);
        let pom = row(
            "org.acme:bom",
            "1.0",
            serde_json::json!({"packaging": "pom"}),
        );
        assert_eq!(
            paths(RegistryKind::Maven, &pom),
            ["org/acme/bom/1.0/bom-1.0.pom"]
        );
    }

    #[test]
    fn an_unscoped_npm_package_has_the_empty_group_and_its_shasum() {
        let p = row(
            "left-pad",
            "1.3.0",
            serde_json::json!({"dist": {"shasum": "abc123"}}),
        );
        let c = component_of(RegistryKind::Npm, &p).expect("component");
        assert_eq!(c.group.as_deref(), Some(""));
        assert_eq!(c.assets[0].sha1.as_deref(), Some("abc123"));
    }

    #[test]
    fn npm_splits_the_scope_into_the_group() {
        let p = row("@acme/util", "1.2.0", serde_json::json!({}));
        let c = component_of(RegistryKind::Npm, &p).expect("component");
        assert_eq!(
            (c.group.as_deref(), c.name.as_str()),
            (Some("acme"), "util")
        );
        assert_eq!(
            paths(RegistryKind::Npm, &p),
            ["@acme/util/-/util-1.2.0.tgz"]
        );
    }

    #[test]
    fn pypi_lists_every_file_of_the_version() {
        let p = row(
            "acme",
            "1.0",
            serde_json::json!({"filename": "acme-1.0.tar.gz", "files": [
                {"filename": "acme-1.0-py3-none-any.whl", "sha256": "cd", "size": 7}
            ]}),
        );
        let c = component_of(RegistryKind::Pypi, &p).expect("component");
        assert_eq!(
            paths(RegistryKind::Pypi, &p),
            [
                "packages/acme/1.0/acme-1.0.tar.gz",
                "packages/acme/1.0/acme-1.0-py3-none-any.whl"
            ]
        );
        assert_eq!(
            (c.assets[1].sha256.as_deref(), c.assets[1].size),
            (Some("cd"), Some(7))
        );
    }

    #[test]
    fn a_nuget_symbols_row_is_not_a_component() {
        let p = row("acme/snupkg", "1.0.0", serde_json::json!({}));
        assert_eq!(component_of(RegistryKind::Nuget, &p), None);
        let p = row("acme", "1.0.0", serde_json::json!({"id": "Acme"}));
        assert_eq!(
            component_of(RegistryKind::Nuget, &p).map(|c| c.name),
            Some("Acme".into())
        );
    }

    #[test]
    fn composer_carries_the_sha1_composer_checks() {
        let p = row(
            "acme/lib",
            "1.0.0",
            serde_json::json!({"_batlehub_dist_sha1": "ef"}),
        );
        let c = component_of(RegistryKind::Composer, &p).expect("component");
        assert_eq!((c.group.as_deref(), c.name.as_str()), (Some("acme"), "lib"));
        assert_eq!(c.assets[0].sha1.as_deref(), Some("ef"));
    }

    #[test]
    fn every_asset_path_routes_back_to_a_native_path() {
        let rows = [
            (
                RegistryKind::Maven,
                row("org.acme:lib", "1.0", serde_json::json!({})),
            ),
            (
                RegistryKind::Npm,
                row("@acme/util", "1.0.0", serde_json::json!({})),
            ),
            (
                RegistryKind::Pypi,
                row("acme", "1.0", serde_json::json!({})),
            ),
            (
                RegistryKind::Nuget,
                row("acme", "1.0.0", serde_json::json!({})),
            ),
            (
                RegistryKind::Rubygems,
                row("acme", "1.0.0", serde_json::json!({})),
            ),
            (
                RegistryKind::Goproxy,
                row("example.com/m", "v1.0.0", serde_json::json!({})),
            ),
            (
                RegistryKind::Conda,
                row(
                    "acme",
                    "1.0-0",
                    serde_json::json!({"subdir": "noarch", "filename": "acme-1.0-0.conda"}),
                ),
            ),
            (
                RegistryKind::Cargo,
                row("acme", "1.0.0", serde_json::json!({})),
            ),
            (
                RegistryKind::Composer,
                row("acme/lib", "1.0.0", serde_json::json!({})),
            ),
        ];
        for (kind, p) in rows {
            let layout = nexus_layout(kind).expect("a layout");
            for path in paths(kind, &p) {
                assert!(layout.native_path(&path).is_some(), "{kind:?} {path}");
            }
        }
    }

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(content_type("a/b-1.0.JAR"), "application/java-archive");
        assert_eq!(content_type("x-1.0.tar.gz"), "application/x-gzip");
        assert_eq!(content_type("x/1.0/download"), "application/octet-stream");
    }
}
