//! The git ids a hosted commit is given (RFC 0058 §5.6 P4): blob, tree and
//! commit object ids computed exactly as git would, so a hosted id is the same
//! kind of id the Hub hands out. Only the hashes are computed; no git object
//! is written. Every expected id in the tests was produced by real `git`.

use sha1::{Digest, Sha1};

use crate::error::CoreError;
use crate::ports::{HfCommit, HfGitEntry};

/// The longest path a commit may name, in bytes (§5.6 P3).
pub const MAX_PATH_BYTES: usize = 1024;

/// The id of the empty tree.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The `.gitattributes` the Hub writes in a new model repository: 1 519
/// bytes, blob `a6344aac8c09253b3b630fb776ae94478aa0275b`, as served by
/// `HuggingFaceTB/SmolLM2-135M` and `Qwen/Qwen2.5-0.5B` (probed 2026-12-14).
pub const MODEL_GITATTRIBUTES: &str = include_str!("gitattributes.model");
/// …and in a new dataset: 2 461 bytes, blob
/// `1ef325f1b111266a6b26e0196871bd78baa8c2f3`, as served by
/// `HuggingFaceFW/finepdfs`, `HuggingFaceTB/smoltalk2` and
/// `open-r1/Mixture-of-Thoughts` (probed 2026-12-14).
pub const DATASET_GITATTRIBUTES: &str = include_str!("gitattributes.dataset");

/// The `.gitattributes` of a new repository of `repo_type`.
pub fn initial_gitattributes(repo_type: &str) -> &'static str {
    if repo_type == "dataset" {
        DATASET_GITATTRIBUTES
    } else {
        MODEL_GITATTRIBUTES
    }
}

fn object_id(kind: &str, body: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(format!("{kind} {}\0", body.len()).as_bytes());
    h.update(body);
    hex::encode(h.finalize())
}

/// `git hash-object` of `bytes`.
pub fn blob_id(bytes: &[u8]) -> String {
    object_id("blob", bytes)
}

/// The LFS pointer git stores for a file in LFS.
pub fn lfs_pointer(sha256: &str, size: u64) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{sha256}\nsize {size}\n")
}

/// Sort entries in git's tree order: by name bytes, a directory compared as
/// if its name ended in `/`.
pub fn sort_entries(entries: &mut [HfGitEntry]) {
    fn key(e: &HfGitEntry) -> impl Iterator<Item = u8> + '_ {
        e.name.bytes().chain(e.file.is_none().then_some(b'/'))
    }
    entries.sort_by(|a, b| key(a).cmp(key(b)));
}

/// The id of the tree object holding `entries`, in any order.
pub fn tree_id(entries: &[HfGitEntry]) -> Result<String, CoreError> {
    let mut sorted = entries.to_vec();
    sort_entries(&mut sorted);
    let mut body = Vec::with_capacity(sorted.len() * 64);
    for e in &sorted {
        let raw = hex::decode(&e.oid)
            .ok()
            .filter(|b| b.len() == 20)
            .ok_or_else(|| CoreError::InvalidInput(format!("{}: bad object id", e.name)))?;
        body.extend_from_slice(if e.file.is_some() {
            b"100644 "
        } else {
            b"40000 "
        });
        body.extend_from_slice(e.name.as_bytes());
        body.push(0);
        body.extend_from_slice(&raw);
    }
    Ok(object_id("tree", &body))
}

fn push_line(msg: &mut Vec<u8>, s: &str) {
    msg.extend_from_slice(s.as_bytes());
    if !msg.ends_with(b"\n") {
        msg.push(b'\n');
    }
}

/// The message bytes of a commit, as `git commit-tree -m <summary> -m
/// <description>` writes them: each paragraph ends in a newline, a blank line
/// between them, no description paragraph when it is empty.
pub fn commit_message(summary: &str, description: Option<&str>) -> Vec<u8> {
    let mut msg = Vec::new();
    push_line(&mut msg, summary);
    if let Some(d) = description.filter(|d| !d.is_empty()) {
        msg.push(b'\n');
        push_line(&mut msg, d);
    }
    msg
}

