//! The one integration-test crate of batlehub-web (`autotests = false`): every
//! file of tests/ is a module here, so the shared code is compiled and linked
//! once instead of once per file. Run one file with `cargo test --test it <file>::`.

mod common;

mod admin_access_check;
mod admin_health_and_bulk;
mod admin_packages;
mod admin_policy;
mod admin_stats;
mod admin_subjects;
mod air_gap;
mod apk_proxy;
mod authz_explain_oracle;
mod authz_matrix;
mod banner_and_config_reload;
mod beta_channel;
mod blocked_versions_hidden;
mod blocked_versions_hidden_cargo;
mod blocked_versions_hidden_composer;
mod blocked_versions_hidden_conda;
mod blocked_versions_hidden_forge;
mod blocked_versions_hidden_goproxy;
mod blocked_versions_hidden_maven;
mod blocked_versions_hidden_nuget;
mod blocked_versions_hidden_pypi;
mod blocked_versions_hidden_rubygems;
mod blocked_versions_hidden_terraform;
mod blocked_versions_hidden_vsx;
mod bulk_and_quota_and_cache;
mod cargo_and_downloads;
mod conda_index_cache;
mod coordinate_url_delimiters;
mod devfile;
mod document_cache_audience;
mod dynamic_groups;
mod explore;
mod explore_fetch;
mod explore_upstream_detail;
mod flag_revoke_canonical;
mod flags;
mod forge_api_reads;
mod forge_attachments;
mod forge_refs;
mod forge_security;
mod gate_exemptions;
mod generic_proxy;
mod github_attestations;
mod godist;
mod grants_editor;
mod grants_shadow;
mod host_routing;
mod ip_blocks;
mod listing_audit;
mod local_apk_registry;
mod local_cargo_registry;
mod local_composer_registry;
mod local_conda_registry;
mod local_devfile_registry;
mod local_galaxy_registry;
mod local_go_registry;
mod local_helm_registry;
mod local_jetbrains_marketplace_registry;
mod local_maven_registry;
mod local_nix_registry;
mod local_nodedist_registry;
mod local_npm_registry;
mod local_nuget_registry;
mod local_read_authorization;
mod local_rubygems_compact_index;
mod local_rubygems_proxy;
mod local_rustup_registry;
mod local_sdkman_registry;
mod local_vsx_registry;
mod me_endpoints;
mod misc_standalone_endpoints;
mod mise_auto_wire;
mod mise_java;
mod mise_versions;
mod namespaces_and_visibility;
mod nix_proxy;
mod notifications;
mod oidc_sso;
mod openapi_contract;
mod organisations;
mod package_allowlist;
mod package_readmes;
mod profile_route_coverage;
mod protocol_conformance;
mod proxy_basic;
mod proxy_cargo_edge_cases;
mod proxy_npm_edge_cases;
mod proxy_openvsx_vscode_goproxy;
mod publish_sbom_rollback;
mod publish_traversal_guards;
mod pullability;
mod rate_limit;
mod readme_images;
mod readme_search;
mod registry_installable;
mod registry_kind_coverage;
mod release_import;
mod repo_deb_rpm_pacman;
mod sbom_and_misc;
mod scan_visibility;
mod search;
mod security_console;
mod security_registry;
mod soak_kind_coverage;
mod spa_csp;
mod terraform;
mod tiered_versioning;
mod tokens_and_pagination;
mod tombstones;
mod upload_traversal_and_enforcement;
mod upstream_audit;
mod upstream_calls_are_cached;
mod user_blocks;
mod vocabulary_dead_ends;
mod vscode_gallery;
mod vsx_signing;
mod vuln_findings;
mod vuln_proxy_endpoints;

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
