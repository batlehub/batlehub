# RFC 0053 — mise: coexisting with a platform `MISE_URL_REPLACEMENTS`

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Draft                                                        |
| Short       | mise bootstrap rules                                         |
| Settles     | What `batlehub-cli setup` does when the platform already sets `MISE_URL_REPLACEMENTS` to reach this same server |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-11-28                                                    |
| Supersedes  | —                                                             |
| Touches     | `cli/src/api/client_setup.rs` (the mise conflict check; the mise target's `env` exports), `cli/src/cli/setup.rs` (the `setup` lines), `cli/tests/integration.rs`, docs (`use/mise.md`, `use/cli.md`, `guide/` workspace notes) |
| Risk        | low — §7 (the CLI only widens a variable whose every rule already points at its own server) |

---

## 1. Summary

A Che workspace platform has to set `MISE_URL_REPLACEMENTS` before
`batlehub-cli` exists, because mise installs the CLI and mise's own version
listings need a rule to reach BatleHub. That variable then shadows everything
`setup apply` writes: mise takes the whole `url_replacements` table from its
highest-priority source, and an environment variable outranks every file. So
`setup apply` reports a conflict and writes no mise rules at all, and none of
the 13 rules it knows how to generate ever applies.

This RFC lets the CLI recognise a **bootstrap** variable, one whose every rule
rewrites to this CLI's own server, and treat it as part of its own table rather
than as a conflict. `setup env` then exports `MISE_URL_REPLACEMENTS` with the
bootstrap rules and the generated ones merged, so every shell that sources
`env.sh` gets the full table. A variable that points anywhere else is still a
conflict, as today.

### Before / after

```text
# Before, in a weebo-si workspace
$ batlehub-cli setup apply --only mise
warning: mise: conflict, skipped — $MISE_URL_REPLACEMENTS is set and overrides /home/user/.config/mise/conf.d/batlehub.toml

# After
$ batlehub-cli setup apply --only mise
mise: $MISE_URL_REPLACEMENTS is a bootstrap for this server (1 rule); `setup env` exports it merged with 13 rules
$ eval "$(batlehub-cli setup env)"
$ mise exec github:junegunn/fzf@latest -- fzf --version    # through the github registry
```

```mermaid
flowchart TD
    V{"MISE_URL_REPLACEMENTS set?"} -- "no" --> F["write conf.d/batlehub.toml (today)"]
    V -- "yes" --> P{"every rule rewrites to this server?"}
    P -- "no" --> C["conflict, skipped (today)"]
    P -- "yes" --> M["merge: generated rules, then the bootstrap's<br/>setup env exports the merged variable"]
```

## 2. Motivation

1. **No mise rule applies in a weebo-si workspace** (relevé 2026-11-28): the
   platform sets
   `MISE_URL_REPLACEMENTS={"https://mise-versions.jdx.dev/": "https://pkg.weebo.poc/proxy/mise-versions/generic/"}`
   in every container, and `setup apply --only mise` skips mise entirely
   (`client_setup.rs`, the `TargetId::Mise` arm of the conflict check, which
   returns on `var(&["MISE_URL_REPLACEMENTS"])` before anything else).
2. **The variable cannot simply go away.** mise installs the CLI, and mise's
   listing host (`mise-versions.jdx.dev`) must already resolve through BatleHub
   when it does.
3. **RFC 0052 depends on it.** The attestation rule is one more mise rule; in a
   workspace where no mise rule applies, it would not apply either.

## 3. Goals / non-goals

**Goals**

- A shell in a workspace whose platform sets a bootstrap variable gets every
  rule `setup` would have written.
- A variable the CLI does not recognise is never overwritten or widened.

**Non-goals**

- **Processes that never source `env.sh`** (the IDE's tasks, a `postStart`
  command). They see the platform's variable only. §4.4 tells the platform how
  to scope its variable so they get the file instead; the CLI cannot reach a
  process environment it did not start.
- **Merging with a project `mise.toml` that sets `url_replacements`.** That
  conflict stays as it is (`use/mise.md`): the file is the user's.
- **Changing mise.** mise's precedence is what it is; the design works with it.

## 4. User-facing design

### 4.1 Configuration

Nothing to configure. A variable is a bootstrap when it parses as a JSON object
whose every **replacement** is an `https://` URL on this CLI's server host or on
the host of one of its registries' `public_url` (from `GET /api/v1/registries`).
The keys (the patterns) are not judged: what matters is where traffic goes, and
it goes to this server.

### 4.2 Behaviour rules

1. **No variable:** unchanged. `setup apply` writes `conf.d/batlehub.toml`.
2. **A variable that is not a bootstrap** (unparseable, or one replacement
   elsewhere): unchanged. `conflict, skipped`, with the host that disqualified
   it named in the line.
3. **A bootstrap variable:**
   - `setup apply` writes `conf.d/batlehub.toml` anyway, so the table is in
     place for a process started without the variable, and reports the
     bootstrap instead of a conflict.
   - The mise target's `env` gains `MISE_URL_REPLACEMENTS` = the generated rules
     in `setup`'s order, then each bootstrap rule whose pattern is not already a
     generated key. mise applies the first rule that matches, so the generated
     rules, which are more specific, come first.
   - A bootstrap rule whose pattern equals a generated key but whose replacement
     differs is dropped from the merge and named in a note: the server's own
     description of its registries wins over a copy taken before the CLI ran.
4. `setup env` prints the export like `RUSTUP_DIST_SERVER` (sh and fish
   quoting already exist). Re-running it is idempotent: the merge reads the
   **platform's** value, recorded on `env.sh`'s marker line by `apply`, not the
   exported one, so it never merges its own output into itself, and a rule the
   server stopped generating does not survive as a "bootstrap" rule.
5. `setup remove --only mise` deletes the file and the export; the platform's
   variable is untouched.

### 4.3 Validation

No server configuration. The CLI's own checks: a bootstrap whose merged JSON
would exceed 32 KiB is reported and not exported (an environment variable that
size breaks some shells); an unparseable variable is rule 2.

### 4.4 API surface

None on the server. The guidance for platforms, in `guide/`: set the bootstrap
variable for the command that installs the CLI rather than in the container's
environment (`MISE_URL_REPLACEMENTS=… mise install …`), so processes that never
source `env.sh` read `conf.d/batlehub.toml`, and keep the container-wide
variable only where that is not possible.

### 4.5 Mocks

`setup apply`, bootstrap recognised (exit 0):

```text
mise: $MISE_URL_REPLACEMENTS is a bootstrap for this server (1 rule)
mise: wrote ~/.config/mise/conf.d/batlehub.toml (13 rules); `eval "$(batlehub-cli setup env)"` exports them merged
```

`setup apply`, not a bootstrap (exit 0, today's line with the reason):

```text
warning: mise: conflict, skipped — $MISE_URL_REPLACEMENTS rewrites to mirror.corp.example, which is not this server; it overrides ~/.config/mise/conf.d/batlehub.toml
```

`setup env` (sh):

```text
export MISE_URL_REPLACEMENTS='{"regex:^https://mise-java\\.jdx\\.dev/(.+)":"https://pkg.weebo.poc/proxy/mise-java/mise-java/$1",…,"https://mise-versions.jdx.dev/":"https://pkg.weebo.poc/proxy/mise-versions/generic/"}'
```

A differing duplicate (note, exit 0):

```text
note: mise: the bootstrap's rule for https://mise-versions.jdx.dev/ differs from this server's; using the server's
```

## 5. Architecture

### 5.1 Why an export and not a file

mise reads the variable before any file and keeps one table. Only something that
sets the variable can change the table a shell sees, and `env.sh` is the one
place the CLI already sets variables for every shell (RFC 0038). The file is
still written, for the processes rule 4.4 lets read it.

### 5.2 The invariant

Because the CLI widens a variable only when every replacement in it already
points at this server, and puts its own rules first, the merged table sends no
request anywhere the platform's variable or the CLI's file would not have sent
it.

## 6. Detailed design

### 6.1 `cli/src/api/client_setup.rs`

The `TargetId::Mise` conflict arm returns a new `Bootstrap(rules)` outcome
instead of a conflict when rule 4.1 holds. The plan's `env` for the mise target
carries the merged variable. The platform value is recorded on `env.sh`'s
marker line, the CLI's existing convention ("there is no state file: the marker
line carries …", `client_setup.rs` module docs), so rule 4.2.4 can tell it from
the exported one.

### 6.2 `cli/src/cli/setup.rs`

The two lines of §4.5 and the note.

### 6.P Proof against a real client

mise 2026.11.12, a new `tests/heavy/closed_world.sh mise-bootstrap` phase that
sets the weebo-si variable in the client environment:

1. `setup apply --only mise` exits 0 and prints the bootstrap line; the file is
   written.
2. In a shell that ran `eval "$(batlehub-cli setup env)"`, `mise exec
   github:junegunn/fzf@<pinned> -- fzf --version` exits 0 and the wire
   transcript shows the archive through the `github` registry.
3. **Refusal:** with the variable pointing at an outside host,
   `setup apply` prints the conflict line and writes nothing; `setup env`
   exports no `MISE_URL_REPLACEMENTS`.
4. Running `setup env` twice yields byte-identical output.

## 7. Security

**Rating: low.** The CLI writes only to the user's own files and environment,
and only widens a variable that already routes everything to its server.

| STRIDE | Threat | Mitigation | Enforced by | Residual |
| --- | --- | --- | --- | --- |
| Tampering | A crafted variable makes the CLI export rules to an outside host | only replacements on this server's hosts qualify; the generated rules come from the server | the bootstrap check; `outside_host_is_a_conflict` | none |
| Tampering | Shell injection through the exported JSON | the existing single-quote escaping of `env.sh` (`exports_of` round-trips it) | `merged_export_round_trips` | none |
| Spoofing | A bootstrap rule shadows a generated one | generated rules first; a differing duplicate is dropped with a note | `generated_rules_win_on_duplicate` | none |
| Denial of service | An oversized variable breaks shells | the 32 KiB bound | `oversized_merge_is_not_exported` | none |

## 8. Supply chain

No new dependency: `serde_json` is already the CLI's.

## 9. Data and privacy

`env.sh`'s marker line gains the platform's variable, which holds URLs only.
No personal datum.

## 10. Operability

`setup status` shows the mise target as `bootstrap (merged)`. A failure to
parse the variable degrades to today's conflict, never to an export.

## 11. Other concerns

- **Accessibility, i18n**: CLI lines in English, like the rest of `setup`.
- **Compliance, licensing**: none.
- **Docs**: `use/mise.md` (bootstrap variables), `use/cli.md` (`setup env`),
  `guide/` (the platform guidance of §4.4).

## 12. Alternatives considered

- **A: export only, no recognition.** `setup env` always exports a merged
  variable when one is set. Rejected: it would widen a variable pointing at
  another mirror, sending the user's traffic somewhere they did not choose.
- **B: the platform stops setting the variable once the CLI ran.** Kept as the
  guidance of §4.4, not as the mechanism: it needs a platform change the CLI
  cannot make, and processes started before the CLI ran still need the variable.
- **C as the weebo-si todo phrased it: a variable the CLI may replace.** This
  RFC is C, made precise: "may replace" becomes "may extend, and only when
  every rule already points here".

## 13. Rollout and compatibility

CLI-only. A workspace without the variable sees no change. A workspace with a
bootstrap gets the merged table after `setup apply` and the next shell start.
Older CLIs keep reporting the conflict.

## 14. Test plan

- Unit: bootstrap detection (server host, a registry `public_url` host, an
  outside host, unparseable); merge order; duplicate handling; the size bound;
  idempotence of `setup env`.
- CLI integration: `setup apply` and `setup env` against the in-memory server
  with the variable set.
- Heavy: §6.P.

## 15. Decisions and open questions

### Resolved

None yet.

### Still open

1. **Write `conf.d/batlehub.toml` as well in the bootstrap case?**
   Recommendation: yes (rule 4.2.3), so a process started without the variable
   gets the table; it costs one file the variable shadows elsewhere.
2. **Which wins on a duplicate pattern, the server's rule or the platform's?**
   Recommendation: the server's, with a note (rule 4.2.3).

## 16. Implementation phases

1. Detection, merge, export, lines, unit and CLI tests, docs.
2. The heavy phase.
