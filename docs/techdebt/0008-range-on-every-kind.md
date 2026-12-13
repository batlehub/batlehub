# TD-0008 — `Range` answers on one kind only

| | |
| --- | --- |
| **Status** | Open (takes effect when RFC 0058 phase 3 lands) |
| **Found** | 2026-12-13, resolving [RFC 0058](/rfc/0058-huggingface-hub) §14 q4 |
| **Area** | `crates/web/src/handlers/proxy/common.rs` (`proxy_stream` and the artifact responses), `perf/k6/soak_arms.js` |

## What was observed

No artifact route answers `Range` today: a client that loses the link at
1.5 GB of a 1.7 GB `jetbrains` or `generic` archive starts again from zero.
RFC 0058 adds `Range` to the shared code in `common.rs`, because a model
shard of tens of GiB cannot be served without it, but turns it on for the
`huggingface` kind only. Every other kind keeps answering `200` with the
whole body, while the same code could answer `206`.

It was kept to one kind on purpose: enabling it everywhere changes the
answer of every artifact route at once, and no soak arm has yet sent a
ranged read to any of them.

## What holds it today

Nothing: the client retries the whole file. The fill already resumes
against the *upstream* (RFC 0048-bis); this debt is about the client side
only.

## What would retire it

1. Add ranged reads (a suffix range, a middle range, one past the end) to
   every arm of `perf/k6/soak_arms.js` and run `soak.sh` across them.
2. Lift the `huggingface`-only condition in `common.rs` once that run is
   green, and give each kind's integration suite one `206` case.
3. Prove it on the two kinds that motivated it with a real client resuming
   a download (`jetbrains`, `generic`) in their heavy phase.
