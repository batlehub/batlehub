#![no_main]

use std::io::Read;

use libfuzzer_sys::fuzz_target;

use batlehub_core::services::protocols::huggingface::chunk::{
    check_range, for_each_chunk, MAX_CHUNKS_PER_RANGE, MAX_CHUNK_SIZE,
};

/// A reader that hands out at most `step` bytes a call: the decoder must not
/// care how a stored range arrives.
struct Dribble<'a> {
    data: &'a [u8],
    step: usize,
}

impl Read for Dribble<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.step.min(buf.len()).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

// A xorb range is bytes from the network that the instance decompresses
// before serving it (RFC 0058 §5.4.2, I1). Over arbitrary bytes:
//
//   * nothing panics, and no chunk decodes past `MAX_CHUNK_SIZE`, nor a range
//     past `MAX_CHUNKS_PER_RANGE` chunks — a hostile header cannot make the
//     decoder allocate or emit more than the bound;
//   * the verdict and the decoded bytes do not depend on how the reader
//     splits its input;
//   * the totals `check_range` reports are those of the chunks it handed out.
fuzz_target!(|data: &[u8]| {
    let Some((&step, range)) = data.split_first() else {
        return;
    };
    let mut whole = Vec::new();
    let mut sum = 0u64;
    let verdict = for_each_chunk(range, |i, c| {
        assert!(c.len() <= MAX_CHUNK_SIZE, "chunk {i} decoded to {}", c.len());
        assert!(i < MAX_CHUNKS_PER_RANGE);
        sum += c.len() as u64;
        whole.extend_from_slice(c);
        Ok::<(), ()>(())
    })
    .map(|r| r.expect("the sink never fails"));

    let mut dribbled = Vec::new();
    let reader = Dribble {
        data: range,
        step: usize::from(step).max(1),
    };
    let again = for_each_chunk(reader, |_, c| {
        dribbled.extend_from_slice(c);
        Ok::<(), ()>(())
    })
    .map(|r| r.expect("the sink never fails"));
    assert_eq!(verdict, again, "the reader's split changed the verdict");

    assert_eq!(check_range(range), verdict);
    if let Ok((_, total)) = verdict {
        assert_eq!(total, sum);
        assert_eq!(whole, dribbled);
    }
});
