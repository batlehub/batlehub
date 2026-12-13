//! `batlehub-cli git`: fill a forge registry's git mirrors ahead of time, and
//! carry them across an air gap (RFC 0056 §4.4, §5.5).

use std::collections::BTreeMap;
use std::io::{Read, Seek, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::Deserialize;

use crate::api::BatleHubClient;
use crate::exit::{CliError, ExitCode};

#[derive(Subcommand)]
pub enum GitCommand {
    /// Fill a registry's git mirrors now, ahead of the first clone [admin]
    Warm {
        /// The forge registry with `[git]` enabled
        registry: String,
        /// Only these repositories (`owner/repo`); default: every exact
        /// `[git] repos` entry
        repos: Vec<String>,
    },
    /// Build a signed bundle of a registry's git mirrors, for `bundle import`
    /// on the disconnected side [admin]
    Export {
        /// The forge registry with `[git]` enabled
        registry: String,
        /// The ed25519 signing key: 32 bytes, hex, in a file
        #[arg(long)]
        sign_key: PathBuf,
        /// Where to write the bundle
        #[arg(short, long, default_value = "git.bhub")]
        output: PathBuf,
    },
}

pub async fn run(cmd: GitCommand, client: &BatleHubClient, json: bool) -> Result<()> {
    match cmd {
        GitCommand::Warm { registry, repos } => warm(client, &registry, repos, json).await,
        GitCommand::Export {
            registry,
            sign_key,
            output,
        } => export(client, &registry, &sign_key, &output, json).await,
    }
}

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct WarmItem {
    pub repo: String,
    pub result: String,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub detail: Option<String>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct WarmJob {
    pub id: String,
    pub registry: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    pub items: Vec<WarmItem>,
}

/// `4.9 MB`: decimal, one decimal place.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    #[expect(clippy::cast_precision_loss, reason = "a size for display")]
    let mut v = bytes as f64;
    if v < 1000.0 {
        return format!("{bytes} B");
    }
    let mut unit = "B";
    for u in UNITS {
        if v < 1000.0 {
            break;
        }
        v /= 1000.0;
        unit = u;
    }
    format!("{v:.1} {unit}")
}

fn is_failure(result: &str) -> bool {
    matches!(result, "failed" | "too_large")
}

async fn warm(
    client: &BatleHubClient,
    registry: &str,
    repos: Vec<String>,
    json: bool,
) -> Result<()> {
    let path = format!("/api/v1/admin/registries/{registry}/git/warm");
    let mut job: WarmJob = client
        .post(&path, &serde_json::json!({ "repos": repos }))
        .await?;
    if job.items.is_empty() {
        if json {
            crate::render::data(&job)?;
        } else {
            println!("nothing to warm");
        }
        return Ok(());
    }
    if !json {
        let globs = job.items.iter().filter(|i| i.repo.contains('*')).count();
        let named = job.items.len().saturating_sub(globs);
        println!(
            "warming '{registry}': {named} {}, {globs} glob{} (job {})",
            if named == 1 {
                "repository"
            } else {
                "repositories"
            },
            if globs == 1 { "" } else { "s" },
            job.id
        );
    }
    while job.finished_at.is_none() {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        job = client.get(&format!("{path}/{}", job.id)).await?;
    }
    let failed = job.items.iter().filter(|i| is_failure(&i.result)).count();
    if json {
        crate::render::data(&job)?;
    } else {
        let width = job.items.iter().map(|i| i.repo.len()).max().unwrap_or(0);
        for i in &job.items {
            let extra = match (&i.bytes, &i.detail) {
                (_, Some(d)) => d.clone(),
                (Some(b), None) if i.result == "updated" => size(*b),
                _ => String::new(),
            };
            println!(
                "  {:width$}    {:9} {extra}",
                i.repo,
                i.result,
                width = width
            );
        }
        let count = |r: &str| job.items.iter().filter(|i| i.result == r).count();
        println!(
            "done: {} updated, {} fresh, {failed} failed, {} skipped",
            count("updated"),
            count("fresh"),
            count("skipped")
        );
    }
    if failed > 0 {
        return Err(CliError::quiet(ExitCode::Failure).into());
    }
    Ok(())
}

/// The export stream, checked and signed: every `blobs/<sha256>` member is
/// spooled with its digest verified, the manifest is the last member and
/// names only blobs that came, and the result is rewritten as a signed bundle.
async fn export(
    client: &BatleHubClient,
    registry: &str,
    sign_key: &std::path::Path,
    out: &std::path::Path,
    json: bool,
) -> Result<()> {
    use batlehub_core::services::bundle::write_bundle;
    use ed25519_dalek::Signer;

    let signing = crate::cli::mise::read_signing_key(sign_key)?;
    let (spool, _, _) = client
        .spool(&format!("/api/v1/admin/registries/{registry}/git/export"))
        .await?;
    let (manifest, mut blobs) = read_export(spool)?;
    manifest
        .validate()
        .map_err(|e| anyhow::anyhow!("the server sent an invalid manifest: {e}"))?;
    if manifest.entries.is_empty() {
        println!("nothing to export: '{registry}' holds no git mirror");
        return Ok(());
    }
    let manifest_bytes = manifest.to_signed_bytes()?;
    let signature = signing.sign(&manifest_bytes).to_bytes();
    let path = out.to_path_buf();
    let (manifest, written) = tokio::task::spawn_blocking(move || -> Result<_> {
        let file =
            std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
        let mut unreadable: Option<std::io::Error> = None;
        let written = write_bundle(
            std::io::BufWriter::new(file),
            &manifest,
            &signature,
            |digest| {
                let f = blobs.get_mut(digest)?;
                let mut bytes = Vec::new();
                match f.rewind().and_then(|()| f.read_to_end(&mut bytes)) {
                    Ok(_) => Some(bytes),
                    Err(e) => {
                        unreadable.get_or_insert(e);
                        None
                    }
                }
            },
        )?;
        if let Some(e) = unreadable {
            anyhow::bail!("reading a spooled object back for {}: {e}", path.display());
        }
        Ok((manifest, written))
    })
    .await??;
    let repos: std::collections::BTreeSet<&str> = manifest
        .entries
        .iter()
        .filter_map(|e| e.package_name.as_deref())
        .collect();
    let public_key = hex::encode(signing.verifying_key().to_bytes());
    if json {
        crate::render::data(&serde_json::json!({
            "path": out,
            "bundle_id": manifest.bundle_id,
            "repositories": repos.len(),
            "objects": written,
            "signer_key": public_key,
        }))?;
    } else {
        println!(
            "{}: {} repositories, {written} objects, bundle {}",
            out.display(),
            repos.len(),
            manifest.bundle_id
        );
        println!("public key (air_gap.bundle_trusted_keys): {public_key}");
    }
    Ok(())
}

type Spools = BTreeMap<String, std::fs::File>;

/// The unsigned export tar: `blobs/<sha256>` members, then `manifest.json`.
fn read_export(
    input: impl Read,
) -> Result<(batlehub_core::services::bundle::BundleManifest, Spools)> {
    use sha2::{Digest, Sha256};
    let mut archive = tar::Archive::new(input);
    let mut blobs = Spools::new();
    let mut manifest = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = entry.path()?.to_string_lossy().into_owned();
        if manifest.is_some() {
            anyhow::bail!("the export has a member after its manifest: {name}");
        }
        if name == "manifest.json" {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            manifest = Some(serde_json::from_slice(&bytes).context("the export's manifest")?);
            continue;
        }
        let Some(digest) = name.strip_prefix("blobs/") else {
            anyhow::bail!("the export has an unexpected member: {name}");
        };
        let mut spool = tempfile::tempfile()?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = entry.read(&mut buf)?;
            let Some(chunk) = buf.get(..n).filter(|c| !c.is_empty()) else {
                break;
            };
            hasher.update(chunk);
            spool.write_all(chunk)?;
        }
        if hex::encode(hasher.finalize()) != digest {
            anyhow::bail!("the export's blob {digest} does not match its digest");
        }
        blobs.insert(digest.to_owned(), spool);
    }
    let manifest: batlehub_core::services::bundle::BundleManifest =
        manifest.ok_or_else(|| anyhow::anyhow!("the export ended without its manifest"))?;
    if let Some(e) = manifest
        .entries
        .iter()
        .find(|e| !blobs.contains_key(&e.digest))
    {
        anyhow::bail!("the export's manifest names {} without its blob", e.key);
    }
    Ok((manifest, blobs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_as_the_mock_does() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(4_900_000), "4.9 MB");
        assert_eq!(size(15_800_000_000), "15.8 GB");
    }

    fn tar_of(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, data) in members {
            let mut h = tar::Header::new_ustar();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, name, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    fn manifest(digest: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "bundle_version": 2,
            "bundle_id": "git-gh",
            "created_at": "2026-12-12T00:00:00Z",
            "entries": [{
                "registry": "gh", "package_name": "o/r", "version": "",
                "key": "git/gh/o/r/-/refs/1.json", "digest": digest, "size": 3,
                "kind": "git-mirror"
            }]
        }))
        .unwrap()
    }

    #[test]
    fn an_export_reads_back_and_a_lying_blob_is_refused() {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(b"one"));
        let blob = format!("blobs/{digest}");
        let good = tar_of(&[(&blob, b"one"), ("manifest.json", &manifest(&digest))]);
        let (m, blobs) = read_export(good.as_slice()).unwrap();
        assert_eq!(m.entries.len(), 1);
        assert!(blobs.contains_key(&digest));

        let lying = tar_of(&[(&blob, b"two"), ("manifest.json", &manifest(&digest))]);
        assert!(read_export(lying.as_slice()).is_err());
        let missing = tar_of(&[("manifest.json", &manifest(&digest))]);
        assert!(read_export(missing.as_slice()).is_err());
        let after = tar_of(&[("manifest.json", &manifest(&digest)), (&blob, b"one")]);
        assert!(read_export(after.as_slice()).is_err());
    }
}
