#!/usr/bin/env python3
"""The soak's database section: culprit's findings after the load, as Markdown.

Report-only (security-scanning.md § The scale): this script never fails the
job. It prints a section for the soak comment and exits 0, including when
culprit produced nothing, because a scan that did not run must read as "not
run" and never as "clean".

A finding is compared with `perf/culprit-baseline.txt` by its id, which culprit
derives from the check and the object (`duplicate-index:public.t.idx`), so it is
the same from one run to the next. Query findings are the exception: their id
carries pg_stat_statements' queryid and two timestamps, and the queryid hashes
relation OIDs, which differ in every fresh database. They are listed as the
run's heaviest statements, never as new or known.

Usage:
  culprit_report.py --findings F.json --baseline B.txt [--lint L.json] [--top T.json]
"""

import argparse
import json
import sys
from pathlib import Path

TOP_QUERIES = 5


def load_json(path):
    """The parsed document, or None when the file is missing or not JSON."""
    if not path:
        return None
    try:
        return json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def load_baseline(path):
    """Accepted ids: one per line, `#` starts a comment (the reason)."""
    try:
        lines = Path(path).read_text(encoding="utf-8").splitlines()
    except OSError:
        return set()
    return {line.split("#", 1)[0].strip() for line in lines} - {""}


def is_query(finding):
    return (finding.get("subject") or {}).get("kind") == "query"


def cell(text):
    """One Markdown table cell: no pipe or newline can break the row."""
    return " ".join(str(text or "").replace("|", "\\|").split())


def finding_rows(findings):
    rows = ["| severity | finding | id | suggested fix |", "| --- | --- | --- | --- |"]
    for f in findings:
        fix = (f.get("fix") or {}).get("summary")
        rows.append(
            f"| {cell(f.get('severity'))} | {cell(f.get('title'))} "
            f"| `{cell(f.get('id'))}` | {cell(fix)} |"
        )
    return rows


def score(finding):
    return (finding.get("impact") or {}).get("score") or 0


SQL_CHARS = 160


def statement_texts(top_doc):
    """Query id -> its SQL, from `culprit top --json`: findings carry no text."""
    queries = top_doc.get("queries") if isinstance(top_doc, dict) else None
    if not isinstance(queries, list):
        return {}
    return {q.get("id"): q.get("text") for q in queries if isinstance(q, dict) and q.get("text")}


def sql_excerpt(text):
    """The statement on one line, cut short, safe inside inline code."""
    flat = " ".join(str(text).split()).replace("`", "'")
    return flat if len(flat) <= SQL_CHARS else flat[: SQL_CHARS - 1] + "…"


def baseline_section(stable, baseline):
    """New findings as a table, then the known and the stale baseline entries."""
    new = [f for f in stable if f.get("id") not in baseline]
    known = [f for f in stable if f.get("id") in baseline]
    gone = sorted(baseline - {f.get("id") for f in stable})
    if new:
        out = [f"**{len(new)} finding(s) not in `perf/culprit-baseline.txt`:**", ""]
        out += finding_rows(new)
    else:
        out = ["No finding outside `perf/culprit-baseline.txt`."]
    out.append("")
    if known:
        out += [f"{len(known)} known finding(s), accepted in the baseline.", ""]
    if gone:
        listed = ", ".join(f"`{cell(i)}`" for i in gone)
        out += [f"Accepted in the baseline but not seen this run (remove them if fixed): {listed}", ""]
    return out


def statement_sql(finding, texts):
    """The SQL of the first statement the finding names that `top` knows."""
    ids = (r.get("id") for r in finding.get("queries") or [])
    return next((texts[i] for i in ids if i in texts), None)


def queries_section(queries, texts):
    """The heaviest flagged statements, each with its SQL when known."""
    if not queries:
        return []
    out = [
        f"Heaviest statements flagged ({min(len(queries), TOP_QUERIES)} of {len(queries)},"
        " counted from the statistics reset at the end of the warm-up):",
        "",
    ]
    for q in queries[:TOP_QUERIES]:
        out.append(f"- {cell(q.get('title'))}")
        sql = statement_sql(q, texts)
        if sql:
            out.append(f"  `{cell(sql_excerpt(sql))}`")
    out.append("")
    return out


def lint_section(lint_doc):
    """`lint-sql` on the changed migrations; nothing when it was not asked for."""
    if lint_doc is None:
        return []
    lint = lint_doc.get("findings") if isinstance(lint_doc, dict) else None
    if not isinstance(lint, list):
        return ["`culprit lint-sql` produced no report for the changed migrations.", ""]
    if not lint:
        return ["`culprit lint-sql` found no issue in the changed migrations.", ""]
    head = f"**`culprit lint-sql` on the changed migrations: {len(lint)} issue(s).**"
    return [head, "", *finding_rows(lint), ""]


def render(findings_doc, baseline, lint_doc, texts=None):
    out = ["## Database (culprit)", ""]
    if not isinstance(findings_doc, dict) or not isinstance(findings_doc.get("findings"), list):
        out += [
            "culprit produced no report, so nothing is known about the database",
            "after this run (not \"clean\"). The job log says why.",
        ]
        return "\n".join(out) + "\n"
    findings = findings_doc["findings"]
    stable = [f for f in findings if not is_query(f)]
    queries = sorted((f for f in findings if is_query(f)), key=score, reverse=True)
    out += baseline_section(stable, baseline)
    out += queries_section(queries, texts or {})
    out += lint_section(lint_doc)
    return "\n".join(out)


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--findings", required=True)
    p.add_argument("--baseline", required=True)
    p.add_argument("--lint")
    p.add_argument("--top", help="`culprit top --json`, for the flagged statements' SQL")
    a = p.parse_args(argv)
    lint = load_json(a.lint) if a.lint else None
    if a.lint and lint is None:
        lint = {}  # asked for and unreadable: say so rather than omit it
    texts = statement_texts(load_json(a.top)) if a.top else {}
    sys.stdout.write(render(load_json(a.findings), load_baseline(a.baseline), lint, texts))
    return 0


if __name__ == "__main__":
    sys.exit(main())
