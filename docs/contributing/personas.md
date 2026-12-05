# Personas

Who uses, operates or integrates with BatleHub. Each RFC's §2.P picks from
this list and draws the journey the change touches; it does not redescribe the
persona. A persona an RFC needs and this page lacks is added here in the same
change.

| Id | Persona | Kind | One line |
| --- | --- | --- | --- |
| P1 | Developer | human | pulls and publishes packages from a laptop |
| P2 | CI runner | machine | builds, pulls and publishes without a human |
| P3 | Operator | human | deploys, configures and keeps the instance up |
| P4 | Namespace admin | human | grants access and manages tokens for a team |
| P5 | Security officer | human | decides what may enter, audits what did |
| P6 | Air-gapped consumer | human or machine | works behind a network with no internet |
| P7 | Upstream registry | machine | crates.io, npmjs, Maven Central, … that BatleHub proxies |

---

## P1 — Developer

- **Context**: a laptop, often behind a corporate proxy; one or more
  ecosystems (`cargo`, `npm`/`pnpm`, `pip`, `mvn`); authenticated with a
  personal access token or SSO.
- **Wants**: the package manager to just work through BatleHub, as fast as the
  public registry, with clear errors when a package is refused.
- **Uses**: the package manager's own config (`.cargo/config.toml`, `.npmrc`,
  `pip.conf`), the console to search and to create a token.
- **Frequency**: many times a day, mostly reads, occasional publish.
- **Cares about**: latency, error messages they can act on without an admin,
  never having to learn BatleHub's internals.
- **Does not**: configure upstreams, grant access, read audit logs.

## P2 — CI runner

- **Context**: an ephemeral pipeline job (GitHub Actions, GitLab CI, Tekton)
  with no human watching; a scoped token injected as a secret.
- **Wants**: deterministic pulls, reliable publishes, a failure that is an exit
  code and a log line, not a hang.
- **Uses**: the same package managers as P1, non-interactively; sometimes the
  API directly.
- **Frequency**: every build, in bursts; the heaviest load on the instance.
- **Cares about**: availability, rate limits it will not hit, retries that are
  safe (idempotent publish), tokens that do not expire mid-pipeline.
- **Does not**: read the console, answer prompts.

## P3 — Operator

- **Context**: deploys BatleHub with Helm or the Containerfile; owns the
  config, storage, backups, upgrades; has shell access to the cluster.
- **Wants**: config that is validated at startup, warnings they actually see,
  metrics and alerts that say what broke.
- **Uses**: Helm values and the TOML config, the admin pages, Prometheus
  metrics, logs, `batlehub-cli`.
- **Frequency**: setup, upgrades, incidents; otherwise rarely.
- **Cares about**: safe defaults, reversible migrations, failure direction,
  capacity, no secret in logs.
- **Does not**: decide per-team access (P4) or policy (P5).

## P4 — Namespace admin

- **Context**: a team lead or platform engineer owning one or more namespaces
  — since RFC 0015-bis, an owner of an organisation.
- **Wants**: to give the right people and pipelines the right access, and to
  revoke it quickly.
- **Uses**: the console and API for members, roles, grants and tokens.
- **Frequency**: weekly, and on every arrival, departure or leak.
- **Cares about**: least privilege, seeing who has access, revocation that
  takes effect at once, teams not seeing each other.
- **Does not**: operate the instance or change global policy.

## P5 — Security officer

- **Context**: owns the supply-chain policy; may be outside the dev team.
- **Wants**: to block known-bad packages, quarantine new ones, and prove after
  the fact what entered and who approved it.
- **Uses**: policy and quarantine settings, the audit trail, exports for
  compliance (CRA, NIS2, ISO 27001).
- **Frequency**: policy changes monthly; audits and incidents on demand.
- **Cares about**: controls that fail closed, a complete audit trail,
  overrides that are recorded with their author.
- **Does not**: pull or publish packages.

## P6 — Air-gapped consumer

- **Context**: a network with no route to the internet; packages arrive
  through a signed bundle prepared outside
  ([air-gap runbook](/operations/air-gap)).
- **Wants**: everything P1 and P2 get, without BatleHub ever trying to reach
  an upstream.
- **Uses**: the same clients as P1/P2; `batlehub-cli` import on the inside.
- **Frequency**: daily use, imports on a schedule.
- **Cares about**: no outbound request, ever; imports that are verified and
  complete; clear errors for a package not yet imported.
- **Does not**: get a fallback to the public registry.

## P7 — Upstream registry

- **Context**: a public or private registry BatleHub proxies or mirrors; not
  under our control and not trusted.
- **Wants** (its constraints): rate limits respected, its auth and caching
  headers honoured.
- **Uses**: answers BatleHub's requests.
- **Frequency**: on every cache miss and sync.
- **Cares about**: not being hammered by retry storms.
- **Threat note**: it can be down, slow or lying (tampered package, wrong
  checksum, redirect to a private address); an RFC's §7.1 treats it as an
  untrusted boundary.
