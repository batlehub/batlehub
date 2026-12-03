#!/usr/bin/env python3
"""Which packages came down through the proxy in each run of build_through.sh, and why the others did not.

    build_through_packages.py <out-dir> <Cargo.lock> <pnpm-lock.yaml>   the Markdown section
    build_through_packages.py selftest                                  check it on a fixed sample

Reads <out-dir>/<run>/packages.json (dumped from the run's database by
build_through.sh) and <out-dir>/<run>/server.log. The expected set is every
crate of Cargo.lock and every package of the pnpm lockfile a linux-x64-glibc
client installs. Each expected version gets, per phase, one of:

    first try     allowed, never refused
    held          refused first (a quarantine, an upstream error), allowed later
    refused       refused to the end; the reason is the last refusal's code
    never asked   the client stopped before it, or the version is not needed here

Writes <out-dir>/packages.jsonl, one row per run, phase and version.
"""

import json
import math
import os
import re
import statistics
import sys
from collections import Counter, defaultdict
from datetime import datetime

# Registry names of perf/config.build-through.toml.
CARGO_REGISTRY = "crates"
NPM_REGISTRY = "npm"
PLATFORM = {"os": "linux", "cpu": "x64", "libc": "glibc"}
LIST_CAP = 25
ANSI = re.compile(r"\x1b\[[0-9;]*m")
# One anchored field each, rather than one pattern with lazy gaps between them.
REQUEST_FIELDS = [re.compile(p) for p in (
    r"http\.user_agent=(\S+)", r"http\.target=(\S+)", r'http\.route="([^"]+)"', r"http\.status_code=(\d+)")]
PLATFORM_LINE = re.compile(r"\s+(os|cpu|libc): \[(.*)\]")
FIRST_TRY, HELD, REFUSED, NEVER_ASKED = "first try", "held", "refused", "never asked"


def cargo_lock(text):
    out, name, version = set(), None, None
    for line in text.splitlines():
        if line.startswith('name = "'):
            name = line.split('"')[1]
        elif line.startswith('version = "'):
            version = line.split('"')[1]
        elif line.startswith("source = ") and ("registry+" in line or "sparse+" in line):
            out.add((CARGO_REGISTRY, name, version))
    return out


def platform_ok(field, values):
    want = PLATFORM[field]
    allowed = [v for v in values if not v.startswith("!")]
    return want not in {v[1:] for v in values if v.startswith("!")} and (not allowed or want in allowed)


def packages_section(text):
    """The lines of a lockfile's top-level `packages:` block."""
    inside = False
    for line in text.splitlines():
        if not line.startswith(" ") and line.strip():
            inside = line.rstrip() == "packages:"
        elif inside:
            yield line


def installs_here(line):
    m = PLATFORM_LINE.match(line)
    return not m or platform_ok(m.group(1), [v.strip().strip("'\"") for v in m.group(2).split(",")])


def pnpm_lock(text):
    """The `packages:` keys of a v9 lockfile this platform installs."""
    keep, key = {}, None
    for line in packages_section(text):
        if line.startswith("  ") and not line.startswith("   ") and line.rstrip().endswith(":"):
            key = line.strip().rstrip(":").strip("'")
            keep[key] = True
        elif key and not installs_here(line):
            keep[key] = False
    return {(NPM_REGISTRY, *k.rsplit("@", 1)) for k, ok in keep.items() if ok}


def ts(value):
    return datetime.fromisoformat(value)


def outcome(slot):
    """The status of one expected version, from its accesses in a phase."""
    if slot is None:
        return {"status": NEVER_ASKED}
    refusals = slot["refusals"]
    if slot["allowed"] and not refusals:
        return {"status": FIRST_TRY}
    if slot["allowed"]:
        first_refused = min(ts(r["first_at"]) for r in refusals.values())
        return {"status": HELD,
                "wait_s": round((ts(slot["allowed"]["first_at"]) - first_refused).total_seconds(), 1),
                "reasons": sorted(refusals)}
    last = max(refusals.items(), key=lambda kv: kv[1]["last_at"])
    return {"status": REFUSED, "reason": last[0], "refusals": sum(r["n"] for r in refusals.values())}


