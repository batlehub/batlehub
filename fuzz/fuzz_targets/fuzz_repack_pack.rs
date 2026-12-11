#![no_main]
//! caffeine import repack (RFC 0055 §4.3 import steps 5–7, §7.3): a forge's
//! source tarball turned into the pack that is published.
//!
//! The input is gzip-wrapped (a valid frame, so the tar walk is reached); the
//! first byte picks whether a `subdir` is selected. Properties:
//!
//! 1. **No panic, no unbounded allocation** on any input.
//! 2. **A repack is publishable.** Whatever `repack` accepts, `validate`
//!    accepts against the name and version it reported, with the same
//!    metadata — the import crosses the publish path and must not be refused
//!    there for its own output. The one allowed refusal is a cap: the repack
//!    adds implicit directories and headers, which a pack at the very edge of
//!    5 000 entries or 64 MiB can cross (fuzz inputs are far below either).
//! 3. **Deterministic.** The same input repacks to the same bytes.

use std::io::Write;

use libfuzzer_sys::fuzz_target;

use batlehub_adapters::registry::caffeine::CaffeinePackArchiver;
use batlehub_core::ports::{PackArchiver, PackError};

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(rest).expect("in-memory gzip");
    let source = gz.finish().expect("in-memory gzip");
    let subdir = (mode & 1 == 1).then_some("packs/notify");
    let Ok(first) = CaffeinePackArchiver.repack(&source, subdir, "notify") else {
        return;
    };
    match CaffeinePackArchiver.validate(&first.archive, &first.meta.name, &first.meta.version) {
        Ok(meta) => {
            assert_eq!(
                (meta.name, meta.version, meta.requires),
                (
                    first.meta.name.clone(),
                    first.meta.version.clone(),
                    first.meta.requires.clone()
                )
            );
        }
        Err(PackError::TooLarge(_)) => {}
        Err(e) => panic!("a repacked pack is refused on publish: {e}"),
    }
    let again = CaffeinePackArchiver
        .repack(&source, subdir, "notify")
        .expect("the same input repacks again");
    assert_eq!(first.archive, again.archive);
});
