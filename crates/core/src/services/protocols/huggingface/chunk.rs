//! The Xet xorb chunk format (RFC 0058 §5.4.2, I1): what a xorb range is
//! made of, read the way `hf_xet` 1.8.2 reads it and no more leniently.
//!
//! A range is a run of chunks, each an 8-byte header and its payload
//! (`xorb_chunk_format.rs:14-21`):
//!
//! | byte | field |
//! | --- | --- |
//! | 0 | version, `0` (`:12`, refused above it at `:66`) |
//! | 1..4 | compressed length, 24-bit little endian (`:99-110`) |
//! | 4 | scheme: `0` none, `1` LZ4 frame, `2` byte-grouping-4 then LZ4 frame (`compression_scheme.rs:24-30`) |
//! | 5..8 | uncompressed length, 24-bit little endian |
//!
//! Every length is bounded before anything is allocated: the uncompressed
//! length by [`MAX_CHUNK_SIZE`], the compressed one by twice it (`:72-86`),
//! and an LZ4 frame decompresses into exactly the declared length and fails
//! on one byte more, so a frame cannot expand past its header.

use std::io::Read;

use lz4_flex::frame::FrameDecoder;

/// The largest chunk `hf_xet` writes or reads: 64 KiB target × 2
/// (`constants.rs:5,14,29`).
pub const MAX_CHUNK_SIZE: usize = 128 * 1024;
/// The largest compressed payload a header may declare (`xorb_chunk_format.rs:72`).
pub const MAX_COMPRESSED_SIZE: usize = 2 * MAX_CHUNK_SIZE;
/// The most chunks one xorb (so one range of it) holds (`constants.rs:22`).
pub const MAX_CHUNKS_PER_RANGE: usize = 8 * 1024;
pub const CHUNK_HEADER_LEN: usize = 8;