def classify(dump, expected):
    """{phase: {pkg: row}} for every expected version, from one run's dump."""
    seen = defaultdict(lambda: defaultdict(lambda: {"allowed": None, "refusals": {}}))
    for a in dump["access"]:
        pkg = (a["registry"], a["name"], a["version"])
        slot = seen[a["phase"]][pkg]
        if a["outcome"] == "allowed":
            slot["allowed"] = a
        else:
            slot["refusals"][a["reason_code"] or "unknown"] = a
    verdicts = {(v["registry"], v["name"], v["version"]): v for v in dump["verdicts"]}
    findings = defaultdict(list)
    for f in dump["findings"]:
        findings[(f["registry"], f["name"], f["version"])].append(f)
    out = {}
    for phase, pkgs in seen.items():
        rows = {}
        for pkg in sorted(expected):
            row = {"registry": pkg[0], "name": pkg[1], "version": pkg[2], **outcome(pkgs.get(pkg))}
            v = verdicts.get(pkg)
            if v:
                row["verdict"] = v["state"]
                row["verdict_codes"] = v["reason_codes"]
            if pkg in findings:
                row["findings"] = [f"{f['code']} ({f['severity']}): {f['summary']}" for f in findings[pkg]]
            rows[pkg] = row
        out[phase] = rows
    return out


def failed_requests(log_path):
    """(client, status, route) → count of the non-2xx answers in a server log."""
    counts = Counter()
    if not os.path.exists(log_path):
        return counts
    with open(log_path, errors="replace") as fh:
        for line in fh:
            fields = request_fields(line) if "status_code" in line else None
            if fields:
                client, target, route, status = fields
                if route == "default":  # no route matched: the path is the only name it has
                    route = "/".join(target.split("?")[0].split("/")[:7]) + "/… (no route)"
                counts[(client.split("/")[0], status, route)] += 1
    return counts


def request_fields(line):
    """(user agent, target, route, status) of a request log line, or None."""
    plain = ANSI.sub("", line)
    found = [p.search(plain) for p in REQUEST_FIELDS]
    return None if not all(found) else tuple(m.group(1) for m in found)


def pkg_label(row):
    return f"`{row['name']}@{row['version']}` ({row['registry']})"


def refused_table(refused):
    out = ["| refused at the end | last reason | refusals | verdict | findings |",
           "| --- | --- | ---: | --- | --- |"]
    for r in sorted(refused, key=lambda r: (r["reason"], r["name"]))[:LIST_CAP]:
        verdict = f"{r.get('verdict', '—')} {' '.join(r.get('verdict_codes') or [])}".strip()
        found = "<br>".join(r.get("findings", [])) or "—"
        out.append(f"| {pkg_label(r)} | `{r['reason']}` | {r['refusals']} | {verdict} | {found} |")
    if len(refused) > LIST_CAP:
        out.append(f"| … and {len(refused) - LIST_CAP} more in packages.jsonl | | | | |")
    return out + [""]


def never_asked_line(never):
    per_registry = Counter(r["registry"] for r in never)
    sample = ", ".join(pkg_label(r) for r in never[:10])
    more = ", …" if len(never) > 10 else ""
    return ["Never asked: " + ", ".join(f"{n} from `{reg}`" for reg, n in per_registry.items())
            + f" — {sample}{more}.", ""]


def phase_details(run, phase, by):
    """The section under the summary table for one run's phase; empty when all came down first try."""
    held_why = Counter(code for r in by[HELD] for code in r["reasons"])
    if not (by[REFUSED] or by[NEVER_ASKED] or held_why):
        return []
    out = ["", f"### `{run}`, {phase}", ""]
    if held_why:
        out += ["Held, then served — refusal codes met: "
                + ", ".join(f"`{c}` ×{n}" for c, n in held_why.most_common()) + ".", ""]
    if by[REFUSED]:
        out += refused_table(by[REFUSED])
    if by[NEVER_ASKED]:
        out += never_asked_line(by[NEVER_ASKED])
    return out


