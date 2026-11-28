# RFC 0053 — mise: a platform's bootstrap rule belongs in system config

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Accepted — last review integrated 2026-11-28; not yet implemented |
| Short       | mise bootstrap rules                                         |
| Settles     | Where a workspace platform puts the mise rule it needs before `batlehub-cli setup` has run, so that `setup`'s rules still apply afterwards |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-11-28                                                    |
| Supersedes  | —                                                             |
| Touches     | `cli/src/api/client_setup.rs` (the mise conflict line names the fix when the variable points at this server; a warning when the table has no `mise-versions` rule), docs (`use/mise.md`, `guide/` workspace platforms), `tests/heavy/closed_world.sh`, `.github/workflows/test.yaml` |
| Risk        | low — §7 (one changed CLI message, one warning, documentation) |

---

## 1. Summary

A Che workspace platform needs a mise rule before `batlehub-cli` exists:
mise installs the CLI, and mise's version listings on `mise-versions.jdx.dev`
must already resolve through BatleHub when it does. weebo-si sets that rule as
`MISE_URL_REPLACEMENTS` in every container. That variable then shadows
everything `setup apply` writes, because mise takes the whole `url_replacements`
table from one source and the variable outranks every file; `setup` reports a
conflict and no rule it generates ever applies.

This RFC moves the platform's rule to mise's **system** config,
`/etc/mise/conf.d/`, which has the lowest precedence. Before `setup apply` it is
the only table, enough to install the CLI; afterwards `setup`'s own file
replaces it whole. Every process reads it, shell or not. BatleHub changes one
message: when the variable points at this same server, `setup apply` names this
fix instead of a bare conflict.

### Before / after

```toml
# Before — Che-wide container env (weebo-si 2.argo/helm/che/sub/values.yaml)
MISE_URL_REPLACEMENTS = '{"https://mise-versions.jdx.dev/": "https://pkg.weebo.poc/proxy/mise-versions/generic/"}'

# After — /etc/mise/conf.d/00-bootstrap.toml (a Che auto-mounted ConfigMap, or the image)
[settings.url_replacements]
"https://mise-versions.jdx.dev/" = "https://pkg.weebo.poc/proxy/mise-versions/mise-versions/"
```

```mermaid
flowchart TD
    S["/etc/mise/conf.d/00-bootstrap.toml<br/>(system, lowest precedence)"] --> T{"~/.config/mise/conf.d/batlehub.toml exists?"}
    T -- "no: fresh workspace" --> A["mise uses the bootstrap table<br/>installs batlehub-cli"]
    T -- "yes: setup apply ran" --> B["mise uses setup's table, whole<br/>(every generated rule)"]
```

## 2. Motivation

1. **No `setup` rule applies in a weebo-si workspace** (survey of 2026-11-28):
   `setup apply --only mise` prints `mise: conflict, skipped —
   $MISE_URL_REPLACEMENTS is set and overrides …/conf.d/batlehub.toml`
   (`client_setup.rs`, the `TargetId::Mise` arm of the conflict check, which
   returns on the variable before anything else).
2. **RFC 0052 depends on it.** The attestation rule is one more `setup` rule; it
   would not apply either.
3. **The variable cannot simply be dropped**: weebo-si's own comment
   (`2.helm/user-app/templates/batlehub-client.yaml`) keeps it because mise
   installs the CLI.

## 3. Goals / non-goals

**Goals**

- A workspace gets every rule `setup` generates, in every process, once `setup
  apply` has run, and can install the CLI before that.
- No BatleHub code path that merges, rewrites or exports a platform's rules.

**Non-goals**

- **Merging the variable into `setup`'s table** (the first draft of this RFC).
  §12 records why it was dropped.
- **A project `mise.toml` that sets `url_replacements`.** That stays the user's
  file and the conflict `use/mise.md` already documents.
- **Changing mise.**

## 4. User-facing design

### 4.1 Configuration

For a platform, documented in `guide/`:

- Put the bootstrap rule in `/etc/mise/conf.d/00-bootstrap.toml` (any name
  under `/etc/mise/conf.d/`, or under `MISE_SYSTEM_CONFIG_DIR`), not in
  `MISE_URL_REPLACEMENTS`. On Che, an auto-mounted ConfigMap with its mount path
  set to `/etc/mise/conf.d` does it without rebuilding the image.
- Point it at a **typed `mise-versions` registry** (RFC 0043) rather than a
  `generic` mirror of `mise-versions.jdx.dev`: the typed kind filters blocked
  versions and answers `503` on `api/github/*`, so mise asks GitHub through the
  rules instead of trusting a mirrored answer
  (`handlers/proxy/mise_versions.rs`, RFC 0043 decision 5).
- If an image build installs the CLI with mise, set the variable on that one
  build step only.

### 4.2 Behaviour rules

