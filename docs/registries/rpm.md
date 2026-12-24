# RPM / YUM (DNF)

Proxy a YUM/DNF repository and, in `local`/`hybrid` mode, host your own: publish `.rpm` packages and BatleHub regenerates `repodata/`, signing `repomd.xml.asc` with an Ed25519 OpenPGP key when `[registries.repo_signing]` is configured.

## At a glance

| Property | Value |
|---|---|
| **Config type** | `rpm` |
| **Default upstream** | none — set `upstreams` explicitly for proxy/hybrid |
| **Modes** | proxy · local · hybrid |
| **Addressing** | path-addressed |
| **Private publish** | yes — `curl -X PUT … /rpm/upload` |
| **Air gap** | no composed index offline: a signed `repomd.xml` cannot be re-signed here; a held file is served by path |

## Proxy setup

Add a `.repo` file under `/etc/yum.repos.d/`. Replace `<registry>` with your configured registry name:

```ini
# /etc/yum.repos.d/<registry>.repo
[<registry>]
name=<registry>
baseurl=https://batlehub.example.com/proxy/<registry>/rpm
enabled=1
repo_gpgcheck=1
gpgcheck=0
gpgkey=https://batlehub.example.com/proxy/<registry>/rpm/repodata/repomd.xml.key
```

```bash
sudo dnf makecache && sudo dnf install hello
```

For an unsigned **local** repo (no `[registries.repo_signing]` key), set `repo_gpgcheck=0` and omit `gpgkey`.

**Proxy mode** has no BatleHub key — `repodata/repomd.xml.key` is served only for `local`/`hybrid` registries with a `repo_signing` key. In proxy mode BatleHub relays the **upstream** `repodata` (including any `repomd.xml.asc`), so either point `gpgkey` at the **upstream project's** key with `repo_gpgcheck=1`, or set `repo_gpgcheck=0` if you trust the channel.

## Publishing (local / hybrid)

Upload an `.rpm` with a `PUT`; BatleHub regenerates `repodata/` and re-signs `repomd.xml.asc` when a signing key is configured:

```bash
curl -X PUT \
  -H "Authorization: Bearer $BATLEHUB_TOKEN" \
  --data-binary @hello-1.0-1.x86_64.rpm \
  https://batlehub.example.com/proxy/<registry>/rpm/upload
```

Signing requires an Ed25519 OpenPGP key under `[registries.repo_signing]`. Consumers verify it against `…/rpm/repodata/repomd.xml.key` with `repo_gpgcheck=1`.

### Epoch-bearing packages

A package with a non-zero `Epoch:` is stored under its own directory, `packages/<epoch>/<name>-<version>-<release>.<arch>.rpm`; an epoch-0 package keeps `packages/<name>-<version>-<release>.<arch>.rpm`. So `ds-base` at epoch 389 and the Fedora package `389-ds-base` at epoch 0 are two files, and both publish ([RFC 0054](/rfc/0054-rpm-epoch-storage-path)).

Before this layout, an epoch-bearing package was stored as `packages/<epoch>-<name>-….rpm`. After an upgrade, the proxies move those objects in the background, at start and every 15 minutes, and log `rpm epoch migration: <registry>: done, moved <n>` as soon as a registry has nothing left to move. Until then:

- publishing the epoch-0 package that shares the old file name answers `409 … still holds … at its old path; it moves within 15 minutes of the upgrade, retry then`: retry after the `done` line;
- when the migration has set that object aside (the table below), the `409` says `the migration cannot move it; an operator must remove it` instead, and no retry helps;
- the old path still serves the moved package for one release, for clients whose metadata predates the move; in a `hybrid` registry this is answered before the upstream, so an upstream that serves the same `packages/<digits>-<name>….rpm` path is not reached for it while the local package exists;
- a client whose cached metadata names the old path of a package that the epoch-0 name now owns fails on the checksum, and installs nothing. Run `dnf clean metadata && dnf makecache`, and sync a mirror (`reposync`) again.

The gauge `batlehub_rpm_epoch_legacy_objects{registry,state}` counts the objects still at the old layout: `state="pending"` for those a later pass moves, `state="held"` for those set aside. Check both read 0 before upgrading to the release that stops serving the old path.

An object set aside is a pair of storage keys under the registry's local prefix (`local:<registry>/`): the file `packages/<epoch>-<nevra>.rpm` and its record `_index/rpm/<epoch>-<nevra>.json`. Do not delete them in the bucket: the storage router keeps them as database rows over content-addressed blobs other keys may share. Remove a pair with `batlehub-cli rpm-set-aside delete <id> -r <registry>` (`DELETE /api/v1/admin/registries/{registry}/rpm/set-aside/{id}`, `releases:delete` at the instance tier), where `<id>` is the record's path below `_index/rpm/` without `.json`: it deletes the file, then the record, then regenerates `repodata/`, and refuses a package the registry serves or one the migration still moves. Where the remedy below is a republish, publish the same NEVRA again on a registry that allows an overwrite; the next pass moves it. Warnings, after `rpm epoch migration: <registry>:`:

| Log line | Remedy |
| --- | --- |
| `<record> fails check_coordinate (…); left in place` | a name stored before v1.7.0, which the server now refuses: publish the package under a name without `/`, then remove the pair |
| `<record> is unreadable (…); left in place` | a record that is not JSON, damaged or written by hand: remove the pair |
| `the file of <nevra> hashes to <sha>, its record says <sha>; left in place` | a file overwritten without its record (a failed overwrite before the upgrade): republish the version |
| `<record> records <nevra> (epoch <n>), not the package its path names; left in place` | a record edited or copied by hand: publish the package again, then remove the pair |
| `<nevra> is held at both paths with different checksums (…); the new path is kept` | an older replica's publish during a rolling upgrade: compare both with the build's checksum; if the old one is right, republish it; otherwise remove the old pair |
| `the new path of <nevra> (epoch <n>) holds <other>; left in place` | a record edited by hand at the new path: remove the wrong pair |
| `<record> has no blob; left in place` | a file lost outside the migration: publish the version again, and the next pass moves it |
| `<record>: <error>; retried next pass` | a storage error on that object (permissions, archive tier, space); the others still move. Fix the storage, nothing else to do |
| `<record>: the copy took longer than 3600s; retried next pass` | a copy wedged outside its read, which reads nothing for 60 s fails on its own; the others still move |

## Authentication

DNF/YUM reads `username` and `password` directly from the `.repo` file:

```ini
[<registry>]
name=<registry>
baseurl=https://batlehub.example.com/proxy/<registry>/rpm
enabled=1
repo_gpgcheck=0
gpgcheck=0
username=<your-username>
password=<your-token>
```

Alternatively, use `~/.netrc` (DNF and libcurl honour it for HTTP Basic Auth):

```text
machine batlehub.example.com
login <your-username>
password <your-token>
```

## Notes

- `repo_gpgcheck` controls verification of the **repository metadata** signature (`repomd.xml.asc`); `gpgcheck` controls per-package RPM signatures — BatleHub signs the metadata, not the individual packages, so `gpgcheck=0` is expected.
- Publishing requires the registry in `local` or `hybrid` mode — ask your administrator.

## See also

- [Using BatleHub](/use/) — tokens, publishing prerequisites, the CLI
- [Registries overview](/registries/) · [Caching](/guide/caching) · [Access Control](/guide/access-control)