/// The id of the commit object `c` stands for, its author and committer
/// `<pseudonym> <<pseudonym>@<registry>> <secs> +0000`.
pub fn commit_id(c: &HfCommit, registry: &str) -> String {
    let who = format!(
        "{p} <{p}@{registry}> {t} +0000\n",
        p = c.pseudonym,
        t = c.committed_at
    );
    let mut body = format!("tree {}\n", c.tree).into_bytes();
    if let Some(parent) = &c.parent {
        body.extend_from_slice(format!("parent {parent}\n").as_bytes());
    }
    body.extend_from_slice(b"author ");
    body.extend_from_slice(who.as_bytes());
    body.extend_from_slice(b"committer ");
    body.extend_from_slice(who.as_bytes());
    body.push(b'\n');
    body.extend_from_slice(&c.message);
    object_id("commit", &body)
}

/// git's `unquote_c_style`: the pattern of a line opening with `"` and the
/// rest of the line, `None` on any escape git refuses or no closing `"`.
fn unquote_c(line: &str) -> Option<(String, &str)> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 1;
    loop {
        let b = *bytes.get(i)?;
        i += 1;
        match b {
            b'"' => return Some((String::from_utf8_lossy(&out).into_owned(), line.get(i..)?)),
            b'\\' => {}
            b => {
                out.push(b);
                continue;
            }
        }
        let e = *bytes.get(i)?;
        i += 1;
        out.push(match e {
            b'a' => 7,
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 11,
            b'\\' | b'"' => e,
            b'0'..=b'3' => {
                let d = |b: Option<&u8>| b.filter(|b| (b'0'..=b'7').contains(b)).map(|b| b - b'0');
                let (d2, d3) = (d(bytes.get(i))?, d(bytes.get(i + 1))?);
                i += 2;
                ((e - b'0') << 6) | (d2 << 3) | d3
            }
            _ => return None,
        });
    }
}

/// A `.gitattributes` pattern and the rest of its line, as git's
/// `parse_attr_line` reads it: a line opening with `"` is C-quoted, and one
/// git cannot unquote is a raw pattern up to the first blank, quotes and all.
fn split_pattern(line: &str) -> (String, &str) {
    if line.starts_with('"') {
        if let Some(quoted) = unquote_c(line) {
            return quoted;
        }
    }
    match line.split_once(char::is_whitespace) {
        Some((p, rest)) => (p.to_owned(), rest),
        None => (line.to_owned(), ""),
    }
}

/// The lines of a `.gitattributes` that set `filter`, in order: the pattern
/// and whether the line sets it to `lfs`.
fn filter_lines(attributes: &str) -> impl Iterator<Item = (String, bool)> + '_ {
    attributes.lines().map(str::trim).filter_map(|line| {
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (pattern, attrs) = split_pattern(line);
        let lfs = attrs.split_whitespace().rev().find_map(|a| match a {
            "-filter" | "!filter" | "filter" => Some(false),
            a => a.strip_prefix("filter=").map(|f| f == "lfs"),
        })?;
        Some((pattern, lfs))
    })
}

/// Whether `new` marks `filter=lfs` every path `old` does, judged from the
/// two files alone (a tree is never read whole, §14 q45): `old`'s `filter`
/// lines are kept in order and every line `new` adds sets `filter=lfs`. For
/// any path the last matching line is then an added `lfs` one or the one
/// that decided under `old`. Sufficient, not necessary: an equivalent
/// rewrite of the patterns is refused.
pub fn keeps_lfs_coverage(old: &str, new: &str) -> bool {
    let mut old = filter_lines(old).peekable();
    for line in filter_lines(new) {
        if old.peek() == Some(&line) {
            old.next();
        } else if !line.1 {
            return false;
        }
    }
    old.peek().is_none()
}

/// Whether `attributes` (a `.gitattributes`) marks `path` `filter=lfs`: the
/// last matching line that sets `filter` decides, as in git. A pattern with
/// no `/` matches the file name at any depth, one with a `/` the whole path.
pub fn lfs_covered(attributes: &str, path: &str) -> bool {
    LfsLines::new(attributes).covers(path)
}

/// The `filter` lines of a `.gitattributes`, each pattern compiled once.
struct LfsLines(Vec<(Option<glob::Pattern>, bool, bool)>);

