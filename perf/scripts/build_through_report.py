#!/usr/bin/env python3
"""The report of perf/scripts/build_through.sh, from its runs.jsonl.

    build_through_report.py <runs.jsonl>     the Markdown report
    build_through_report.py selftest         check the aggregation on a fixed sample

One table per question: what each gate level adds to a cold fetch (the proxy
goes upstream) and to a warm one (the proxy serves its cache), what the
offline build costs on top, and how the proxy holds up under parallel cold
clients. A level's cost is its difference from `none`.
"""

import json
import statistics
import sys


def load(lines):
    return [json.loads(line) for line in lines if line.strip()]


def fetch_rows(runs, run, phase):
    return [r for r in runs if r.get("run") == run and r.get("phase") == phase and "cargo_s" in r]


def server_row(runs, run, phase):
    return next((r for r in runs if r.get("run") == run and r.get("phase") == phase and "server_cpu_s" in r), None)


def prefetch_row(runs, run):
    return next((r for r in runs if r.get("run") == run and r.get("phase") == "prefetch"), None)


def prefetch_cell(r):
    if r is None:
        return "off"
    return f"{r['prefetch_s']:.1f}" + ("" if r["exit"] == 0 else f" (exit {r['exit']})")


def total(r):
    return r["cargo_s"] + r["pnpm_s"]


def cell(r, base):
    if r is None:
        return "—"
    t = total(r)
    delta = "" if base is None else f" ({t - total(base):+.1f})"
    held = r["cargo_attempts"] + r["pnpm_attempts"] - 2
    retries = f", {held} retries" if held else ""
    status = "" if r["status"] == "ok" else f" **{r['status']}**"
    return f"{t:.1f}{delta} = {r['cargo_s']:.1f} + {r['pnpm_s']:.1f}{retries}{status}"


def first(rows):
    return rows[0] if rows else None


def peak_rss(warm, cold):
    """The warm phase's peak, which includes the cold one's; the cold one's if warm did not run."""
    for row in (warm, cold):
        if row:
            return row["server_rss_peak_mib"]
    return "—"


def level_row(runs, lv, base):
    c, w = first(fetch_rows(runs, lv, "cold")), first(fetch_rows(runs, lv, "warm"))
    sc, sw = server_row(runs, lv, "cold"), server_row(runs, lv, "warm")
    cpu = f"{sc['server_cpu_s'] if sc else '—'} / {sw['server_cpu_s'] if sw else '—'}"
    b = {ph: None if lv == "none" else base[ph] for ph in base}
    return (f"| `{lv}` | {prefetch_cell(prefetch_row(runs, lv))} | {cell(c, b['cold'])} "
            f"| {cell(w, b['warm'])} | {cpu} | {peak_rss(sw, sc)} |")


def load_section(runs):
    load = fetch_rows(runs, "load", "load")
    if not load:
        return []
    srv = server_row(runs, "load", "load")
    totals = [total(r) for r in load]
    failed = [r["client"] for r in load if r["status"] != "ok"]
    single = first(fetch_rows(runs, load[0]["level"], "cold"))
    return [
        "",
        f"## Load: {len(load)} cold clients at once, level `{load[0]['level']}`",
        "",
        "| clients | scans queued first s | fastest s | median s | slowest s | alone, cold s | wall s | server CPU s | peak RSS MiB | failed |",
        "| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
        f"| {len(load)} | {prefetch_cell(prefetch_row(runs, 'load'))} | {min(totals):.1f} | {statistics.median(totals):.1f} | {max(totals):.1f} "
        f"| {f'{total(single):.1f}' if single else '—'} | {srv['wall_s'] if srv else '—'} "
        f"| {srv['server_cpu_s'] if srv else '—'} | {srv['server_rss_peak_mib'] if srv else '—'} "
        f"| {', '.join(failed) or 'none'} |",
    ]


def report(runs):
    levels = list(dict.fromkeys(r["level"] for r in runs if r.get("run") not in (None, "load") and "level" in r))
    out = ["# Building BatleHub through BatleHub\n"]
    out += [
        "Seconds to fetch every crate (`cargo fetch --locked`) and every ui/ package "
        "(`pnpm install --frozen-lockfile`) through the proxy: total (vs `none`) = cargo + pnpm.\n",
        "| level | scans queued first s | cold: proxy goes upstream | warm: proxy serves its cache | server CPU s cold / warm | peak RSS MiB |",
        "| --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    base = {ph: first(fetch_rows(runs, "none", ph)) for ph in ("cold", "warm")}
    out += [level_row(runs, lv, base) for lv in levels]

    comp = [r for r in runs if r.get("phase") == "compile"]
    if comp:
        out += ["", "## The offline build", "", "| from level | `cargo build --release` s | ui `pnpm build` s |", "| --- | ---: | ---: |"]
        out += [f"| `{r['run']}` | {r['cargo_build_s']:.1f} | {r['ui_build_s']:.1f} |" for r in comp]

    out += load_section(runs)
    out += [
        "",
        "A retry is a refused fetch run again after `BUILD_RETRY_SECS`: under `block` that is the "
        "hold until osv has answered, elsewhere an upstream or proxy failure worth reading in the "
        "run's log. The build is offline and does not touch the proxy, so its time is the same "
        "at every level.",
    ]
    return "\n".join(out) + "\n"


def selftest():
    def f(run, level, phase, c, p, ca=1, pa=1, status="ok", client="x"):
        return {"run": run, "level": level, "phase": phase, "client": client, "status": status,
                "cargo_s": c, "cargo_attempts": ca, "pnpm_s": p, "pnpm_attempts": pa}

    def s(run, level, phase):
        return {"run": run, "level": level, "phase": phase, "server_cpu_s": 3.0, "server_rss_peak_mib": 90, "wall_s": 10}

    runs = [
        f("none", "none", "cold", 10, 5), s("none", "none", "cold"),
        f("none", "none", "warm", 4, 2), s("none", "none", "warm"),
        {"run": "none", "phase": "compile", "cargo_build_s": 300.0, "ui_build_s": 40.0},
        {"run": "block", "level": "block", "phase": "prefetch", "prefetch_s": 12.5, "exit": 0},
        f("block", "block", "cold", 70, 30, ca=4, pa=2), s("block", "block", "cold"),
        f("block", "block", "warm", 5, 2), s("block", "block", "warm"),
        f("load", "block", "load", 80, 30, client="a"), f("load", "block", "load", 90, 40, client="b", status="pnpm-failed"),
        s("load", "block", "load"),
    ]
    md = report(runs)
    assert "| `none` | off | 15.0 = 10.0 + 5.0 | 6.0 = 4.0 + 2.0 |" in md, md
    assert "| `block` | 12.5 | 100.0 (+85.0) = 70.0 + 30.0, 4 retries | 7.0 (+1.0) = 5.0 + 2.0 |" in md, md
    assert "| `none` | 300.0 | 40.0 |" in md, md
    assert "| 2 | off | 110.0 | 120.0 | 130.0 | 100.0 | 10 | 3.0 | 90 | b |" in md, md
    print("selftest ok")


def main():
    if sys.argv[1:] == ["selftest"]:
        selftest()
    elif len(sys.argv) == 2:
        with open(sys.argv[1]) as fh:
            sys.stdout.write(report(load(fh)))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
