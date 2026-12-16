# TD-0010 — The Xet file pass is bound by one core of SHA-256

| | |
| --- | --- |
| **Status** | Open |
| **Found** | 2026-12-16, by case 26 of `tests/heavy/huggingface.sh` on PR #490 ([RFC 0058](/rfc/0058-huggingface-hub) §5.4.2) |
| **Area** | `crates/core/src/services/proxy/huggingface_xet_pass.rs` (the file pass, I2) |

## What was observed

I2 withholds the ranges holding a Xet file's last term until the file pass
has hashed the whole reconstructed file with SHA-256 and found the tree's
`lfs.oid`. SHA-256 cannot be split: one core hashes the whole file, in
order. The client fetches xorb ranges in parallel, so once it is faster
than that core the pass falls behind, and the gap grows with the file:
the last term waits about `size × (1/hash_rate − 1/client_rate)`.

A hold answers `503` after 240 s, and `hf_xet` retries it: 5xx is
transient, 5 retries with a 3 s base backoff (3, 9, 27, 81, 243 s, times a
uniform jitter in [0, 1)), so a range gives up after six holds, about 24
to 30 min (xet-core `499541e6`, `retry_wrapper.rs:557-592`,
`xet_runtime/src/config/groups/client.rs:12-31`). Before that the download
is only slow; past it, a correct file fails.

Measured on 2026-12-16 (this pod, no SHA-NI; 64 KiB chunks):

| | SHA-256 | LZ4 frame decode |
| --- | --- | --- |
| `release` | 192 MB/s | 6 312 MB/s |
| `dev` (the heavy suites run the server under `cargo llvm-cov`) | 23 MB/s | 168 MB/s |
| `dev`, `sha2` and `lz4_flex` at `opt-level = 3` | 208 MB/s | 186 MB/s |

Case 26 (20 GB, `HF_XET_HIGH_PERFORMANCE=1`) in CI on `37d38e0d`: the
client downloaded at about 33 MB/s, the pass hashed at about 27 MB/s, and
the last term waited 246 789 ms, once answered `503`, against the 120 s
bound. In production, a 100 GB file pulled at 1 GB/s from a replica
without SHA-NI waits about 430 s on its last term (two holds); a 500 GB
file, about 2 150 s, past the retry budget.

## What holds it today

The claim of RFC 0058 §5.4.2, that the wait stays under the client's
300 s read timeout, holds only while the client is slower than one core
of SHA-256 on the replica running the pass. CPUs with SHA-NI hash in the
GB/s range and push that bound past most links; nothing checks for it.

## What other implementations do

Read on 2026-12-16 (sources in the links; open-source code at the cited
commits).

- **`hf_xet` itself checks no hash on download**: only that every chunk
  decompresses to its header's length and every term to its
  `unpacked_length`, retried on a mismatch (xet-core `499541e6`,
  `cas_client/remote_client.rs:1041-1196`, `xorb_chunk_format.rs:180-184`;
  the [download protocol](https://huggingface.co/docs/xet/en/download-protocol)
  asks for nothing more). `huggingface_hub` hashes a file only to compare
  one already on disk with the etag (`file_download.py:610-625`). The file
  pass is the only content check between the Hub and the user's disk.
- **The Hub binds `lfs.oid` to the Xet hash on the uploader's word.** The
  CAS checks a xorb's hash against its body and a shard's terms; the
  SHA-256 of a file is computed by the uploading client, optional, and
  carried in the shard (`metadata_shard/file_structs.rs:309`,
  `file_cleaner.rs:22-31`; [upload protocol](https://huggingface.co/docs/xet/en/upload-protocol)
  §5). No source says the Hub recomputes it.
- **The Xet file hash can be computed in parallel.** Chunk hashes are keyed
  BLAKE3 of each chunk alone; the file hash is a content-defined Merkle
  tree over them, and adjacent sub-trees merge in O(log n)
  (`merklehash/aggregated_hashes.rs:125-195`,
  `merkle_hash_subtree.rs:601-611`).
- **JFrog Artifactory** speaks Xet natively (remote repositories, 7.111.1+),
  caching the ranges clients request; no hash check is documented, and its
  docs tell clients to raise `HF_HUB_DOWNLOAD_TIMEOUT` to 24 h
  ([docs](https://docs.jfrog.com/artifactory/docs/hugging-face-repositories)).
- **Sonatype Nexus, Cloudsmith, hf-mirror.com** do not speak Xet: clients
  set `HF_HUB_DISABLE_XET=1`
  ([Nexus](https://help.sonatype.com/en/configure-hugging-face-with-nexus.html),
  [Cloudsmith](https://docs.cloudsmith.com/formats/hugging-face-repository),
  [hf-mirror](https://hf-mirror.com/)). No content check is documented.
- **Olah** (`ae5f4e3a`) serves a Xet file as one HTTP download from the
  Hub's bridge URL and lets files ≥ 50 GiB bypass it; it keeps a CRC32 per
  1 MiB block of what it received, which catches disk corruption only
  (`src/olah/proxy/xet.py:8-15`, `src/olah/cache/olah_cache.py:22-26`).
- **Pulp** (`pulp_hugging_face` `c3cc5777`) has no Xet support and passes
  no upstream digest to pulpcore, so what it stores is not checked against
  the Hub.

No other implementation verifies the bytes it serves against the Hub's
digests; BatleHub's I2 is stricter than all of them, and this debt is the
price of that.

## What would retire it

**Decided 2026-12-16: candidate 1**, through an RFC 0058 amendment.
The candidates as they were weighed:

1. **Verify the Xet file hash instead of SHA-256 for I2.** It is published
   by the same tree document as `lfs.oid` (`xetHash`), names the bytes the
   CAS serves, and hashes on every core: the pass would no longer bound
   the client. What it gives up: a file whose uploader declared a
   SHA-256 that does not match its bytes is no longer caught, a check the
   Hub itself does not make. Keeping SHA-256 as an after-the-fact audit
   (it purges and marks the file failed, as the residual of §14 q40 does)
   would keep that signal without holding the client on it.
2. **Pace instead of hold**: serve the file's earlier ranges no faster
   than the pass hashes, so the client reaches the last term when the
   pass does and no hold reaches the 240 s deadline; it removes the
   `503`s and the retries, not the ceiling.
3. **Document the CPU** a replica serving Xet needs (SHA-NI) and export
   the pass rate as a gauge, so the operator sees the ceiling before a
   user does.

The heavy suites measure the `dev` build, where SHA-256 runs at 23 MB/s:
`opt-level = 3` for `sha2` and `lz4_flex` in `[profile.dev.package]`
brings case 26 back to the release rate, whichever candidate is taken.