impl LfsLines {
    fn new(attributes: &str) -> Self {
        Self(
            filter_lines(attributes)
                .map(|(pattern, lfs)| {
                    let anchored = pattern.contains('/');
                    let pattern = pattern.strip_prefix('/').unwrap_or(&pattern);
                    (glob::Pattern::new(pattern).ok(), anchored, lfs)
                })
                .collect(),
        )
    }

    fn covers(&self, path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        let opts = glob::MatchOptions {
            case_sensitive: true,
            require_literal_separator: true,
            require_literal_leading_dot: false,
        };
        self.0
            .iter()
            .rev()
            .find(|(p, anchored, _)| {
                p.as_ref()
                    .is_some_and(|p| p.matches_with(if *anchored { path } else { name }, opts))
            })
            .is_some_and(|(_, _, lfs)| *lfs)
    }
}

/// `attributes` with a line for each of `paths` it does not already mark
/// `filter=lfs`, as the Hub adds one for an LFS file no pattern covers
/// (§14 q25); `None` when every path is covered.
pub fn cover_lfs<'a>(attributes: &str, paths: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let lines = LfsLines::new(attributes);
    let mut out = attributes.to_owned();
    // A line added here comes last and is a literal: its path, or with no
    // `/` that file name at any depth, is covered by it whatever came before.
    let mut added = std::collections::HashSet::new();
    for path in paths {
        let name = path.rsplit('/').next().unwrap_or(path);
        if added.contains(path) || added.contains(name) || lines.covers(path) {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        let pattern = glob::Pattern::escape(path);
        if pattern.starts_with(['"', '#', '!']) || pattern.contains(char::is_whitespace) {
            out.push('"');
            out.push_str(&pattern.replace('\\', "\\\\").replace('"', "\\\""));
            out.push('"');
        } else {
            out.push_str(&pattern);
        }
        out.push_str(" filter=lfs diff=lfs merge=lfs -text\n");
        added.insert(path);
    }
    (!added.is_empty()).then_some(out)
}

