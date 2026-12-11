//! The pack walk shared by publish (`.tar.zst`) and import (forge `.tar.gz`).
//!
//! Nothing is extracted: entries are read into an in-memory tree keyed by
//! their normalised path, with every RFC 0055 §4.4 entry rule applied as each
//! one arrives, and bytes and entries counted while reading so a bomb stops
//! at the cap. The `tar` crate resolves pax and GNU long names itself
//! (`Entry::path_bytes`); a pax global header is skipped.
//!
//! Two paths equal case-insensitively are refused on publish as well as on
//! import: a client unpacking on macOS or Windows would otherwise keep one of
//! them, last wins, the same hazard as a duplicate.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read};
use std::rc::Rc;

use batlehub_core::ports::{
    PackArchiver, PackCaps, PackError, PackMeta, RepackedPack, IMPORT_CAPS, PACK_README_MAX_BYTES,
    PACK_YAML_MAX_BYTES, PUBLISH_CAPS,
};

/// Fixed so the same tree always compresses to the same bytes.
const ZSTD_LEVEL: i32 = 19;
/// 16 MiB: a frame asking for a larger window would make the decoder
/// allocate it before a byte is counted. zstd's levels up to 19 stay below.
const ZSTD_WINDOW_LOG_MAX: u32 = 24;

#[derive(Debug, Default, Clone, Copy)]
pub struct CaffeinePackArchiver;

impl PackArchiver for CaffeinePackArchiver {
    fn validate(&self, archive: &[u8], name: &str, version: &str) -> Result<PackMeta, PackError> {
        check_compressed(archive, &PUBLISH_CAPS)?;
        let mut decoder = zstd::stream::read::Decoder::new(archive).map_err(not_zstd)?;
        decoder
            .window_log_max(ZSTD_WINDOW_LOG_MAX)
            .map_err(not_zstd)?;
        let tree = walk(
            decoder,
            &PUBLISH_CAPS,
            &PUBLISH_CAPS,
            |path| Ok(Some(path.to_owned())),
            |path| match path {
                "pack.yaml" => Some(PACK_YAML_MAX_BYTES + 1),
                "README.md" => Some(PACK_README_MAX_BYTES as u64),
                _ => None,
            },
        )
        .map_err(|e| match e {
            PackError::BadArchive(m) => {
                PackError::BadArchive(format!("not a zstd-compressed tar: {m}"))
            }
            e => e,
        })?;
        let meta = pack_meta(&tree, None)?;
        if meta.name != name {
            return Err(PackError::NameMismatch {
                found: meta.name,
                expected: name.to_owned(),
                subdir: None,
            });
        }
        if meta.version != version {
            return Err(PackError::VersionMismatch {
                found: meta.version,
                expected: version.to_owned(),
            });
        }
        meta.refuse_non_hub()?;
        Ok(meta)
    }

    fn repack(
        &self,
        source_tar_gz: &[u8],
        subdir: Option<&str>,
        name: &str,
    ) -> Result<RepackedPack, PackError> {
        check_compressed(source_tar_gz, &IMPORT_CAPS)?;
        let subdir = subdir
            .map(normalise_subdir)
            .transpose()?
            .filter(|s| !s.is_empty());
        let mut top: Option<String> = None;
        let tree = walk(
            flate2::read::GzDecoder::new(source_tar_gz),
            &IMPORT_CAPS,
            &PUBLISH_CAPS,
            |path| relocate(path, &mut top, subdir.as_deref()),
            |_| Some(u64::MAX),
        )?;
        let meta = pack_meta(&tree, subdir.as_deref())?;
        if meta.name != name {
            return Err(PackError::NameMismatch {
                found: meta.name,
                expected: name.to_owned(),
                subdir,
            });
        }
        meta.refuse_non_hub()?;
        Ok(RepackedPack {
            archive: pack(&tree)?,
            meta,
        })
    }
}

#[derive(Debug)]
pub(super) enum Node {
    Dir,
    /// `data` is `None` for a file read past without keeping it.
    File {
        exec: bool,
        data: Option<Vec<u8>>,
    },
}

/// Normalised relative path → node, in the sorted order the repack writes.
pub(super) type Tree = BTreeMap<String, Node>;

fn check_compressed(bytes: &[u8], caps: &PackCaps) -> Result<(), PackError> {
    if bytes.len() as u64 > caps.compressed_bytes {
        return Err(PackError::TooLarge(format!(
            "the archive is above {} bytes",
            caps.compressed_bytes
        )));
    }
    Ok(())
}

fn not_zstd(e: io::Error) -> PackError {
    PackError::BadArchive(format!("not a zstd-compressed tar: {e}"))
}

