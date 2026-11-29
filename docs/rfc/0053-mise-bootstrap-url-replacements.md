# RFC 0053 — mise: a platform's bootstrap rule belongs in system config

| Field       | Value                                                        |
| ----------- | ------------------------------------------------------------ |
| Status      | Implemented 2026-11-28 → 2026-11-29 (PR #436), with the declared-clients amendment (decision 3); §17 records where it differs |
| Short       | mise bootstrap rules                                         |
| Settles     | Where a workspace platform puts the mise rule it needs before `batlehub-cli setup` has run, so that `setup`'s rules still apply afterwards, and which clients `setup` configures for tools mise has not installed yet |
| Author      | Max Batleforc <maxleriche.60@gmail.com>                       |
| Co-author   | Claude Opus 5.5 <noreply@anthropic.com>                       |
| Created     | 2026-11-28                                                    |
| Supersedes  | —                                                             |
| Touches     | `cli/src/api/client_setup.rs` (the mise conflict line names the fix when the variable points at this server; a warning when the table has no `mise-versions` rule; `Env` counts the clients mise config declares, §4.2 rules 5 to 9), `cli/src/api/mise_tools.rs` (new), `cli/src/cli/setup.rs` (the suffix), docs (`use/mise.md`, `use/cli.md`, `use/workspaces.md` new), `tests/heavy/closed_world.sh`, `.github/workflows/test.yaml`, `crates/web/tests/registry_kind_coverage.rs` |
| Risk        | low — §7 (one changed CLI message, one warning, a wider client detection that writes only what `setup` already writes, documentation) |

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

`setup` also stops waiting for a tool to be on `PATH` when mise is about to
install it: a client whose tool is declared in mise's config (`[tools]` of a
`mise.toml`, the global or the system config, or a `.tool-versions`) counts as
installed, so `~/.npmrc`, `pip.conf` and the rest are in place before `mise
install` runs `npm`, `pip` or `go install` for the first time.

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

