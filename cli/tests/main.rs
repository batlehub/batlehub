//! The one integration-test crate of this package (`autotests = false`): every
//! file of tests/ is a module here, so the shared code is compiled and linked
//! once instead of once per file. Run one file with `cargo test --test it <file>::`.

mod check;
mod integration;
mod journeys;
mod reports;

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
