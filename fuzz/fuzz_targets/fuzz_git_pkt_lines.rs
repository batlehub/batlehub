#![no_main]

use libfuzzer_sys::fuzz_target;

use batlehub_git_serve::{Pkt, PktLines, MAX_DATA_LEN};

// RFC 0056 §7.3: the pkt-line framing every request, v2 or v0, goes through. Read to the end, the
// lines account for every byte of a well-formed body, no data line is longer
// than the format allows, and a malformed one ends the iteration.
fuzz_target!(|body: &[u8]| {
    let mut consumed = 0usize;
    let mut lines = PktLines::new(body);
    while let Some(line) = lines.next() {
        match line {
            Ok(Pkt::Data(d)) => {
                assert!(!d.is_empty() && d.len() <= MAX_DATA_LEN);
                consumed += d.len() + 4;
            }
            Ok(_) => consumed += 4,
            Err(_) => {
                assert!(lines.next().is_none());
                return;
            }
        }
    }
    assert_eq!(consumed, body.len());
});
