//! The new trees of a hosted commit (RFC 0058 §5.6 P4, §14 q45): the
//! parent's root tree and the commit's operations in, the trees to insert and
//! the new root id out. Only the directories an operation touches are read,
//! one at a time through the store, and each is checked against its id, so a
//! missing or damaged tree row fails the commit instead of dropping files.

use std::collections::BTreeMap;

use crate::error::CoreError;
use crate::ports::{HfGitEntry, HfGitFile, HfGitTree, HuggingfaceRepoStore};

use super::git::{tree_id, validate_commit_path};

/// One operation of a commit, on a validated path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeOp {
    /// Add or replace a file: its blob id (of the pointer for LFS) and content.
    Put { blob: String, file: HfGitFile },
    /// `deletedFile`: the path must be a file of the result so far.
    Delete,
    /// `deletedFolder`: the path must be a directory of the parent.
    DeleteFolder,
}

/// The result: the root tree id and every tree object that is new.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeBuild {
    pub root: String,
    pub trees: Vec<HfGitTree>,
}

#[derive(Debug, Default)]
struct Dir {
    /// `deletedFolder` on this directory: start from nothing.
    clear: bool,
    files: BTreeMap<String, TreeOp>,
    dirs: BTreeMap<String, Dir>,
}

fn conflict(path: &str, why: &str) -> CoreError {
    CoreError::InvalidInput(format!("{path}: {why}"))
}

fn missing(path: &str) -> CoreError {
    CoreError::NotFound(format!("{path}: not in the parent commit"))
}

/// Build the trees of a commit over `parent_root` (`None` for a repository
/// with no commit). Operations apply in order; a later one on a path
/// replaces an earlier one, and a `DeleteFolder` drops what earlier ones put
/// under it. Shortcut: a `Put` then a `Delete` of a path the parent lacks is
/// refused as missing; upgrade if a client is seen sending it.
pub async fn build_tree(
    store: &dyn HuggingfaceRepoStore,
    registry: &str,
    parent_root: Option<&str>,
    ops: Vec<(String, TreeOp)>,
) -> Result<TreeBuild, CoreError> {
    let mut root = Dir::default();
    for (path, op) in ops {
        validate_commit_path(&path)?;
        let mut segs: Vec<&str> = path.split('/').collect();
        let leaf = segs.pop().unwrap_or_default();
        let mut d = &mut root;
        for s in segs {
            d = d.dirs.entry(s.to_owned()).or_default();
        }
        match op {
            TreeOp::DeleteFolder => {
                d.files.remove(leaf);
                d.dirs.insert(
                    leaf.to_owned(),
                    Dir {
                        clear: true,
                        ..Dir::default()
                    },
                );
            }
            op => {
                d.files.insert(leaf.to_owned(), op);
            }
        }
    }
    let mut out = TreeBuild::default();
    let parent = parent_root.map(str::to_owned);
    out.root = build_dir(store, registry, &root, parent, "", &mut out.trees)
        .await?
        .unwrap_or_else(|| super::git::EMPTY_TREE.to_owned());
    Ok(out)
}

