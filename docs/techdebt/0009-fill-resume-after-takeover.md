# TD-0009 — A fill taken over restarts from zero

| | |
| --- | --- |
| **Status** | Open |
| **Found** | 2026-12-13, in the last review of [RFC 0058](/rfc/0058-huggingface-hub) (§14 q35) |
| **Area** | `crates/core/src/services/proxy/fill.rs` (takeover, RFC 0048-bis R4) |

## What was observed

When a replica dies mid-fill, the replica that takes the lease over deletes
the dead fill's segments and fetches the file again from its first byte
(`fill.rs`, the `R4: restart from zero` branch, counted by
`batlehub_proxy_fill_takeovers_total`). The drop path of a fill deletes its
segments too.

For the kinds RFC 0048-bis was written against, a file is at most a few
GiB and the refetch is cheap. RFC 0058 brings files of up to 50 GB over
HTTP: a rolling deploy during a cold pull of a large model refetches every
in-flight file, tens or hundreds of GiB of upstream traffic counted against
the Hub's rate limits.

## What holds it today

Nothing: RFC 0058 §10.2 states the cost. Resume against the *upstream*
within one replica (RFC 0058 §5.3 L2) does not cover a takeover, because
the new replica has no hasher state for the bytes already written.

## What would retire it

1. On takeover, read back and hash the committed segments of the dead fill
   (a storage read, no upstream traffic) instead of deleting them.
2. Resume the upstream at that offset with the L2 machinery (`Range` and
   `If-Range` on the validator the dead fill recorded), and restart from
   zero only when the validator no longer matches.
3. A fill test that kills the holder at a segment boundary and asserts no
   byte before it is fetched again, and the RFC 0058 soak arm counting
   upstream bytes across a replica restart.
