# Workspace platforms

A workspace platform (Eclipse Che, a devcontainer image, a CI runner image)
prepares a machine before its user does anything. When BatleHub is that
machine's only egress, the platform has one job the user's own
`batlehub-cli setup apply` cannot do: get the CLI installed in the first place.
This page says where that bootstrap goes so that `setup` still works afterwards
([RFC 0053](/rfc/0053-mise-bootstrap-url-replacements)).

## The mise bootstrap rule {#mise-bootstrap}

mise installs `batlehub-cli`, and mise lists versions from
`mise-versions.jdx.dev`. That host has to resolve through BatleHub before the
CLI exists, so the platform sets one mise rule. Put it in mise's **system**
config, not in `MISE_URL_REPLACEMENTS`:

```toml
# /etc/mise/conf.d/00-bootstrap.toml
[settings.url_replacements]
"https://mise-versions.jdx.dev/" = "https://pkg.example.com/proxy/mise-versions/mise-versions/"
```

mise takes the whole `url_replacements` table from one source, the one with the
highest precedence, and the system config has the lowest. Before `setup apply`
this file is the only table, which is enough to install the CLI. Afterwards,
`setup apply` writes `~/.config/mise/conf.d/batlehub.toml`, whose table replaces
this one whole, with every rule `setup` generates.

`MISE_URL_REPLACEMENTS` outranks every file. Set there, the bootstrap rule
shadows everything `setup` writes, and `setup apply` reports a conflict:

```text
warning: mise: conflict, skipped — $MISE_URL_REPLACEMENTS points at this server but overrides /home/user/.config/mise/conf.d/batlehub.toml; move its rules to /etc/mise/conf.d/ and unset it (https://batlehub.dev/use/workspaces#mise-bootstrap)
```

- **On Che**, mount a ConfigMap at `/etc/mise/conf.d` (Che's auto-mount
  annotations), so no image rebuild is needed. `MISE_SYSTEM_CONFIG_DIR` moves
  the directory if `/etc/mise` is not writable at build time.
- **Point it at a typed `mise-versions` registry**
  ([RFC 0043](/rfc/0043-mise-versions-host)), not a `generic` mirror of the
  host: the typed kind filters blocked versions and answers `503` on
  `api/github/*`, so mise asks GitHub through the rules instead of trusting a
  mirrored "no attestations".
- **The server needs a `mise-versions` registry for `setup` too**: `setup`'s
  table replaces the bootstrap one, so it must carry its own rule for that
  host. Without one, `setup apply` warns:

  ```text
  warning: mise: the server has no mise-versions registry; once this file is in place mise lists versions from mise-versions.jdx.dev directly
  ```

- **An image build that installs the CLI with mise** can set
  `MISE_URL_REPLACEMENTS` on that one build step only.

`mise config` lists the system file, so `mise config` and `mise settings get
url_replacements` show which table is live.

## Clients mise has not installed yet {#declared-clients}

The usual order in a fresh workspace is: bootstrap, mise installs the CLI,
`setup apply`, then `mise install`. When `setup apply` runs, `node`, `python`
or `go` are not on `PATH` yet. `setup` therefore also counts a client as
installed when a tool it ships with is declared in mise's config: `[tools]` of
the project's `mise.toml` (and the other project files mise reads, up to
`$HOME`), of the global config and of `/etc/mise`, and `.tool-versions`. The
`npm:`, `pypi:`, `go:`, `cargo:`, `gem:` and `dotnet:` tools mise installs then
find their package manager already pointed at BatleHub.

```text
npm      absent      npm      /home/user/.npmrc (mise: node, npm:prettier)
```

The full mapping and its limits (yarn is not detected this way; rustup only
from the global and system files) are in the
[`setup apply` reference](/use/cli#setup-apply).