/// The new id of directory `at` (`""` is the root), `None` when it ends
/// empty and is not the root.
async fn build_dir(
    store: &dyn HuggingfaceRepoStore,
    registry: &str,
    node: &Dir,
    parent: Option<String>,
    at: &str,
    out: &mut Vec<HfGitTree>,
) -> Result<Option<String>, CoreError> {
    let mut entries: BTreeMap<String, HfGitEntry> = BTreeMap::new();
    if let Some(sha) = parent.as_deref().filter(|_| !node.clear) {
        let rows = store.get_tree(registry, sha).await?;
        if tree_id(&rows)? != sha {
            return Err(CoreError::Database(format!(
                "{registry}: tree {sha} is missing or damaged"
            )));
        }
        entries.extend(rows.into_iter().map(|e| (e.name.clone(), e)));
    }
    let join = |name: &str| {
        if at.is_empty() {
            name.to_owned()
        } else {
            format!("{at}/{name}")
        }
    };
    apply_files(node, &mut entries, &join)?;
    for (name, sub) in &node.dirs {
        let path = join(name);
        let had = entries
            .get(name)
            .filter(|e| e.file.is_none())
            .map(|e| e.oid.clone());
        if node.files.contains_key(name) {
            if !sub.clear || !sub.files.is_empty() || !sub.dirs.is_empty() {
                return Err(conflict(&path, "is both a file and a directory"));
            }
            // Folder deleted, then a file put at its path.
            continue;
        }
        if entries.get(name).is_some_and(|e| e.file.is_some()) {
            return Err(conflict(&path, "is a file"));
        }
        if sub.clear && had.is_none() {
            return Err(missing(&path));
        }
        match Box::pin(build_dir(store, registry, sub, had, &path, out)).await? {
            Some(sha) => {
                entries.insert(
                    name.clone(),
                    HfGitEntry {
                        name: name.clone(),
                        oid: sha,
                        file: None,
                    },
                );
            }
            None => {
                entries.remove(name);
            }
        }
    }
    if entries.is_empty() && !at.is_empty() {
        return Ok(None);
    }
    let mut entries: Vec<HfGitEntry> = entries.into_values().collect();
    super::git::sort_entries(&mut entries);
    let sha = tree_id(&entries)?;
    if parent.as_deref() != Some(sha.as_str()) {
        out.push(HfGitTree {
            sha: sha.clone(),
            entries,
        });
    }
    Ok(Some(sha))
}