/// Refuse a commit path before it is hashed into a tree (§6.1): empty, over
/// [`MAX_PATH_BYTES`], a NUL or a line break, a leading `/` or any empty
/// segment, a `.` or `..` segment, or a `.git` segment in any case.
pub fn validate_commit_path(path: &str) -> Result<(), CoreError> {
    let bad = |why: &str| Err(CoreError::InvalidInput(format!("path {path:?}: {why}")));
    if path.is_empty() {
        return bad("empty");
    }
    if path.len() > MAX_PATH_BYTES {
        return bad("longer than 1024 bytes");
    }
    if path.contains(['\0', '\n', '\r']) {
        return bad("a NUL or a line break");
    }
    for seg in path.split('/') {
        match seg {
            "" => return bad("an empty segment or a leading or trailing /"),
            "." | ".." => return bad("a . or .. segment"),
            s if s.eq_ignore_ascii_case(".git") => return bad("a .git segment"),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lfs_coverage_follows_the_last_matching_filter_line() {
        let attrs = MODEL_GITATTRIBUTES;
        assert!(lfs_covered(attrs, "model.safetensors"));
        assert!(lfs_covered(attrs, "sub/dir/model.bin"));
        assert!(lfs_covered(attrs, "saved_model/variables/x"));
        assert!(!lfs_covered(attrs, "config.json"));
        assert!(!lfs_covered(
            "*.bin filter=lfs\nkeep.bin -filter\n",
            "keep.bin"
        ));
        assert!(!lfs_covered("/a.bin filter=lfs\n", "sub/a.bin"));
        assert_eq!(cover_lfs(attrs, ["x/model.bin"]), None);
        let odd = "weights/my model[1].raw";
        let more = cover_lfs("*.bin filter=lfs\n", ["data.raw", odd]).unwrap();
        assert!(more.starts_with("*.bin filter=lfs\ndata.raw filter=lfs"));
        assert!(lfs_covered(&more, "data.raw") && lfs_covered(&more, odd));
        assert!(!lfs_covered(&more, "other.raw"));
        // Idempotent: a second pass adds nothing.
        assert_eq!(cover_lfs(&more, ["data.raw", odd]), None);
        // A line added for a name covers it at any depth, as git reads it.
        let once = cover_lfs("", ["data.raw", "sub/data.raw", "data.raw"]).unwrap();
        assert_eq!(once.lines().count(), 1, "{once}");
    }

    #[test]
    fn a_quoted_pattern_is_unquoted_as_git_does() {
        // git check-attr: `"\*.pt"` is no escape git knows, so the pattern is
        // the raw `"\*.pt"`, quotes and all, and covers no `.pt` file.
        assert!(!lfs_covered("\"\\*.pt\" filter=lfs\n", "a.pt"));
        assert!(!keeps_lfs_coverage(
            "*.pt filter=lfs\n",
            "\"\\*.pt\" filter=lfs\n"
        ));
        assert!(lfs_covered("\"my model.pt\" filter=lfs\n", "my model.pt"));
        assert!(lfs_covered("\"a\\\"b\" filter=lfs\n", "a\"b"));
        assert!(lfs_covered("\"\\141.pt\" filter=lfs\n", "a.pt"));
        assert!(!lfs_covered("\"unclosed filter=lfs\n", "unclosed"));
    }

    #[test]
    fn a_replaced_gitattributes_must_keep_every_lfs_line() {
        let old = "*.bin filter=lfs diff=lfs merge=lfs -text\n*.txt -filter\n";
        // Same filter lines, other attributes changed, an lfs line added.
        assert!(keeps_lfs_coverage(
            old,
            "*.pt filter=lfs\n*.bin filter=lfs -text\n# note\n*.txt -filter\n"
        ));
        assert!(
            !keeps_lfs_coverage(old, "*.txt -filter\n"),
            "a dropped lfs line"
        );
        assert!(
            !keeps_lfs_coverage(old, &format!("{old}*.bin -filter\n")),
            "an added unset overrides an lfs line"
        );
        assert!(
            !keeps_lfs_coverage(old, "*.txt -filter\n*.bin filter=lfs\n"),
            "a reorder"
        );
        assert!(keeps_lfs_coverage("", "x filter=lfs\n"));
    }
    use crate::ports::HfGitFile;

    fn file(name: &str, oid: &str) -> HfGitEntry {
        HfGitEntry {
            name: name.to_owned(),
            oid: oid.to_owned(),
            file: Some(HfGitFile {
                sha256: String::new(),
                size: 0,
                lfs: false,
            }),
        }
    }

    fn dir(name: &str, oid: &str) -> HfGitEntry {
        HfGitEntry {
            name: name.to_owned(),
            oid: oid.to_owned(),
            file: None,
        }
    }

    const HELLO: &str = "ce013625030ba8dba906f756967f9e9ca394464a";

    #[test]
    fn blob_ids_match_git_hash_object() {
        // printf 'hello\n' | git hash-object --stdin
        assert_eq!(blob_id(b"hello\n"), HELLO);
        // printf '' | git hash-object --stdin
        assert_eq!(blob_id(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        // git hash-object gitattributes.model / gitattributes.dataset
        assert_eq!(
            blob_id(MODEL_GITATTRIBUTES.as_bytes()),
            "a6344aac8c09253b3b630fb776ae94478aa0275b"
        );
        assert_eq!(MODEL_GITATTRIBUTES.len(), 1519);
        assert_eq!(
            blob_id(DATASET_GITATTRIBUTES.as_bytes()),
            "1ef325f1b111266a6b26e0196871bd78baa8c2f3"
        );
        assert_eq!(DATASET_GITATTRIBUTES.len(), 2461);
    }

    #[test]
    fn an_lfs_pointer_and_its_blob_match_git() {
        // printf 'version https://git-lfs.github.com/spec/v1\noid sha256:%s\nsize 6\n' \
        //   $(printf 'hello\n' | sha256sum | cut -c1-64) | git hash-object --stdin
        let ptr = lfs_pointer(
            "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03",
            6,
        );
        assert_eq!(
            blob_id(ptr.as_bytes()),
            "fa61e1ef71c9908c0926776a4aa3504b3a27f159"
        );
    }

    #[test]
    fn tree_ids_match_git_mktree_in_git_order() {
        // printf '100644 blob ce01…\tb\n' | git mktree
        let sub = tree_id(&[file("b", HELLO)]).expect("tree");
        assert_eq!(sub, "f09792be40f18f537c28b624b7bc7771f25082e1");
        // git mktree of .gitattributes, a/ (the tree above), a.txt, a-b and
        // model.safetensors (the pointer above): git sorts a-b < a.txt < a/,
        // because the directory compares as "a/".
        let mut entries = vec![
            file(
                "model.safetensors",
                "fa61e1ef71c9908c0926776a4aa3504b3a27f159",
            ),
            dir("a", &sub),
            file("a.txt", HELLO),
            file(".gitattributes", "a6344aac8c09253b3b630fb776ae94478aa0275b"),
            file("a-b", HELLO),
        ];
        assert_eq!(
            tree_id(&entries).expect("tree"),
            "999a196e4233b2337a8913598c215d861f38befa"
        );
        sort_entries(&mut entries);
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [".gitattributes", "a-b", "a.txt", "a", "model.safetensors"]
        );
        // git mktree </dev/null
        assert_eq!(tree_id(&[]).expect("tree"), EMPTY_TREE);
        assert!(tree_id(&[file("x", "nothex")]).is_err());
    }

    fn commit(tree: &str, parent: Option<&str>, message: Vec<u8>) -> HfCommit {
        HfCommit {
            sha: String::new(),
            parent: parent.map(str::to_owned),
            tree: tree.to_owned(),
            pseudonym: "p0123abcd".to_owned(),
            committed_at: 1_765_670_400,
            message,
        }
    }

    #[test]
    fn commit_ids_match_git_commit_tree() {
        // GIT_{AUTHOR,COMMITTER}_NAME=p0123abcd GIT_{AUTHOR,COMMITTER}_EMAIL=p0123abcd@hf-local
        // GIT_{AUTHOR,COMMITTER}_DATE='1765670400 +0000'
        //   git commit-tree 42d26a8e… -m 'initial commit'
        // where 42d26a8e… is the tree of the model .gitattributes alone.
        let initial = tree_id(&[file(
            ".gitattributes",
            "a6344aac8c09253b3b630fb776ae94478aa0275b",
        )])
        .expect("tree");
        assert_eq!(initial, "42d26a8e0b12b1731dc84099926af71466f6882b");
        let c = commit(&initial, None, commit_message("initial commit", None));
        assert_eq!(
            commit_id(&c, "hf-local"),
            "9f1f09a9f94a79cd9a7e048d610f3b73bf1e554c"
        );

        // Same env: printf 'initial commit\n' | git commit-tree 999a196e…
        let c1 = commit(
            "999a196e4233b2337a8913598c215d861f38befa",
            None,
            commit_message("initial commit", Some("")),
        );
        assert_eq!(
            commit_id(&c1, "hf-local"),
            "1ee9310fec1fe1dff7c0ab83683671f67c401712"
        );

        // Same env: git commit-tree f09792be… -p 1ee9310f… -m 'Upload folder'
        //   -m $'two lines\nof description'
        let msg = commit_message("Upload folder", Some("two lines\nof description"));
        assert_eq!(msg, b"Upload folder\n\ntwo lines\nof description\n");
        let c2 = commit(
            "f09792be40f18f537c28b624b7bc7771f25082e1",
            Some("1ee9310fec1fe1dff7c0ab83683671f67c401712"),
            msg,
        );
        assert_eq!(
            commit_id(&c2, "hf-local"),
            "cb486280d08ddb98e179245b2f38f803bb9e7fc2"
        );
        // A paragraph already ending in a newline gets no second one.
        assert_eq!(commit_message("s\n", Some("d\n")), b"s\n\nd\n");
    }

    #[test]
    fn commit_paths_are_refused_before_hashing() {
        for ok in [
            "a",
            "a/b.safetensors",
            ".gitattributes",
            "dir/.gitignore",
            "a..b",
        ] {
            assert!(validate_commit_path(ok).is_ok(), "{ok}");
        }
        let long = "a".repeat(MAX_PATH_BYTES + 1);
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "a/../b",
            "..",
            "./a",
            ".git/config",
            "x/.GIT/y",
            "a\0b",
            "a\nb",
            "a\rb",
            long.as_str(),
        ] {
            assert!(validate_commit_path(bad).is_err(), "{bad:?}");
        }
        assert!(validate_commit_path(&"a".repeat(MAX_PATH_BYTES)).is_ok());
    }
}
