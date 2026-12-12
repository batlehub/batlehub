#![no_main]

use std::sync::atomic::AtomicBool;

use libfuzzer_sys::fuzz_target;

use batlehub_adapters::git::packs::{ingest, IngestBounds, OpenIndex, PackSet};
use batlehub_adapters::git::GitLimits;

// RFC 0056 §13: what a forge sends a refresh, through the mirror's ingest —
// every bound of §14 q10, q25 applied before inflation, under a 64 MiB budget.
//
// The corpus is not committed (`fuzz/corpus/` is ignored), so the zip-bomb
// seed of q10 is built here: an input starting `COMB` is the comb of §14 q25
// — a blob of zeros and a chain of deltas each copying all of the previous
// object — its depth and size taken from the next bytes, the rest appended
// to the last delta's instructions for the mutator to reshape. Anything else
// is read as a raw pack stream.
//
// Oracles: the budget is whole again once the ingest is over; a comb past
// the budget is never indexed; an accepted pack reopens with its index under
// the checksum the ingest reported.
fuzz_target!(|data: &[u8]| {
    const BUDGET: u64 = 64 * 1024 * 1024;
    let limits = GitLimits::with_slots(BUDGET, 1);
    let (input, comb_depth) = match data.strip_prefix(b"COMB") {
        Some(params) => match comb(params) {
            Some((pack, depth, size)) => (pack, Some(depth.saturating_mul(size))),
            None => return,
        },
        None => (data.to_vec(), None),
    };
    let interrupt = AtomicBool::new(false);
    let mut permit = limits.charge(0).expect("nothing is charged yet");
    let result = ingest(
        &mut &input[..],
        &PackSet::default(),
        IngestBounds {
            room: 32 * 1024 * 1024,
            held_objects: 0,
            permit: &mut permit,
            interrupt: &interrupt,
        },
    );
    drop(permit);
    assert_eq!(limits.in_use(), 0, "every charge is given back");
    if let Ok(done) = result {
        if let Some(chain) = comb_depth {
            assert!(chain <= BUDGET, "a comb of {chain} bytes was indexed");
        }
        let pack = OpenIndex::new("k", done.index)
            .and_then(|i| i.with_pack(done.pack))
            .expect("an accepted pack reopens with its index");
        assert_eq!(pack.checksum(), done.checksum);
    }
});

/// `depth` (1 byte), `size` (3 bytes, little-endian), then extra delta bytes
/// appended to the last delta: the pack, its object count and the base size.
fn comb(params: &[u8]) -> Option<(Vec<u8>, u64, u64)> {
    use batlehub_adapters::git::packs::fuzzing::{copy_all_then, pack, Entry};
    let (&depth, rest) = params.split_first()?;
    let size = rest.get(..3)?;
    let size = u64::from(u32::from_le_bytes([size[0], size[1], size[2], 0])).max(1);
    let extra = rest.get(3..).unwrap_or_default();
    let mut entries = vec![Entry::Blob(vec![0u8; usize::try_from(size).ok()?])];
    for i in 0..usize::from(depth) {
        let mut delta = copy_all_then(size.checked_add(i as u64)?, b'x')?;
        if i + 1 == usize::from(depth) {
            delta.extend_from_slice(extra);
        }
        entries.push(Entry::Ofs(i, delta));
    }
    Some((pack(&entries)?, u64::from(depth) + 1, size))
}