/// The file operations of `node` over its parent's entries.
fn apply_files(
    node: &Dir,
    entries: &mut BTreeMap<String, HfGitEntry>,
    join: &dyn Fn(&str) -> String,
) -> Result<(), CoreError> {
    for (name, op) in &node.files {
        let path = join(name);
        let existing = entries.get(name);
        match op {
            TreeOp::Put { blob, file } => {
                if existing.is_some_and(|e| e.file.is_none()) && !node.dirs.contains_key(name) {
                    return Err(conflict(&path, "is a directory"));
                }
                entries.insert(
                    name.clone(),
                    HfGitEntry {
                        name: name.clone(),
                        oid: blob.clone(),
                        file: Some(file.clone()),
                    },
                );
            }
            TreeOp::Delete => match existing {
                Some(e) if e.file.is_some() => {
                    entries.remove(name);
                }
                _ => return Err(missing(&path)),
            },
            TreeOp::DeleteFolder => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{HfCommit, HfCommitWrite, HfRepository, InMemoryHuggingfaceRepoStore};
    use crate::services::protocols::huggingface::git::blob_id;

    fn put(path: &str, body: &[u8]) -> (String, TreeOp) {
        (
            path.to_owned(),
            TreeOp::Put {
                blob: blob_id(body),
                file: HfGitFile {
                    sha256: String::new(),
                    size: body.len() as u64,
                    lfs: false,
                },
            },
        )
    }

    async fn store_with(trees: &[HfGitTree]) -> InMemoryHuggingfaceRepoStore {
        let s = InMemoryHuggingfaceRepoStore::default();
        let w = HfCommitWrite {
            commit: HfCommit {
                sha: "c0".to_owned(),
                parent: None,
                tree: String::new(),
                pseudonym: "p".to_owned(),
                committed_at: 0,
                message: Vec::new(),
            },
            trees: trees.to_vec(),
            objects: Vec::new(),
            idempotency_key: "k".to_owned(),
        };
        let repo = HfRepository {
            repository: "o/r".to_owned(),
            repo_type: "model".to_owned(),
            private: false,
            created_at: chrono::Utc::now(),
        };
        assert!(s.create_repository("hf", &repo, &w).await.expect("create"));
        s
    }

    #[tokio::test]
    async fn builds_the_tree_git_would_and_reads_only_touched_directories() {
        let s = InMemoryHuggingfaceRepoStore::default();
        // The tree of tree_ids_match_git_mktree_in_git_order, built from ops:
        // git mktree gave 999a196e… for it.
        let b = build_tree(
            &s,
            "hf",
            None,
            vec![
                put(
                    ".gitattributes",
                    super::super::git::MODEL_GITATTRIBUTES.as_bytes(),
                ),
                put("a/b", b"hello\n"),
                put("a.txt", b"hello\n"),
                put("a-b", b"hello\n"),
                (
                    "model.safetensors".to_owned(),
                    TreeOp::Put {
                        blob: "fa61e1ef71c9908c0926776a4aa3504b3a27f159".to_owned(),
                        file: HfGitFile {
                            sha256: "5891".to_owned(),
                            size: 6,
                            lfs: true,
                        },
                    },
                ),
            ],
        )
        .await
        .expect("build");
        assert_eq!(b.root, "999a196e4233b2337a8913598c215d861f38befa");
        assert_eq!(b.trees.len(), 2);

        // On top of it: one file under a/, one deleted at the root. The
        // untouched root files are not re-read individually; a/ is.
        let s = store_with(&b.trees).await;
        let next = build_tree(
            &s,
            "hf",
            Some(&b.root),
            vec![put("a/c", b"x"), ("a-b".to_owned(), TreeOp::Delete)],
        )
        .await
        .expect("build");
        let root = next
            .trees
            .iter()
            .find(|t| t.sha == next.root)
            .expect("root");
        let names: Vec<_> = root.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, [".gitattributes", "a.txt", "a", "model.safetensors"]);
        assert_eq!(next.trees.len(), 2);

        // Deleting the only file of a/ drops the directory.
        let s = store_with(&[b.trees.clone(), next.trees.clone()].concat()).await;
        let gone = build_tree(
            &s,
            "hf",
            Some(&next.root),
            vec![("a".to_owned(), TreeOp::DeleteFolder)],
        )
        .await
        .expect("build");
        let root = gone
            .trees
            .iter()
            .find(|t| t.sha == gone.root)
            .expect("root");
        assert!(root.entries.iter().all(|e| e.name != "a"));

        // A no-op commit writes no tree.
        let same = build_tree(&s, "hf", Some(&b.root), vec![put("a.txt", b"hello\n")])
            .await
            .expect("build");
        assert_eq!(same.root, b.root);
        assert!(same.trees.is_empty());
    }

    #[tokio::test]
    async fn refuses_conflicts_missing_paths_and_a_missing_tree() {
        let s = InMemoryHuggingfaceRepoStore::default();
        let b = build_tree(&s, "hf", None, vec![put("a/b", b"1"), put("f", b"2")])
            .await
            .expect("build");
        let s = store_with(&b.trees).await;
        let fails = [
            vec![put("a", b"x")],
            vec![put("f/x", b"x")],
            vec![("nope".to_owned(), TreeOp::Delete)],
            vec![("a".to_owned(), TreeOp::Delete)],
            vec![("nope".to_owned(), TreeOp::DeleteFolder)],
            vec![put("../x", b"x")],
        ];
        for ops in fails {
            assert!(
                build_tree(&s, "hf", Some(&b.root), ops.clone())
                    .await
                    .is_err(),
                "{ops:?}"
            );
        }
        // Deleting a folder then putting a file at its path is a replacement.
        assert!(build_tree(
            &s,
            "hf",
            Some(&b.root),
            vec![("a".to_owned(), TreeOp::DeleteFolder), put("a", b"x")]
        )
        .await
        .is_ok());
        // A tree the store does not have fails, never reads as empty.
        let err = build_tree(&s, "hf", Some(&"0".repeat(40)), vec![put("x", b"x")]).await;
        assert!(matches!(err, Err(CoreError::Database(_))), "{err:?}");
    }
}
