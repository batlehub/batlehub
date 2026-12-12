# Cloning through BatleHub

A `github`, `gitlab` or `forgejo` registry with `[git]` enabled serves
`git clone`, `git fetch` and `git ls-remote` for the repositories its
administrator listed, from a mirror it keeps in its own storage. git, cargo
(libgit2) and mise (gix) clone through it without knowing: a rule in your git
configuration sends the forge URL to the instance. How an administrator turns
it on is under [Configuration § Git mirrors](/guide/configuration#git-mirrors).

## Point git at the instance {#setup}

`batlehub-cli setup apply` writes the rules for every repository you may
clone into a marked block of `~/.gitconfig`:

```bash
batlehub-cli setup apply --only git          # prints the block
batlehub-cli setup apply --only git --yes    # writes it
batlehub-cli setup status --only git
batlehub-cli setup remove --only git --yes   # takes the block out
```

The block holds one `insteadOf` per entry of the registry's `repos`, and an
identity `pushInsteadOf` beside each, which git applies first, so a push
still goes to the forge:

```ini
[url "https://hub.example/proxy/github/rbenv/ruby-build"]
	insteadOf = https://github.com/rbenv/ruby-build
[url "https://github.com/rbenv/ruby-build"]
	pushInsteadOf = https://github.com/rbenv/ruby-build
```

An `owner/*` entry gets the owner prefix (`https://github.com/asdf-vm/`), and
only `*/*` gets a rule for the whole forge. The console's Setup Guide prints
the same lines as `git config --global` commands. Only the entries your
grants let you clone are listed to you.

The rules have limits worth knowing:

- The exact rule for `rbenv/ruby-build` also rewrites
  `rbenv/ruby-build-extras`, which then meets the allowlist refusal below.
- An entry that starts with a glob (`*/ruby-build`) cannot be written as a
  prefix and gets no rule.
- git matches the rule case-sensitively: `https://github.com/RBenv/…` is not
  rewritten and goes to the forge.
- SSH remotes (`git@github.com:o/r`) are never rewritten.

### In CI {#ci}

A CI image takes the same rules from the environment instead of a file:

```bash
eval "$(batlehub-cli setup env --only git)"
```

This prints `GIT_CONFIG_KEY_n` / `GIT_CONFIG_VALUE_n` pairs and the
`GIT_CONFIG_COUNT`, numbered after any count already set, and, when the CLI
holds a token, the credential as `http.<instance URL>/.extraHeader`. The form
is asked of the server on every run and is never written into `env.sh`.

cargo clones `git =` dependencies through libgit2, which reads `~/.gitconfig`
but not the environment form: with only `setup env`, set
`CARGO_NET_GIT_FETCH_WITH_CLI=true`, and cargo shells out to git, which does.

## Credentials {#credentials}

A registry anonymous callers may read needs none. Otherwise git asks after
the instance's `401` challenge. The username is the literal `token` and the
password your BatleHub token; store it once with a helper:

```bash
git config --global credential."https://hub.example".helper store
printf 'protocol=https\nhost=hub.example\nusername=token\npassword=%s\n\n' "$BATLEHUB_TOKEN" \
  | git credential approve
```

With `GIT_TERMINAL_PROMPT=0` and no helper, git exits 128 with
`could not read Username`.

## What a refusal looks like {#refusals}

The instance answers a refusal it may explain with a git `ERR`, which git
prints as `fatal: remote error: …` and exits 128:

| git prints | Meaning |
| --- | --- |
| `repository allowlist: 'o/r' is not listed for registry '…'` | The repository is not in `[git] repos` |
| `upstream unreachable and no mirror of o/r is held` | The forge did not answer and nothing was mirrored yet |
| `o/r exceeds max_repo_bytes for registry '…'` | The repository is larger than the registry allows |
| `upstream redirected the mirror fetch of o/r; …` | The repository was probably renamed upstream |
| `server busy, retry` | The instance's memory budget for packs is spent |
| `<registry>/o/r@<commit> is quarantined (…)`, or `is denied` | The commit has a held [security verdict](/guide/security-gates); `batlehub-cli why` says why |

cargo shows an `ERR` as a *spurious network error* and retries it three
times before it gives up; the text after it is the instance's.

A caller without `read` on the repository gets a plain `403`
(`The requested URL returned error: 403`), with no reason, so the allowlist is
not shown to someone who may not read it; `batlehub-cli why` gives the reason.
A tag the registry's policy blocks is not advertised at all, so git reports
it as `Remote branch … not found in upstream origin`; see
[Refused downloads § Git forges](/use/refused-downloads#forge).

On a registry with `[registries.security]`, a commit whose verdict is
quarantined or denied, the verdict its `tarball/{commit}` gets, is held for
git too, with its history: every branch and tag whose history contains it
leaves the advertisement, and a clone or fetch whose pack would carry it,
asking for the commit or for a descendant of it, stops on the `ERR` above. A
`--depth` fetch that stops above the held commit is served. git reads the
verdict and queues no scan.

## Limits {#limits}

- **Partial clone.** `--filter=blob:none` is not served: git warns that
  filtering is not recognised by the server and makes a full clone.
- **Shallow.** `--depth N` is served; `--shallow-since` and
  `--shallow-exclude` are refused.
- **Push.** The instance is a read-only mirror. A push that reaches it is
  refused with `remote: pushing is not served by this instance` and a `403`.
- **Freshness.** A mirror is refreshed when a clone finds it older than the
  registry's `branch_ttl_secs`. If the forge cannot be reached, the last
  snapshot is served when the registry allows stale reads.

## Filling the mirrors ahead of time {#warm}

A first clone of a large repository waits for the instance's own fetch from
the forge. An administrator can fill the mirrors before anyone clones:

```bash
batlehub-cli git warm github
batlehub-cli git warm github rbenv/ruby-build
```

It refreshes every exact entry of `repos`, skips the globs (name the
repositories instead) and exits 1 if any refresh failed or was too large.
A warm always reaches the forge: it is not held by the wait a failed clone
imposes on the next one, nor by the hourly limit on new mirrors, so it is how
to retry right after fixing the cause.
Carrying the mirrors across an air gap is under
[Air gap § Git mirrors](/operations/air-gap#git-mirrors).