/// A reader that fails once more than `left` bytes went through it, and says
/// so in `tripped` — the `tar` crate rewraps I/O errors, so the flag, not the
/// error, is what tells a cap from a corrupt stream.
struct Capped<R> {
    inner: R,
    left: u64,
    tripped: Rc<Cell<bool>>,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        match self.left.checked_sub(n as u64) {
            Some(left) => {
                self.left = left;
                Ok(n)
            }
            None => {
                self.tripped.set(true);
                Err(io::Error::other("decompressed size cap"))
            }
        }
    }
}

/// Walk a tar stream. `relocate` maps a normalised path to its place in the
/// pack, `None` to skip it unread; `keep` says how many bytes of a file's
/// content to keep, `None` to read past it. `stream` caps everything read,
/// `kept` what lands in the tree.
pub(super) fn walk(
    reader: impl Read,
    stream: &PackCaps,
    kept: &PackCaps,
    mut relocate: impl FnMut(&str) -> Result<Option<String>, PackError>,
    keep: impl Fn(&str) -> Option<u64>,
) -> Result<Tree, PackError> {
    let tripped = Rc::new(Cell::new(false));
    let too_large = || {
        PackError::TooLarge(format!(
            "the archive unpacks to more than {} bytes",
            stream.unpacked_bytes
        ))
    };
    let bad = |what: &str, e: io::Error| {
        if tripped.get() {
            too_large()
        } else {
            PackError::BadArchive(format!("{what}: {e}"))
        }
    };
    let mut archive = tar::Archive::new(Capped {
        inner: reader,
        left: stream.unpacked_bytes,
        tripped: Rc::clone(&tripped),
    });
    let entries = archive.entries().map_err(|e| bad("not a tar", e))?;
    let mut tree = Tree::new();
    let mut folded: HashMap<String, String> = HashMap::new();
    let mut seen = 0usize;
    let mut kept_bytes = 0u64;
    for entry in entries {
        let mut entry = entry.map_err(|e| bad("tar entry", e))?;
        seen += 1;
        if seen > stream.entries {
            return Err(PackError::TooLarge(format!(
                "the archive has more than {} entries",
                stream.entries
            )));
        }
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let raw = entry.path_bytes();
        let path = std::str::from_utf8(&raw)
            .map_err(|_| PackError::BadPack("an entry path is not UTF-8".to_owned()))?;
        let Some(path) = normalise(path)? else {
            continue;
        };
        let Some(path) = relocate(&path)? else {
            continue;
        };
        let node = if kind.is_dir() {
            Node::Dir
        } else if kind.is_file() {
            let exec = entry.header().mode().is_ok_and(|m| m & 0o111 != 0);
            let data = match keep(&path) {
                Some(limit) => {
                    let mut buf = Vec::new();
                    let room = kept.unpacked_bytes.saturating_sub(kept_bytes);
                    Read::take(&mut entry, limit.min(room.saturating_add(1)))
                        .read_to_end(&mut buf)
                        .map_err(|e| bad(&path, e))?;
                    kept_bytes = kept_bytes.saturating_add(buf.len() as u64);
                    if kept_bytes > kept.unpacked_bytes {
                        return Err(PackError::TooLarge(format!(
                            "the pack unpacks to more than {} bytes",
                            kept.unpacked_bytes
                        )));
                    }
                    Some(buf)
                }
                None => None,
            };
            Node::File { exec, data }
        } else {
            return Err(PackError::BadPack(format!(
                "{path}: a {kind:?} entry; only regular files and directories are allowed"
            )));
        };
        insert(&mut tree, &mut folded, path, node)?;
        if tree.len() > kept.entries {
            return Err(PackError::TooLarge(format!(
                "the pack has more than {} entries",
                kept.entries
            )));
        }
    }
    Ok(tree)
}

/// `./a//b/` → `a/b`; `None` for the root itself. An absolute path, a `..`
/// segment or a backslash (a separator to a Windows client) is refused.
fn normalise(path: &str) -> Result<Option<String>, PackError> {
    if path.starts_with('/') || path.contains('\\') {
        return Err(PackError::BadPack(format!(
            "{path}: absolute paths and backslashes are not allowed"
        )));
    }
    let mut parts = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(PackError::BadPack(format!(
                    "{path}: a '..' segment is not allowed"
                )))
            }
            s => parts.push(s),
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

fn normalise_subdir(subdir: &str) -> Result<String, PackError> {
    Ok(normalise(subdir)?.unwrap_or_default())
}

