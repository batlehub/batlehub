//! The one integration-test crate of this package (`autotests = false`): every
//! file of tests/ is a module here, so the shared code is compiled and linked
//! once instead of once per file. Run one file with `cargo test --test it <file>::`.

mod common;

mod actions_oidc;
mod artifact_meta;
mod local_registry;
mod pg_access_count_cap;
mod pg_access_stats;
mod pg_advisory;
mod pg_air_gap;
mod pg_audit_lifecycle;
mod pg_audit_unknown_action;
mod pg_cache;
mod pg_cluster_state;
mod pg_explore_group;
mod pg_explore_resolution;
mod pg_explore_visibility;
mod pg_fill_leases;
mod pg_fill_leases_poll;
mod pg_git_heads;
mod pg_git_mirror;
mod pg_grants;
mod pg_hot_path;
mod pg_housekeeping;
mod pg_huggingface_hosted;
mod pg_huggingface_tree_index;
mod pg_huggingface_xet;
mod pg_login_states;
mod pg_me_scoping;
mod pg_namespace_separator;
mod pg_organisations;
mod pg_policy;
mod pg_rate_limit;
mod pg_read_cache;
mod pg_readmes;
mod pg_retention;
mod pg_scan_queue;
mod pg_scanner_status;
mod pg_security_daily;
mod pg_signing_keys;
mod pg_stats_history;
mod pg_tombstones;
mod pg_upstream_status;
mod pg_user_principals;
mod pg_user_tokens;
mod pg_verdicts;
mod pg_vulnerability;
mod redis_cache;
mod redis_rate_limit;
mod redis_warm_coordinator;
mod repo_interop;
mod s3_storage;
mod selfhosted;
mod storage_router;

/// A file of tests/ missing from the list above is never compiled: fail instead.
#[test]
fn every_test_file_is_a_module() {
    let main = include_str!("main.rs");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read tests/").flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if path.extension().is_some_and(|e| e == "rs")
            && stem != "main"
            && !main.contains(&format!("\nmod {stem};"))
        {
            missing.push(stem.to_owned());
        }
    }
    assert!(
        missing.is_empty(),
        "add `mod <name>;` to tests/main.rs for: {missing:?}"
    );
}
