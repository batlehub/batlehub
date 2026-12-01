# ADR-0001 — Limits accepted in the code

| | |
| --- | --- |
| **Status** | Accepted |
| **Date** | 2026-11-30 |
| **Context** | The `shortcut:` sweep of [TD-0007](/techdebt/0007-shortcut-ledger) |

## Context

A `shortcut:` comment marks a simplification and names the trigger that would
make it worth revisiting. Nine of the 41 found on 2026-11-30 named no trigger,
because none exists: the limit is the intended behaviour. A marker that will
never fire reads as debt to the next person and gets reopened. So each one is
recorded here as a decision, and the comment in the code now states the
behaviour and points at its section.

Each section says what the code does, why that is the right trade, and what it
costs. A section is reopened only by a new fact that contradicts its "why".

## 1. One document fetch per JDK entry

`cli/src/cli/mise.rs`, `mise-java` bundle preparation.

**Decision.** The CLI fetches the JVM release document once per JDK entry in a
bundle request. **Why.** A bundle carries a handful of JDKs; batching would
need a server endpoint for a loop of five. **Cost.** A few extra requests per
bundle build.

## 2. A chart with every dependency skipped prints no note

`cli/src/local/suggest.rs`, helm suggestions.

**Decision.** The "not proxied" note is attached to each registry the
suggestion emits. **Why.** A chart whose dependencies are all skipped
(`oci://`, aliases, `file://`) needs no registry, so nothing is emitted for it
to carry. **Cost.** For such a chart the CLI says nothing rather than
explaining why.

## 3. `why` against a pre-RFC 0040 server smears the TUI

`cli/src/tui/mod.rs`, `show_why`.

**Decision.** Against a server older than RFC 0040, the renderer's warning
goes to stderr and smears the screen until the next full redraw. **Why.**
Pre-0040 servers are out of support; routing that warning into the TUI would
add a code path for a configuration nobody should run. **Cost.** A cosmetic
glitch on an unsupported server.

## 4. The oldest day of the security stats may be partly purged

`crates/adapters/src/db/security_daily.rs`.

**Decision.** The oldest day still present in the access log is counted even
if the purge removed part of it. **Why.** `upsert_events` keeps the larger of
the stored and the recounted value, so a partial day never lowers a count that
was complete when first written. **Cost.** None in practice.

## 5. The in-memory package store uses access time as cache time

`crates/adapters/src/in_memory/package_repo.rs`.

**Decision.** The test double reports the most recently *accessed* version
where Postgres reports the most recently cached one. **Why.** The in-memory
store keeps no cache time, and the tests that read this field assert ordering,
which access time gives. **Cost.** None outside tests.

## 6. Each process holds its own copy of a helm index

`crates/adapters/src/registry/helm/client.rs`, `index_within`.

**Decision.** The parsed upstream index is cached per process; replicas may
disagree for up to `MISS_REFRESH`. **Why.** A shared copy (Redis) would make
replicas agree exactly at the cost of a network hop and a serialised multi-MB
document on every read. Helm clients already tolerate an index that is minutes
old. **Cost.** Two replicas may briefly list different latest versions.

## 7. A `401` turned from a `403` keeps the refusal reason in its body

`crates/web/src/middleware/auth.rs`, `challenge_anonymous`.

**Decision.** When an anonymous refusal becomes `401` + `WWW-Authenticate`, the
JSON body rendered for the `403` is kept, reason included. **Why.** git, NuGet
and Maven read the status and the challenge, never the body; rewriting it means
an `EitherBody` middleware on every response. The reason names the rule, not
the resource's contents, and an anonymous caller already gets it on the `403`
path. **Cost.** A `401` whose body says why access would be refused.

## 8. The `proxy` config section is opaque to the change report

`server/src/hot_config.rs`.

**Decision.** `proxy` settings are read by the builder into the HTTP clients
and scanners, so the hot-reload change report cannot show a field-level diff
for them. **Why.** Surfacing them would mean exposing client internals as
fields only for the report. The heavy suite (RFC 0037 §6.6) observes them end
to end. **Cost.** The reload report names the section, not the field.

## 9. The moving-refs panel renders nothing on its first load

`ui/src/components/package/MovingRefsPanel.vue`.

**Decision.** The panel shows nothing until the first answer. **Why.** Only
the endpoint's `404` says whether the registry is a forge at all; showing a
loading state first would flash a card on every non-forge package page.
**Cost.** On a forge, the card appears once the refs arrive rather than as a
placeholder.