def summary_row(run, phase, by):
    waits = [r["wait_s"] for r in by[HELD]]
    wait = f"{statistics.median(waits):.0f} / {max(waits):.0f}" if waits else "—"
    return (f"| `{run}` | {phase} | {len(by[FIRST_TRY])} | {len(by[HELD])} | {wait} "
            f"| {len(by[REFUSED])} | {len(by[NEVER_ASKED])} |")


def failed_section(run, failed):
    if not failed:
        return []
    return (["", f"Non-2xx answers in `{run}`'s server log, by client, status and route:", "",
             "| client | status | route | count |", "| --- | ---: | --- | ---: |"]
            + [f"| {c} | {s} | `{route}` | {n} |" for (c, s, route), n in failed.most_common(8)])


def report(runs, expected):
    """runs: [(run, {phase: rows}, failed-request counts)]."""
    out = [
        "",
        "## Packages: what came down, and why the rest did not",
        "",
        f"{len(expected)} versions expected: every crate of `Cargo.lock` and every `ui/` package "
        "a linux-x64 client installs. *Held* is refused first, then served (the wait is from the "
        "first refusal to the first download); *refused* is still refused when the client gave up.",
        "",
        "| run | phase | first try | held, then served | median / max wait s | refused | never asked |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    details = []
    for run, phases, failed in runs:
        for phase in sorted(phases, key=["cold", "warm", "load"].index):
            by = defaultdict(list)
            for r in phases[phase].values():
                by[r["status"]].append(r)
            out.append(summary_row(run, phase, by))
            details += phase_details(run, phase, by)
        details += failed_section(run, failed)
    return "\n".join(out + details) + "\n"


def main_report(out_dir, cargo_path, pnpm_path):
    with open(cargo_path) as fh:
        expected = cargo_lock(fh.read())
    with open(pnpm_path) as fh:
        expected |= pnpm_lock(fh.read())
    runs, rows_out = [], []
    for run in sorted(os.listdir(out_dir)):
        dump_path = os.path.join(out_dir, run, "packages.json")
        if not os.path.isfile(dump_path):
            continue
        with open(dump_path) as fh:
            phases = classify(json.load(fh), expected)
        runs.append((run, phases, failed_requests(os.path.join(out_dir, run, "server.log"))))
        rows_out += [{"run": run, "phase": ph, **row} for ph, rows in phases.items() for row in rows.values()]
    with open(os.path.join(out_dir, "packages.jsonl"), "w") as fh:
        fh.writelines(json.dumps(r) + "\n" for r in rows_out)
    sys.stdout.write(report(runs, expected))


def selftest():
    cargo = cargo_lock('[[package]]\nname = "a"\nversion = "1.0.0"\nsource = "registry+https://x"\n\n'
                       '[[package]]\nname = "local"\nversion = "0.1.0"\n')
    assert cargo == {("crates", "a", "1.0.0")}, cargo
    pnpm = pnpm_lock("lockfileVersion: '9.0'\n\npackages:\n\n"
                     "  '@s/p@2.0.0':\n    resolution: {integrity: x}\n\n"
                     "  bin-darwin@1.0.0:\n    resolution: {integrity: x}\n    os: [darwin]\n\n"
                     "  bin-linux@1.0.0:\n    resolution: {integrity: x}\n    cpu: [x64]\n    os: [linux]\n    libc: [glibc]\n\n"
                     "  not-win@1.0.0:\n    os: ['!win32']\n\n"
                     "snapshots:\n\n  '@s/p@2.0.0': {}\n")
    assert pnpm == {("npm", "@s/p", "2.0.0"), ("npm", "bin-linux", "1.0.0"), ("npm", "not-win", "1.0.0")}, pnpm

    def acc(name, outcome, code, phase, first, last, n=1, reg="npm"):
        return {"registry": reg, "name": name, "version": "1.0.0", "outcome": outcome, "reason_code": code,
                "phase": phase, "n": n, "first_at": f"2026-12-02T10:{first}+00:00", "last_at": f"2026-12-02T10:{last}+00:00"}

    dump = {
        "access": [acc("ok", "allowed", None, "cold", "00:00", "00:00"),
                   acc("slow", "denied", "SCAN_PENDING", "cold", "00:00", "00:30", n=3),
                   acc("slow", "allowed", None, "cold", "01:00", "01:00"),
                   acc("bad", "denied", "SCAN_PENDING", "cold", "00:00", "00:10"),
                   acc("bad", "denied", "VULNERABILITY", "cold", "00:20", "05:00", n=4),
                   acc("ok", "allowed", None, "warm", "09:00", "09:00")],
        "verdicts": [{"registry": "npm", "name": "bad", "version": "1.0.0", "state": "denied",
                      "reason_codes": ["VULNERABILITY"], "evaluated_at": "x"}],
        "findings": [{"registry": "npm", "name": "bad", "version": "1.0.0", "scanner": "osv",
                      "code": "GHSA-1", "severity": "critical", "summary": "boom"}],
        "cached": [],
    }
    expected = {("npm", n, "1.0.0") for n in ("ok", "slow", "bad", "never")}
    phases = classify(dump, expected)
    cold = {k[1]: v for k, v in phases["cold"].items()}
    assert cold["ok"]["status"] == "first try", cold
    assert cold["slow"]["status"] == "held" and math.isclose(cold["slow"]["wait_s"], 60.0), cold["slow"]
    assert cold["bad"]["status"] == "refused" and cold["bad"]["reason"] == "VULNERABILITY", cold["bad"]
    assert cold["bad"]["refusals"] == 5 and cold["bad"]["findings"] == ["GHSA-1 (critical): boom"], cold["bad"]
    assert cold["never"]["status"] == NEVER_ASKED, cold["never"]
    assert phases["warm"][("npm", "bad", "1.0.0")]["status"] == NEVER_ASKED
    md = report([("block", phases, Counter({("pnpm", "404", "default"): 7}))], expected)
    assert "| `block` | cold | 1 | 1 | 60 / 60 | 1 | 1 |" in md, md
    assert "| `block` | warm | 1 | 0 | — | 0 | 3 |" in md, md
    assert "| `bad@1.0.0` (npm) | `VULNERABILITY` | 5 | denied VULNERABILITY | GHSA-1 (critical): boom |" in md, md
    assert "`SCAN_PENDING` ×1" in md and "| pnpm | 404 | `default` | 7 |" in md, md
    import tempfile
    with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as fh:
        fh.write('\x1b[2m2026-12-02T09:44:28Z\x1b[0m \x1b[33m WARN\x1b[0m \x1b[1mHTTP request\x1b[0m\x1b[1m{\x1b[0m'
                 '\x1b[3mhttp.user_agent\x1b[0m\x1b[2m=\x1b[0mpnpm/11.26.0 npm/? node/v24 linux x64 '
                 '\x1b[3mhttp.target\x1b[0m\x1b[2m=\x1b[0m/proxy/npm/-/npm/v1/attestations/a@1 '
                 '\x1b[3mhttp.route\x1b[0m\x1b[2m=\x1b[0m"default"\x1b[1m}\x1b[0m: batlehub::server_factory: '
                 'upstream/client error \x1b[3mhttp.status_code\x1b[0m\x1b[2m=\x1b[0m404\n')
    try:
        assert failed_requests(fh.name) == Counter({("pnpm", "404", "/proxy/npm/-/npm/v1/attestations/… (no route)"): 1}), failed_requests(fh.name)
    finally:
        os.unlink(fh.name)
    print("selftest ok")


def main():
    if sys.argv[1:] == ["selftest"]:
        selftest()
    elif len(sys.argv) == 4:
        main_report(*sys.argv[1:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