```text
# mise.toml of a fresh workspace, nothing installed yet
[tools]
node = "22"
"npm:prettier" = "3"
python = "3.13"

# Before — setup apply: npm, pip not on PATH
npm     not-installed   ~/.npmrc
pip     not-installed   ~/.config/pip/pip.conf
# → mise install runs `npm install -g prettier` against registry.npmjs.org

# After — the same mise.toml
npm     created         ~/.npmrc                  (mise: node, npm:prettier)
pip     created         ~/.config/pip/pip.conf    (mise: python)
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
4. **`setup apply` skips every client mise has not installed yet.**
   `Env::from_process` (`client_setup.rs`) counts a client as installed only
   when one of `ClientId::binaries` is on `PATH`, and `plan_target` leaves a
   target of an uninstalled client in `State::NotInstalled`, unwritten. In a
   fresh workspace the order is bootstrap → mise installs the CLI → `setup
   apply` → `mise install`, so `node`, `python`, `go` are not there yet when
   `setup` runs. The first `npm:`, `pypi:`, `go:`, `cargo:`, `gem:` or
   `dotnet:` tool mise installs then runs that package manager (mise 2026.11.12
   `mise backends ls`) with no BatleHub config, against the public registry the
   workspace cannot reach.

## 3. Goals / non-goals

**Goals**

- A workspace gets every rule `setup` generates, in every process, once `setup
  apply` has run, and can install the CLI before that.
- No BatleHub code path that merges, rewrites or exports a platform's rules.
- `setup apply` run before `mise install` configures the clients the mise
  config declares, the same files it would write once they are installed.

**Non-goals**

- **Merging the variable into `setup`'s table** (the first draft of this RFC).
  §12 records why it was dropped.
- **A project `mise.toml` that sets `url_replacements`.** That stays the user's
  file and the conflict `use/mise.md` already documents.
- **Changing mise.**
- **Running `mise` to learn the tool list** (`mise ls --current`). §12 says
  why: it needs the files trusted, may reach the network to resolve `latest`,
  and `setup env` runs at every shell start.
- **Suggesting registries from `mise.toml`.** `registry suggest` already does
  (`suggest.rs`, `collect_from_mise_toml`); this RFC is about which client files
  `setup` writes, not which registries the server should have.
- **yarn.** Its target depends on the major `yarn --version` reports (1 reads
  `.npmrc`, 2+ only `.yarnrc.yml`); a declared `yarn = "latest"` does not say
  which, so yarn stays detected on `PATH` only.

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

#### Clients declared in mise config (rules 5 to 9)

5. **Which files.** The ones mise itself reads for `[tools]`, parsed, never
   executed:
   - the project chain, from the current directory up to `/`, stopping at
     `$HOME` excluded: `mise.toml`, `mise.local.toml`, `.mise.toml`,
     `.mise.local.toml`, `.config/mise.toml`, `.config/mise/config.toml`,
     `.tool-versions`;
   - the global directory `setup` already reads (`mise_dir`, `$MISE_CONFIG_DIR`
     or `~/.config/mise`): `config.toml` (or `$MISE_GLOBAL_CONFIG_FILE`),
     `config.local.toml`, `conf.d/*.toml`, and `~/.tool-versions`;
   - the system directory (`$MISE_SYSTEM_CONFIG_DIR`, else `/etc/mise`):
     `config.toml`, `conf.d/*.toml`.

   A file that does not parse is skipped silently, as `mise_other_settings`
   already does: detection only ever *adds* a client.
6. **Which tool means which client.** A key's backend prefix first, then its
   short name (the last path segment after the backend, so `aqua:pnpm/pnpm`
   is `pnpm`):

   | Tool or backend | Clients counted as installed |
   | --- | --- |
   | `node`, `npm:*` | npm |
   | `pnpm` · `bun` | pnpm · bun |
   | `python`, `pypi:*` | pip |
   | `uv` | uv |
   | `go`, `go:*` | go |
   | `rust`, `cargo:*` | cargo; rustup for `rust` (rule 7) |
   | `maven` | maven |
   | `ruby`, `gem:*` | gem |
   | `dotnet`, `dotnet:*` | nuget |
   | `terraform`, `opentofu` | terraform |
   | `helm` | helm |
   | `conda`, `micromamba` | conda |
   | `php`, `composer` | composer |
   | `ansible`, `ansible-core` | galaxy |

   Anything else counts nothing: a `github:`/`aqua:` binary has no client file.
   `conda:*` is not listed: mise drives rattler in-process and reads no
   `.condarc` for it.
7. **cwd never decides `env.sh`.** rustup is configured only through `env.sh`,
   which `setup env` rewrites at every shell start, usually from `$HOME`. A
   project-declared `rust` would make it appear in one directory and vanish in
   the next, so the env-only clients (rustup) count from the global and system
   files only. A file target cannot flap: an uninstalled client's target is
   left as it is, never removed (`plan_target`).
8. **Shown, not hidden.** A target counted from mise config and not from `PATH`
   carries `(mise: <tools>)` on its `apply`/`status` line and in `--json`
   (`installed_by: "mise"`), so a user sees why `~/.npmrc` was written on a
   machine without `npm`.
9. **Uninteresting cases.** No mise config anywhere: today's behaviour. A
   client already on `PATH`: today's line, no `(mise: …)`. `--only`/`--skip`
   apply unchanged.

### 4.3 Validation

None on the server. Rule 3's warning is the CLI's. Rule 5 skips an unreadable
or invalid file without a warning: it is mise's file, mise reports it.

### 4.4 API surface

None.

### 4.5 Mocks

`setup apply`, the variable points at this server (exit 6):

```text
warning: mise: conflict, skipped — $MISE_URL_REPLACEMENTS points at this server but overrides /home/user/.config/mise/conf.d/batlehub.toml; move its rules to /etc/mise/conf.d/ and unset it (https://batlehub.dev/use/workspaces#mise-bootstrap)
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

`setup apply` in a fresh workspace, `node`, `"npm:prettier"` and `python`
declared in `./mise.toml`, none installed (exit 0):

```text
npm      created     /home/user/.npmrc                     npm      (mise: node, npm:prettier)
pip      created     /home/user/.config/pip/pip.conf       pypi     (mise: python)
mise     created     /home/user/.config/mise/conf.d/batlehub.toml
```

The same, `rust` declared in `./mise.toml` only: `cargo` is written, `env.sh`
is not given the rustup variables (rule 7), and nothing says so beyond the
missing `rustup` line, exactly as when rustup is absent today.

`setup status`, the same machine after `mise install` (exit 0): the
`(mise: …)` suffix is gone, npm is on `PATH` now.

```text
npm      ok          /home/user/.npmrc                     npm
```

`setup apply --skip npm` with the same `mise.toml` (exit 0): no npm line, as
today; the refusal of a skipped client is unchanged.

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

### 6.2 Declared clients (§4.2 rules 5 to 9)

`Env` gains `declared: BTreeMap<ClientId, Vec<String>>` (client → the tool
keys that declared it), filled by `Env::from_process` from rule 5's files with
rule 6's table, and merged into `installed`. The global-directory paths reuse
`mise_dir`. `TargetPlan` gains `installed_by: Option<&'static str>` set to
`"mise"` when none of its installed clients is on `PATH`, rendered as rule 8's
suffix. `.tool-versions` lines are `<name> <version>…`; asdf's `nodejs` and
`golang` are read as `node` and `go`.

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
4. **Declared before installed:** in a fresh `HOME` whose `PATH` holds no
   `npm`, with `node` and `"npm:cowsay"` in the phase's `mise.toml`, `setup
   apply --yes` writes `~/.npmrc` and prints `(mise: node, npm:cowsay)`; then
   `mise install` exits 0 and the wire transcript shows `GET
   /proxy/npm-*/cowsay` and no request to `registry.npmjs.org`.
5. **Not declared, not written:** the same with `npm:cowsay` removed and
   `node` replaced by `github:junegunn/fzf`: `setup apply` writes no
   `~/.npmrc`.

## 7. Security

**Rating: low.** One message changes; the CLI parses the variable only to pick
which message to print, and writes nothing from it. Declared-client detection
(§4.2 rules 5 to 9) reads tool *names* from files mise reads, including an untrusted
project `mise.toml`; it executes nothing, and what it can cause is one more
client file pointing at the server `setup` was given, the file `setup` writes
for that client once it is installed. A hostile `mise.toml` can therefore make
`setup` write `~/.npmrc` early, never point it elsewhere. The documentation steers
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
missing `mise-versions` registry is rule 3's warning. A client configured from
mise config says so on its line (rule 8).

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
- **Ask mise (`mise ls --current --json`) for the tool list.** Exact by
  construction, but an untrusted `mise.toml` makes it fail or prompt, a
  `latest` may be resolved over the network, and `setup env` would spawn it at
  every shell start. Parsing the documented files costs a list to keep in step
  with mise; a file mise adds later is a missed detection, never a wrong
  write.
- **Configure every client the server has a registry for, installed or not.**
  Writes `~/.m2/settings.xml` and `~/.gemrc` on machines with no Java or Ruby,
  and `setup remove` would then have files nobody asked for.
- **Count project-declared tools for `env.sh` too.** Rejected by rule 7:
  `env.sh` would change with the shell's starting directory.

## 13. Rollout and compatibility

A workspace platform moves one rule from an environment variable to a file; the
CLI change is a message and a warning. In weebo-si: drop `MISE_URL_REPLACEMENTS`
from `2.argo/helm/che/sub/values.yaml`, add the ConfigMap, declare a typed
`mise-versions` registry. Older CLIs keep printing the bare conflict line.

## 14. Test plan

- CLI unit: the reason string for a variable pointing at this server, at another
  host, and unparseable; rule 3's warning with and without a `mise-versions`
  registry.
- CLI unit (§4.2 rules 5 to 9): rule 6's table, one case per row, backend prefixes and
  `aqua:owner/name` short names; `.tool-versions` with `nodejs`; the project
  chain stops at `$HOME`; an invalid file is skipped; `rust` in a project file
  gives cargo but not rustup, in the global file both; `installed_by` is unset
  when the binary is also on `PATH`; `--skip npm` still skips.
- Heavy: §6.P.

## 15. Decisions and open questions

### Resolved

1. **The platform's rule goes in mise's system config, not in a variable the
   CLI merges** (2026-11-28, after the last review; replaces the first draft's
   merge, whose decisions on writing `conf.d` and on duplicate patterns are
   moot).
2. **Kept as an RFC, short**, so the rejected merge and its reasons stay on
   record (2026-11-28).
3. **`setup` counts the clients mise config declares as installed** (§4.2 rules 5 to 9;
   added at the author's request, 2026-11-28): the bootstrap of §4.1 only helps
   if the clients mise is about to run are configured before it runs them.
   Files parsed, never `mise` executed; env-only clients from the global and
   system files only (rule 7).

### Still open

None.

## 16. Implementation phases

1. The CLI message and warning, their tests, the docs.
2. Declared-client detection (§4.2 rules 5 to 9, §6.2) and its tests, the
   docs (the `setup` page: why a file appears before its client).
3. The heavy phase (§6.P 1 to 5), then weebo-si's ConfigMap.

## 17. Revision against the tree (2026-11-28)

Implemented in PR #436 with RFC 0052, all three phases, proven by the
closed-world `mise-bootstrap` phase on `e4a194e4` (`CLOSED-WORLD-MISE-BOOTSTRAP-OK`),
mise 2026.11.3. What it observed:

1. With the rule in `/etc/mise/conf.d/00-bootstrap.toml` alone,
   `mise ls-remote node` lists through `GET /proxy/mise-versions-…/mise-versions/data/node.toml -> 200`.
2. After `setup apply`, `github:junegunn/fzf@0.75.0` resolves and downloads
   through the github registry (`…/junegunn/fzf/releases/tags/v0.75.0`, then
   `…/releases/assets/{id} -> 200`): setup's table replaced the bootstrap one.
3. With the same rule in `MISE_URL_REPLACEMENTS`, `setup apply` exits 6 with
   the line naming `/etc/mise/conf.d/`, and writes no mise file.
4. With `node` and `npm:cowsay` in the project's `mise.toml`, `setup apply`
   writes `~/.npmrc`, and `mise install` fetches
   `GET /proxy/npm-…/cowsay/1.6.0/tarball -> 200`.
5. Without them, no `~/.npmrc`. Whether the runner's `/usr/bin` held an npm,
   which gates the `(mise: …)` suffix check and this observation, is not in
   the log.

What shipped, and where it differs from the text:

1. **The workspace page is `use/workspaces.md`, not under `guide/`.** The
   `/guide/` sidebar is at the 20-link limit `task docs:audience` enforces,
   and the page sits beside `use/mise.md`, which it extends. The conflict
   line links `https://batlehub.dev/use/workspaces#mise-bootstrap`, and
   §4.5's mock was corrected to that URL; §11 still says `guide/`.