1. mise's precedence does the work: `[settings]` merge per setting, so
   `url_replacements` comes whole from the highest-precedence source, and system
   config is the lowest (mise 2026.11.12, `docs/configuration.md`, "How each
   section merges" and "Global and system config").
2. `setup` does not read `/etc/mise` (`mise_other_settings` reads the global
   directory only), so a system bootstrap file is not a conflict, and `setup`
   writes `~/.config/mise/conf.d/batlehub.toml` as usual.
3. `setup`'s table must carry its own `mise-versions.jdx.dev` rule, or listings
   stop resolving once it replaces the bootstrap. It does whenever the server
   has a `mise-versions` registry, typed or `generic` with that upstream
   (`services/mise_wire.rs`). `setup` warns when it writes a mise table without
   one.
4. **The one changed message.** When `MISE_URL_REPLACEMENTS` parses as a JSON
   object and every replacement in it starts with this server's base URL
   (the string `base_url` in `client_setup.rs` already validates), the conflict
   line names the fix. Any other variable keeps today's line. The outcome is
   unchanged: skipped, exit 6.

### 4.3 Validation

None on the server. Rule 3's warning is the CLI's.

### 4.4 API surface

None.

### 4.5 Mocks

`setup apply`, the variable points at this server (exit 6):

```text
warning: mise: conflict, skipped — $MISE_URL_REPLACEMENTS points at this server but overrides /home/user/.config/mise/conf.d/batlehub.toml; move its rules to /etc/mise/conf.d/ and unset it (https://batlehub.dev/guide/workspaces#mise-bootstrap)
```

Any other variable (exit 6, today's line):

```text
warning: mise: conflict, skipped — $MISE_URL_REPLACEMENTS is set and overrides /home/user/.config/mise/conf.d/batlehub.toml
```

No `mise-versions` registry on the server (the file is written; exit 6, as for
every `setup` warning):

```text
warning: mise: the server has no mise-versions registry; once this file is in place mise lists versions from mise-versions.jdx.dev directly
```

## 5. Architecture

### 5.1 The invariant

Because system config has the lowest precedence and `setup` writes a
higher-precedence file, the platform's rule can never shadow `setup`'s, and
`setup` never needs to read it. BatleHub writes nothing it did not generate.

## 6. Detailed design

### 6.1 `cli/src/api/client_setup.rs`

In the `TargetId::Mise` arm, the variable's reason string gains the fix when
every replacement passes the prefix check against `base_url`; a JSON parse
failure keeps today's string. Rule 3's warning is emitted where the mise block
is built.

### 6.P Proof against a real client

mise ≥ 2026.11.12, a `tests/heavy/closed_world.sh` phase `mise-bootstrap`
(registered in `PHASES` and in `test.yaml`), with the bootstrap file under a
`MISE_SYSTEM_CONFIG_DIR` the phase creates:

1. Before `setup apply`, `mise ls-remote node` exits 0 and the wire transcript
   shows `GET /proxy/mise-versions-*/…`: the bootstrap rule is live.
2. After `setup apply --yes`, `mise exec github:junegunn/fzf@<pinned> -- fzf
   --version` exits 0 and the transcript shows the archive through the `github`
   registry: `setup`'s table replaced the bootstrap one.
3. **Refusal:** with the rule set in `MISE_URL_REPLACEMENTS` instead, `setup
   apply` exits 6 with §4.5's first line and writes no mise file.

## 7. Security

**Rating: low.** One message changes; the CLI parses the variable only to pick
which message to print, and writes nothing from it. The documentation steers
platforms to the typed `mise-versions` kind, which closes a path RFC 0052's
review found: a `generic` mirror of that host serves mise-versions'
`api/github/*` answers, including a "no attestations" that mise trusts when
GitHub is not rerouted.

## 8. Supply chain

No new dependency.

## 9. Data and privacy

No new datum.

## 10. Operability

`mise config` lists the system file, so an operator sees which table is live. A
missing `mise-versions` registry is rule 3's warning.

## 11. Other concerns

- **Accessibility, i18n**: CLI lines in English, like the rest of `setup`.
- **Compliance, licensing**: none.
- **Docs**: `guide/` (a workspace-platform section, the anchor the message
  links to), `use/mise.md` (the variable versus the system file).

## 12. Alternatives considered

- **Merge the variable into `setup`'s table and export it from `env.sh`** (the
  first draft). Rejected after the last review: `env.sh` carries no mise export
  today and three existing guards reject a JSON value; recording the platform's
  value on the marker line opened a shell injection; `serde_json` sorts keys and
  would have put the `github` rules before `mise-java`'s; and only shells that
  source `env.sh` would have benefited.
- **Set the variable for the CLI's install command only.** Covers non-shell
  processes too, but leaves a fresh workspace with no rule until `setup apply`
  runs. Kept for image builds (§4.1).
- **Do nothing.** Rejected: motivation 1.

## 13. Rollout and compatibility

A workspace platform moves one rule from an environment variable to a file; the
CLI change is a message and a warning. In weebo-si: drop `MISE_URL_REPLACEMENTS`
from `2.argo/helm/che/sub/values.yaml`, add the ConfigMap, declare a typed
`mise-versions` registry. Older CLIs keep printing the bare conflict line.

## 14. Test plan

- CLI unit: the reason string for a variable pointing at this server, at another
  host, and unparseable; rule 3's warning with and without a `mise-versions`
  registry.
- Heavy: §6.P.

## 15. Decisions and open questions

### Resolved

1. **The platform's rule goes in mise's system config, not in a variable the
   CLI merges** (2026-11-28, after the last review; replaces the first draft's
   merge, whose decisions on writing `conf.d` and on duplicate patterns are
   moot).
2. **Kept as an RFC, short**, so the rejected merge and its reasons stay on
   record (2026-11-28).

### Still open

None.

## 16. Implementation phases

1. The CLI message and warning, their tests, the docs.
2. The heavy phase, then weebo-si's ConfigMap.