/// Drop the forge's single top folder (`owner-repo-sha/`), then keep only
/// what is under `subdir`, relative to it.
fn relocate(
    path: &str,
    top: &mut Option<String>,
    subdir: Option<&str>,
) -> Result<Option<String>, PackError> {
    let (head, rest) = match path.split_once('/') {
        Some((h, r)) => (h, Some(r)),
        None => (path, None),
    };
    match top {
        Some(t) if t != head => {
            return Err(PackError::BadArchive(
                "the source tarball has more than one top folder".to_owned(),
            ))
        }
        Some(_) => {}
        None => *top = Some(head.to_owned()),
    }
    let Some(rest) = rest else {
        return Ok(None);
    };
    Ok(match subdir {
        None => Some(rest.to_owned()),
        Some(dir) => rest
            .strip_prefix(dir)
            .and_then(|r| r.strip_prefix('/'))
            .map(str::to_owned),
    })
}

fn insert(
    tree: &mut Tree,
    folded: &mut HashMap<String, String>,
    path: String,
    node: Node,
) -> Result<(), PackError> {
    if tree.contains_key(&path) {
        return Err(PackError::BadPack(format!("{path}: duplicate path")));
    }
    if let Some(other) = folded.insert(path.to_lowercase(), path.clone()) {
        return Err(PackError::BadPack(format!(
            "{other} and {path} differ only by case"
        )));
    }
    // A file must not also be a directory: `a` then `a/b`, or the reverse.
    let mut prefix = path.as_str();
    while let Some((parent, _)) = prefix.rsplit_once('/') {
        if matches!(tree.get(parent), Some(Node::File { .. })) {
            return Err(PackError::BadPack(format!(
                "{path}: under the file {parent}"
            )));
        }
        prefix = parent;
    }
    if matches!(node, Node::File { .. }) {
        let below = format!("{path}/");
        if tree
            .range(below.clone()..)
            .next()
            .is_some_and(|(k, _)| k.starts_with(&below))
        {
            return Err(PackError::BadPack(format!(
                "{path}: a file and a directory"
            )));
        }
    }
    tree.insert(path, node);
    Ok(())
}

/// The §4.4 content rules: a root `pack.yaml` within its cap that parses, and
/// a `pipelines/` folder holding at least one `.yaml`/`.yml`.
fn pack_meta(tree: &Tree, subdir: Option<&str>) -> Result<PackMeta, PackError> {
    let at_root = match subdir {
        Some(dir) => format!(" of {dir}"),
        None => String::new(),
    };
    let Some(Node::File {
        data: Some(yaml), ..
    }) = tree.get("pack.yaml")
    else {
        return Err(PackError::BadPack(format!(
            "no pack.yaml at the root{at_root}"
        )));
    };
    if yaml.len() as u64 > PACK_YAML_MAX_BYTES {
        return Err(PackError::BadPack(format!(
            "pack.yaml is above {PACK_YAML_MAX_BYTES} bytes"
        )));
    }
    let has_pipeline = tree.iter().any(|(path, node)| {
        matches!(node, Node::File { .. })
            && path
                .strip_prefix("pipelines/")
                .is_some_and(|f| !f.contains('/') && (f.ends_with(".yaml") || f.ends_with(".yml")))
    });
    if !has_pipeline {
        return Err(PackError::BadPack(format!(
            "no pipelines/ folder with a .yaml or .yml pipeline{at_root}"
        )));
    }
    let readme = match tree.get("README.md") {
        Some(Node::File { data: Some(d), .. }) => {
            let mut text = String::from_utf8_lossy(d).into_owned();
            let mut cut = text.len().min(PACK_README_MAX_BYTES);
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            Some(text)
        }
        _ => None,
    };
    PackMeta::parse(yaml, readme)
}

/// The deterministic `.tar.zst`: sorted paths, every ancestor directory
/// written before its children, mtime and owner 0, mode 0755 for directories
/// and executable files (git keeps the bit; a pack may run a script) and 0644
/// for the rest, one fixed zstd level.
fn pack(tree: &Tree) -> Result<Vec<u8>, PackError> {
    let mut dirs: BTreeMap<String, Option<&Node>> = BTreeMap::new();
    for path in tree.keys() {
        let mut prefix = path.as_str();
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            dirs.entry(parent.to_owned()).or_insert(None);
            prefix = parent;
        }
    }
    for (path, node) in tree {
        dirs.insert(path.clone(), Some(node));
    }
    let io_err = |e: io::Error| PackError::BadArchive(format!("repacking: {e}"));
    let mut builder = tar::Builder::new(Vec::new());
    for (path, node) in &dirs {
        let mut header = tar::Header::new_gnu();
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        let data: &[u8] = match node {
            None | Some(Node::Dir) => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o755);
                &[]
            }
            Some(Node::File { exec, data }) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_mode(if *exec { 0o755 } else { 0o644 });
                data.as_deref().unwrap_or_default()
            }
        };
        header.set_size(data.len() as u64);
        builder
            .append_data(&mut header, path, data)
            .map_err(io_err)?;
    }
    let tar = builder.into_inner().map_err(io_err)?;
    zstd::stream::encode_all(tar.as_slice(), ZSTD_LEVEL).map_err(io_err)
}
