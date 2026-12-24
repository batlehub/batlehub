# TD-0011 — No supported removal of a local repo object

| | |
| --- | --- |
| **Status** | Open |
| **Found** | 2026-12-21, by the review of PR #510 ([RFC 0054](/rfc/0054-rpm-epoch-storage-path) §6.3) |
| **Area** | `crates/web/src/handlers/proxy/repo/` (the deb, rpm, apk and pacman layouts) |

## What was observed

The RFC 0054 migration sets aside a legacy RPM it cannot move (a pre-v1.7.0
`/` name, a hand-edited record, a file that does not hash to its record) and
the rule-5 `409` then tells the publisher that an operator must remove it.
No route or CLI command removes a file or a record of a repo-layout
registry, and the storage backend cannot be edited by hand:
`initialize_storage` always wraps it in the deduplicating storage router, so
`local:<registry>/packages/<epoch>-<nevra>.rpm` is a database row over a
`blob/<sha256>` object that other keys may share. Deleting that object
breaks every key with the same bytes; the row stays.

## What holds it today

A republish of the same NEVRA, on a registry that allows an overwrite,
replaces a held pair whose file is lost or does not hash to its record; the
next pass moves it. A pair whose name or record is wrong has no remedy but
a database edit of the router's rows.

## What would retire it

An admin route (and `batlehub-cli` command) that deletes one repo-layout
package through the storage router, file then record, and ends with the
kind's repodata regeneration (`regenerate_until_settled`). The rpm registry
page and the rule-5 `409` then point at it.