/// The LZ4 frame magic number, little endian.
const LZ4_MAGIC: [u8; 4] = [0x04, 0x22, 0x4D, 0x18];
/// The largest LZ4 frame block-size id accepted: `5`, 256 KiB, the smallest
/// class that holds [`MAX_CHUNK_SIZE`] and what `lz4_flex`'s encoder picks for
/// a full chunk (a real xorb carries `4` and `5`, never `6` or `7`).
const MAX_LZ4_BLOCK_ID: u8 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    None,
    Lz4,
    ByteGrouping4Lz4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkHeader {
    pub compressed_len: u32,
    pub scheme: Scheme,
    pub uncompressed_len: u32,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ChunkError {
    #[error("xorb chunk {index}: {why}")]
    Malformed { index: usize, why: String },
    #[error("xorb range holds more than {MAX_CHUNKS_PER_RANGE} chunks")]
    TooManyChunks,
}

fn le24(b: &[u8]) -> u32 {
    b.iter()
        .take(3)
        .rev()
        .fold(0u32, |acc, &x| (acc << 8) | u32::from(x))
}

/// Parse one header, refusing what `hf_xet`'s `validate` refuses, plus the
/// scheme `Auto` (99), which it accepts here and fails on decompressing.
pub fn parse_header(h: &[u8; CHUNK_HEADER_LEN]) -> Result<ChunkHeader, String> {
    if h[0] != 0 {
        return Err(format!("header version {} (only 0 is known)", h[0]));
    }
    let scheme = match h[4] {
        0 => Scheme::None,
        1 => Scheme::Lz4,
        2 => Scheme::ByteGrouping4Lz4,
        s => return Err(format!("unknown compression scheme {s}")),
    };
    let header = ChunkHeader {
        compressed_len: le24(&h[1..4]),
        scheme,
        uncompressed_len: le24(&h[5..8]),
    };
    if header.uncompressed_len as usize > MAX_CHUNK_SIZE {
        return Err(format!(
            "uncompressed length {} above {MAX_CHUNK_SIZE}",
            header.uncompressed_len
        ));
    }
    if header.compressed_len as usize > MAX_COMPRESSED_SIZE {
        return Err(format!(
            "compressed length {} above {MAX_COMPRESSED_SIZE}",
            header.compressed_len
        ));
    }
    Ok(header)
}

/// Decompress one payload into exactly `header.uncompressed_len` bytes.
pub fn decode_payload(header: &ChunkHeader, payload: &[u8]) -> Result<Vec<u8>, String> {
    let want = header.uncompressed_len as usize;
    if payload.len() != header.compressed_len as usize {
        return Err("payload length differs from its header".to_owned());
    }
    let out = match header.scheme {
        Scheme::None => payload.to_vec(),
        Scheme::Lz4 => lz4_exact(payload, want)?,
        Scheme::ByteGrouping4Lz4 => bg4_regroup(&lz4_exact(payload, want)?),
    };
    if out.len() != want {
        return Err(format!(
            "decompressed to {} bytes, header says {want}",
            out.len()
        ));
    }
    Ok(out)
}

/// The length of the one modern LZ4 frame `p` starts with, walked by its
/// block sizes; `None` when it starts with anything else (a legacy frame's
/// 8 MiB block buffer, a skippable frame) or is cut short.
fn lz4_frame_len(p: &[u8]) -> Option<usize> {
    if p.get(..4)? != LZ4_MAGIC {
        return None;
    }
    let flg = *p.get(4)?;
    let bit = |b: u8, n: usize| if flg & b != 0 { n } else { 0 };
    // Magic, FLG, BD, the optional content size and dictionary id, HC.
    let mut at = 7 + bit(0x08, 8) + bit(0x01, 4);
    loop {
        let size = u32::from_le_bytes(p.get(at..at + 4)?.try_into().ok()?);
        at += 4;
        if size == 0 {
            return Some(at + bit(0x04, 4));
        }
        at = at.checked_add((size & 0x7FFF_FFFF) as usize + bit(0x10, 4))?;
    }
}

/// One LZ4 frame filling the payload, its block size checked, read into at
/// most `want + 1` bytes.
fn lz4_exact(payload: &[u8], want: usize) -> Result<Vec<u8>, String> {
    if lz4_frame_len(payload) != Some(payload.len()) {
        return Err("the payload is not exactly one LZ4 frame".to_owned());
    }
    // Byte 5 is the frame descriptor's BD byte, block-size id in bits 4-6.
    let id = payload.get(5).map_or(0, |bd| (bd >> 4) & 0x7);
    if id > MAX_LZ4_BLOCK_ID {
        return Err(format!(
            "LZ4 frame block size id {id} above {MAX_LZ4_BLOCK_ID}"
        ));
    }
    let mut out = Vec::with_capacity(want);
    FrameDecoder::new(payload)
        .take(want as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("LZ4 frame: {e}"))?;
    Ok(out)
}

/// Undo byte-grouping-4: group `k` holds bytes `4i + k`, groups `0..rem` one
/// longer (`byte_grouping/bg4.rs`, `bg4_split_separate`).
fn bg4_regroup(g: &[u8]) -> Vec<u8> {
    let n = g.len();
    let (split, rem) = (n / 4, n % 4);
    let mut starts = [0usize; 4];
    for k in 1..4 {
        starts[k] = starts[k - 1] + split + usize::from(k - 1 < rem);
    }
    (0..n)
        .map(|i| g.get(starts[i % 4] + i / 4).copied().unwrap_or(0))
        .collect()
}

/// Walk a xorb range chunk by chunk, handing each decompressed chunk and its
/// index in the range to `sink`; I1 is this returning `Ok`. `reader` may be a
/// slice or a stored object: at most one compressed and one decompressed
/// chunk are held at a time. Returns the number of chunks and their total
/// decompressed length.
pub fn for_each_chunk<R: Read, E>(
    mut reader: R,
    mut sink: impl FnMut(usize, &[u8]) -> Result<(), E>,
) -> Result<Result<(u32, u64), E>, ChunkError> {
    let (mut count, mut total) = (0usize, 0u64);
    loop {
        let bad = |why: String| ChunkError::Malformed { index: count, why };
        let mut h = [0u8; CHUNK_HEADER_LEN];
        match read_full(&mut reader, &mut h).map_err(|e| bad(e.to_string()))? {
            0 => break,
            CHUNK_HEADER_LEN => {}
            _ => return Err(bad("truncated header".to_owned())),
        }
        if count == MAX_CHUNKS_PER_RANGE {
            return Err(ChunkError::TooManyChunks);
        }
        let header = parse_header(&h).map_err(bad)?;
        let mut payload = vec![0u8; header.compressed_len as usize];
        if read_full(&mut reader, &mut payload).map_err(|e| bad(e.to_string()))? != payload.len() {
            return Err(bad("truncated payload".to_owned()));
        }
        let chunk = decode_payload(&header, &payload).map_err(bad)?;
        if let Err(e) = sink(count, &chunk) {
            return Ok(Err(e));
        }
        count += 1;
        total += chunk.len() as u64;
    }
    Ok(Ok((count as u32, total)))
}

/// I1 on its own: every chunk of `range` parses and decompresses.
pub fn check_range(range: &[u8]) -> Result<(u32, u64), ChunkError> {
    for_each_chunk(range, |_, _| Ok::<(), std::convert::Infallible>(()))?.map_err(|e| match e {})
}

/// I1 over a range that arrives in pieces, as it is staged: every chunk is
/// parsed and decompressed as soon as its bytes are in, so at most one
/// compressed chunk and the piece being fed are held. [`Self::finish`]
/// refuses a range that ends inside a chunk.
#[derive(Debug, Default)]
pub struct RangeChecker {
    pending: Vec<u8>,
    chunks: usize,
    bytes: u64,
}

impl RangeChecker {
    pub fn feed(&mut self, piece: &[u8]) -> Result<(), ChunkError> {
        self.feed_each(piece, |_, _| ())
    }

    /// [`Self::feed`], handing each decompressed chunk and its index in the
    /// range to `sink`: what the file pass hashes (I2).
    pub fn feed_each(
        &mut self,
        piece: &[u8],
        mut sink: impl FnMut(usize, &[u8]),
    ) -> Result<(), ChunkError> {
        self.pending.extend_from_slice(piece);
        let mut at = 0;
        let result = loop {
            let rest = self.pending.get(at..).unwrap_or_default();
            let Some(h) = rest.first_chunk::<CHUNK_HEADER_LEN>() else {
                break Ok(());
            };
            let bad = |why: String| ChunkError::Malformed {
                index: self.chunks,
                why,
            };
            let header = match parse_header(h) {
                Ok(h) => h,
                Err(why) => break Err(bad(why)),
            };
            let end = CHUNK_HEADER_LEN + header.compressed_len as usize;
            let Some(payload) = rest.get(CHUNK_HEADER_LEN..end) else {
                break Ok(());
            };
            if self.chunks == MAX_CHUNKS_PER_RANGE {
                break Err(ChunkError::TooManyChunks);
            }
            match decode_payload(&header, payload) {
                Ok(chunk) => {
                    sink(self.chunks, &chunk);
                    self.bytes += chunk.len() as u64;
                }
                Err(why) => break Err(bad(why)),
            }
            self.chunks += 1;
            at += end;
        };
        self.pending.drain(..at);
        result
    }

    /// The chunk count and decompressed length, once the range is whole.
    pub fn finish(self) -> Result<(u32, u64), ChunkError> {
        if !self.pending.is_empty() {
            return Err(ChunkError::Malformed {
                index: self.chunks,
                why: "the range ends inside a chunk".to_owned(),
            });
        }
        Ok((self.chunks as u32, self.bytes))
    }
}

/// `read_exact` that reports how much it read instead of failing at EOF.
fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::Write;

    /// One xorb range of `hf-internal-testing/tiny-random-gpt2`'s
    /// `model.safetensors` at commit `71034c5d8bde858ff824298bdedc65515b97d2b9`
    /// (xetHash `f8accece…5122`, 453 864 B), fetched 2026-12-14 anonymously:
    /// `xet-read-token/{sha}` on `huggingface.co`, `v2/reconstructions` on
    /// `cas-server.xethub.hf.co` (saved beside it, signature cut), then the
    /// signed range `bytes=486722-904005` from `us.aws.cdn.hf.co`.
    const REAL_RANGE: &[u8] = include_bytes!("testdata/tiny-random-gpt2.model.safetensors.xorb");
    const REAL_LFS_OID: &str = "8111d5afb0715dbf5a31396d31432cb56370ba23f6650a035ea0fc8a20b4e500";

    fn header(c: usize, scheme: u8, u: usize) -> Vec<u8> {
        let (c, u) = (c as u32, u as u32);
        let mut h = vec![0u8];
        h.extend_from_slice(&c.to_le_bytes()[..3]);
        h.push(scheme);
        h.extend_from_slice(&u.to_le_bytes()[..3]);
        h
    }

    fn lz4(data: &[u8]) -> Vec<u8> {
        let mut enc = lz4_flex::frame::FrameEncoder::new(Vec::new());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    fn bg4_split(data: &[u8]) -> Vec<u8> {
        (0..4)
            .flat_map(|k| data.iter().skip(k).step_by(4).copied())
            .collect()
    }

    fn chunk(scheme: u8, data: &[u8]) -> Vec<u8> {
        let payload = match scheme {
            0 => data.to_vec(),
            1 => lz4(data),
            _ => lz4(&bg4_split(data)),
        };
        let mut out = header(payload.len(), scheme, data.len());
        out.extend(payload);
        out
    }

    fn collect(range: &[u8]) -> Result<Vec<u8>, ChunkError> {
        let mut out = Vec::new();
        for_each_chunk(range, |_, c| {
            out.extend_from_slice(c);
            Ok::<_, ()>(())
        })?
        .unwrap();
        Ok(out)
    }

    #[test]
    fn a_real_xorb_range_decodes_to_the_published_sha256() {
        let mut sha = Sha256::new();
        let (n, total) = for_each_chunk(REAL_RANGE, |_, c| {
            sha.update(c);
            Ok::<_, ()>(())
        })
        .unwrap()
        .unwrap();
        // The reconstruction's one term: chunks 13..21, 453 864 bytes.
        assert_eq!((n, total), (8, 453_864));
        assert_eq!(hex::encode(sha.finalize()), REAL_LFS_OID);
    }

    #[test]
    fn the_piecewise_checker_agrees_with_the_whole_walk() {
        let whole = check_range(REAL_RANGE).unwrap();
        for piece in [1, 7, 8, 4096, 65_537] {
            let mut c = RangeChecker::default();
            for p in REAL_RANGE.chunks(piece) {
                c.feed(p).unwrap();
            }
            assert_eq!(c.finish().unwrap(), whole, "piece {piece}");
        }
        let mut c = RangeChecker::default();
        c.feed(&REAL_RANGE[..REAL_RANGE.len() - 1]).unwrap();
        assert!(c
            .finish()
            .unwrap_err()
            .to_string()
            .contains("inside a chunk"));
        let mut bad = REAL_RANGE.to_vec();
        bad[0] = 1;
        let mut c = RangeChecker::default();
        assert!(c.feed(&bad).unwrap_err().to_string().contains("version 1"));
    }

    #[test]
    fn the_real_header_layout_is_read_as_hf_xet_writes_it() {
        let h: [u8; 8] = REAL_RANGE[..8].try_into().unwrap();
        assert_eq!(
            parse_header(&h).unwrap(),
            ChunkHeader {
                compressed_len: 93_672,
                scheme: Scheme::ByteGrouping4Lz4,
                uncompressed_len: 106_374
            }
        );
    }

    #[test]
    fn the_three_schemes_round_trip_at_every_bg4_remainder() {
        for len in [0, 1, 2, 3, 4, 5, 6, 7, 4096, MAX_CHUNK_SIZE] {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            let range: Vec<u8> = (0..3).flat_map(|s| chunk(s, &data)).collect();
            assert_eq!(collect(&range).unwrap(), data.repeat(3), "len {len}");
        }
        assert_eq!(check_range(&[]).unwrap(), (0, 0));
    }

    #[test]
    fn hostile_headers_are_refused_before_allocating() {
        let refuse = |range: Vec<u8>, needle: &str| {
            let e = check_range(&range).unwrap_err().to_string();
            assert!(e.contains(needle), "{e} lacks {needle}");
        };
        let mut v1 = chunk(0, b"abcd");
        v1[0] = 1;
        refuse(v1, "version 1");
        refuse(header(4, 3, 4), "scheme 3");
        refuse(header(4, 99, 4), "scheme 99");
        refuse(header(4, 0, MAX_CHUNK_SIZE + 1), "uncompressed length");
        refuse(header(MAX_COMPRESSED_SIZE + 1, 1, 4), "compressed length");
        refuse(header(0xFF_FFFF, 0, 4), "compressed length");
        refuse(chunk(0, b"abcd")[..5].to_vec(), "truncated header");
        refuse(header(10, 0, 10), "truncated payload");
        // `XETBLOB`, a whole xorb's footer ident, is not a chunk.
        refuse(b"XETBLOB\0".to_vec(), "version 88");
    }

    #[test]
    fn a_payload_must_decode_to_exactly_its_declared_length() {
        let frame = lz4(b"hello world");
        for declared in [10, 12] {
            let mut c = header(frame.len(), 1, declared);
            c.extend(&frame);
            let e = check_range(&c).unwrap_err().to_string();
            assert!(e.contains("header says"), "{e}");
        }
        let mut none = header(4, 0, 3);
        none.extend(b"abcd");
        assert!(check_range(&none).is_err());
        let mut garbage = header(4, 1, 4);
        garbage.extend(b"abcd");
        // Not a frame: `lz4_flex` yields nothing, which the length check refuses.
        assert!(check_range(&garbage).is_err());
    }

    #[test]
    fn an_lz4_frame_with_a_block_above_256_kib_is_refused() {
        let mut frame = lz4(b"abcdabcd");
        frame[5] = (frame[5] & 0x8F) | (6 << 4);
        let mut c = header(frame.len(), 1, 8);
        c.extend(frame);
        assert!(check_range(&c)
            .unwrap_err()
            .to_string()
            .contains("block size id 6"));
    }

    #[test]
    fn a_legacy_skippable_or_second_lz4_frame_is_refused_before_decoding() {
        let modern = lz4(b"abcdabcd");
        let mut legacy = vec![0x02, 0x21, 0x4C, 0x18];
        legacy.extend(8u32.to_le_bytes());
        legacy.extend(b"abcdabcd");
        let mut skippable = vec![0x50, 0x2A, 0x4D, 0x18];
        skippable.extend(0u32.to_le_bytes());
        for payload in [legacy, skippable, [modern.clone(), modern.clone()].concat()] {
            let mut c = header(payload.len(), 1, 8);
            c.extend(payload);
            assert!(check_range(&c)
                .unwrap_err()
                .to_string()
                .contains("not exactly one LZ4 frame"));
        }
        let mut c = header(modern.len(), 1, 8);
        c.extend(modern);
        assert_eq!(check_range(&c), Ok((1, 8)));
    }

    #[test]
    fn a_range_holds_at_most_8192_chunks() {
        let one = chunk(0, b"x");
        assert_eq!(
            check_range(&one.repeat(MAX_CHUNKS_PER_RANGE)).unwrap().0,
            8192
        );
        assert_eq!(
            check_range(&one.repeat(MAX_CHUNKS_PER_RANGE + 1)),
            Err(ChunkError::TooManyChunks)
        );
    }

    #[test]
    fn the_sink_stops_the_walk_with_its_own_error() {
        let range = [chunk(0, b"a"), chunk(0, b"b")].concat();
        let got = for_each_chunk(&range[..], |i, _| if i == 1 { Err("stop") } else { Ok(()) });
        assert_eq!(got, Ok(Err("stop")));
    }
}
