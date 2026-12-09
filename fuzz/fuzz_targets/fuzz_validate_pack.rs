#![no_main]
//! caffeine pack validation on publish (RFC 0055 §4.4, §7.3): the `.tar.zst`
//! a publisher uploads, read without extracting it.
//!
//! The first byte picks the framing: raw bytes (the zstd decoder's input) or
//! the rest wrapped in a valid zstd frame, so the tar walk and the `pack.yaml`
//! parser are reached. Properties:
//!
//! 1. **No panic, no unbounded allocation** on any input.
//! 2. **What is accepted is the coordinate.** An accepted pack's `pack.yaml`
//!    names exactly the coordinate it was validated against, and every
//!    `requires` entry is a hub one.

use libfuzzer_sys::fuzz_target;

use batlehub_adapters::registry::caffeine::CaffeinePackArchiver;
use batlehub_core::ports::{PackArchiver, PackRequire};

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let archive = if mode & 1 == 0 {
        rest.to_vec()
    } else {
        zstd::stream::encode_all(rest, 1).expect("in-memory zstd")
    };
    if let Ok(meta) = CaffeinePackArchiver.validate(&archive, "notify", "2.1.0") {
        assert_eq!(
            (meta.name.as_str(), meta.version.as_str()),
            ("notify", "2.1.0")
        );
        assert!(meta
            .requires
            .values()
            .all(|r| matches!(r, PackRequire::Hub { .. })));
    }
});
