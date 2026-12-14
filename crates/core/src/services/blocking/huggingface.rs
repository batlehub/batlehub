//! The Hugging Face Hub's listing filter (RFC 0058 §5.5): the unit is a path
//! inside a commit, not a version. A path the registry's policy refuses
//! (`path_allow`, `pickle`, `remote_code`) leaves `siblings`, `tree` and
//! `paths-info`, so `snapshot_download` never asks for it; a ref whose
//! commit or name is blocked leaves `refs`. Every entry at or below `xet_above_bytes` loses its
//! `xetHash`, so the client takes it over HTTP through this instance (§4.2).

use serde_json::Value;

use super::BlockedVersions;
use crate::entities::{HfPathVerdict, HuggingfacePolicy};
use crate::ports::DocumentKind;

/// Filter one document in place; the paths and commits removed.
///
/// With no policy (a context built for something else) every `xetHash` goes
/// and no path is judged: refusing is the policy's to decide.
pub fn strip(
    document: DocumentKind,
    policy: Option<&HuggingfacePolicy>,
    json: &mut Value,
    blocked: &BlockedVersions,
) -> Vec<String> {
    let refused =
        |path: &str| policy.is_some_and(|p| matches!(p.judge_path(path), HfPathVerdict::Refuse(_)));
    let xet_above = policy.map_or(0, |p| p.xet_above_bytes);
    let mut removed = Vec::new();
    match document {
        DocumentKind::HF_REFS => {
            for list in ["branches", "tags", "converts", "pullRequests"] {
                if let Some(Value::Array(refs)) = json.get_mut(list) {
                    // A block names a commit, or a ref by its name (`v1.0`,
                    // `refs/pr/1`): either takes the ref out.
                    refs.retain(|r| {
                        let commit = r.get("targetCommit").and_then(Value::as_str);
                        let name = r.get("name").and_then(Value::as_str);
                        let hit = [commit, name]
                            .into_iter()
                            .flatten()
                            .find(|v| blocked.contains(v));
                        removed.extend(hit.map(str::to_owned));
                        hit.is_none()
                    });
                }
            }
        }
        DocumentKind::HF_REVISION => {
            if let Some(Value::Array(siblings)) = json.get_mut("siblings") {
                siblings.retain(|s| {
                    let path = s.get("rfilename").and_then(Value::as_str);
                    let keep = !path.is_some_and(refused);
                    if !keep {
                        removed.extend(path.map(str::to_owned));
                    }
                    keep
                });
                siblings.iter_mut().for_each(|s| strip_xet(s, xet_above));
            }
        }
        // `tree` and `paths-info` are the same array of entries.
        _ => {
            if let Value::Array(entries) = json {
                entries.retain(|e| {
                    let is_file = e.get("type").and_then(Value::as_str) == Some("file");
                    let path = e.get("path").and_then(Value::as_str);
                    let keep = !(is_file && path.is_some_and(refused));
                    if !keep {
                        removed.extend(path.map(str::to_owned));
                    }
                    keep
                });
                entries.iter_mut().for_each(|e| strip_xet(e, xet_above));
            }
        }
    }
    removed
}

/// Drop `xetHash` from an entry whose real size is at most `xet_above`, or
/// whose size is not stated: no Xet route serves it (§5.4.2).
fn strip_xet(entry: &mut Value, xet_above: u64) {
    let size = entry
        .get("lfs")
        .and_then(|l| l.get("size"))
        .or_else(|| entry.get("size"))
        .and_then(Value::as_u64);
    if size.is_none_or(|s| s <= xet_above) {
        if let Value::Object(map) = entry {
            map.remove("xetHash");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::RegistryKind;
    use crate::entities::{FormatAction, HuggingfaceAccess, HuggingfaceRepoType};
    use serde_json::json;

    fn policy(pickle: FormatAction, allow: &[&str]) -> HuggingfacePolicy {
        HuggingfacePolicy {
            repo_types: vec![HuggingfaceRepoType::Model],
            gated: HuggingfaceAccess::Deny,
            private: HuggingfaceAccess::Deny,
            pickle,
            remote_code: FormatAction::Deny,
            xet_above_bytes: HuggingfacePolicy::HTTP_CEILING_BYTES,
            path_allow: allow
                .iter()
                .filter_map(|p| glob::Pattern::new(p).ok())
                .collect(),
        }
    }

    fn none() -> BlockedVersions {
        BlockedVersions::new(RegistryKind::Huggingface, Vec::new())
    }

    #[test]
    fn refused_paths_leave_the_tree_and_every_xet_hash_goes() {
        let mut tree = json!([
            {"type": "file", "path": "model.safetensors", "size": 9, "oid": "a",
             "lfs": {"oid": "b", "size": 9}, "xetHash": "x"},
            {"type": "file", "path": "pytorch_model.bin", "size": 9, "oid": "c"},
            {"type": "file", "path": "modeling.py", "size": 9, "oid": "d"},
            {"type": "directory", "path": "onnx", "size": 0, "oid": "e"},
        ]);
        let p = policy(FormatAction::Deny, &[]);
        let removed = strip(DocumentKind::HF_TREE, Some(&p), &mut tree, &none());
        assert_eq!(removed, ["pytorch_model.bin", "modeling.py"]);
        let paths: Vec<_> = tree
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["model.safetensors", "onnx"]);
        assert!(tree[0].get("xetHash").is_none());
    }

    #[test]
    fn warn_keeps_the_file_and_path_allow_refuses_the_rest() {
        let mut rev = json!({"sha": "c", "siblings": [
            {"rfilename": "a.bin"}, {"rfilename": "config.json"}, {"rfilename": "sub/x.json"}
        ]});
        let p = policy(FormatAction::Warn, &["*.json", "*.bin"]);
        strip(DocumentKind::HF_REVISION, Some(&p), &mut rev, &none());
        let names: Vec<_> = rev["siblings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["rfilename"].as_str().unwrap())
            .collect();
        // `*` stays inside one segment.
        assert_eq!(names, ["a.bin", "config.json"]);
    }

    #[test]
    fn a_blocked_commit_leaves_refs() {
        let mut refs = json!({"branches": [
            {"name": "main", "ref": "refs/heads/main", "targetCommit": "aaa"},
            {"name": "dev", "ref": "refs/heads/dev", "targetCommit": "bbb"},
        ], "tags": []});
        let blocked = BlockedVersions::new(RegistryKind::Huggingface, vec!["bbb".to_owned()]);
        let removed = strip(DocumentKind::HF_REFS, None, &mut refs, &blocked);
        assert_eq!(removed, ["bbb"]);
        assert_eq!(refs["branches"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_blocked_tag_name_leaves_refs_and_its_commit_stays_under_other_names() {
        let mut refs = json!({"branches": [
            {"name": "main", "ref": "refs/heads/main", "targetCommit": "aaa"},
        ], "tags": [
            {"name": "v1.0", "ref": "refs/tags/v1.0", "targetCommit": "aaa"},
            {"name": "v2.0", "ref": "refs/tags/v2.0", "targetCommit": "ccc"},
        ]});
        let blocked = BlockedVersions::new(RegistryKind::Huggingface, vec!["v1.0".to_owned()]);
        let removed = strip(DocumentKind::HF_REFS, None, &mut refs, &blocked);
        assert_eq!(removed, ["v1.0"]);
        assert_eq!(refs["tags"].as_array().unwrap().len(), 1);
        assert_eq!(refs["tags"][0]["name"], "v2.0");
        // A block on a name is not a block on the commit it points at.
        assert_eq!(refs["branches"].as_array().unwrap().len(), 1);
    }
}