2. **Rule 3's warning does not change the exit code.** `setup apply` exits 6
   only for a file that needs a look (a conflict, an ambiguous pick), not for
   a note (`needs_a_look` in `cli/src/cli/setup.rs`); the warning line is
   printed and the exit stays 0. §4.5 said 6. The conflict of rule 4 is
   still 6.
3. **Rule 4's prefix check is against the `--server` URL**, followed by `/`
   or the end, not against each registry's own base: a registry on its own
   hostname (RFC 0001) gets today's line.
4. **Rule 8's JSON field is `installed_by: "mise: <tools>"`**, the same text
   as the suffix, not the bare `"mise"`: one string says both who and why.
   It is set only when every client a file serves is counted from mise
   config; a client also on `PATH` clears it.
5. **Detection lives in `cli/src/api/mise_tools.rs`**, called from
   `Env::from_process`; `Env.declared` holds only the clients that were not
   already on `PATH`. `.tool-versions` maps asdf's `nodejs` and `golang`;
   `pipx:` is read like `pypi:` (mise's old name for it); `conda:` counts
   nothing, as written.
6. **§6.P observation 4 asserts the `(mise: …)` suffix only when the
   runner's `/usr/bin:/bin` holds no npm**, and observation 5 runs only then:
   with npm there, the file is written for the `PATH` reason and neither
   observation can tell the two apart. GitHub attestations are off in the
   phase (`MISE_GITHUB_ATTESTATIONS=false`), so a fork without a token runs
   it; RFC 0052's phase covers them.
7. **Tests.** `rule_6_one_case_per_row` and
   `the_chain_stops_at_home_and_rust_gives_rustup_only_globally`
   (`mise_tools.rs`), `a_client_declared_in_mise_config_is_configured_and_says_so`,
   `a_mise_table_without_a_versions_rule_warns`,
   `mise_variable_pointing_at_this_server_names_the_fix` (`client_setup.rs`);
   `registry_kind_coverage.rs` claims the new `mise-bootstrap` phase.
