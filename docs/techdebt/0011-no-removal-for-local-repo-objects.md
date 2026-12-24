# TD-0011 — No supported removal of a local repo object

| | |
| --- | --- |
| **Status** | Paid for rpm (PR #516); open for deb, apk and pacman |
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

## What was paid

For rpm, the case this entry was found on:
`DELETE /api/v1/admin/registries/{registry}/rpm/set-aside/{id}` and
`batlehub-cli rpm-set-aside delete` (`rpm_set_aside.rs`). It deletes a
pair only when the migration would set it aside: an unreadable record, a name
`check_coordinate` refuses, a record naming another package than its path, or
a legacy object `movable` refuses. A package the registry serves, or a
legacy object a later pass moves, is a `409`. It deletes through the storage
router, file then record, then regenerates `repodata/`, and records a
`delete` audit event. The verb is `releases:delete` at the instance tier, as
`bulk_delete`: `role:user` holds it on the registry tier for its own packages,
and this route checks no owner.

## What is still owed

A general removal of a deb, apk or pacman package, or of an rpm the registry
serves. These kinds write no version row, so a removal records no tombstone,
and [RFC 0016](/rfc/0016-retention-and-the-permanence-of-a-published-name)
makes a deleted coordinate permanently spent. That needs an RFC first.
