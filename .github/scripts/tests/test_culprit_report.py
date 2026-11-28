"""culprit_report.py's section, against answers recorded from the real tool.

`findings-2026-11-28.json` is `culprit findings --json` (culprit 0.6.4) after
four `tests/heavy/authz.sh` targets ran against a fresh database with
pg_stat_statements: eight duplicate indexes (dropped since by migration 074),
two heavy `security_daily` upserts and one unencrypted-connections finding.
`lint-drop-column.json` and `lint-clean.json` are `culprit lint-sql --json` the
same day, for `ALTER TABLE local_packages DROP COLUMN name;` and `SELECT 1;`,
and `top-2026-11-28.json` is `culprit top --json` on the scan the findings came
from (their query ids match).
"""

import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import culprit_report  # noqa: E402

FIXTURES = Path(__file__).resolve().parent / "fixtures" / "culprit_report"
FINDINGS = FIXTURES / "findings-2026-11-28.json"
DUP = "duplicate-index:public.user_tokens.idx_user_tokens_hash"
TLS = "unencrypted-connections:culprit_bh"


def run(findings, baseline_text="", lint=None, top=None):
    with tempfile.TemporaryDirectory() as d:
        base = Path(d) / "baseline.txt"
        base.write_text(baseline_text, encoding="utf-8")
        argv = ["--findings", str(findings), "--baseline", str(base)]
        if lint is not None:
            argv += ["--lint", str(lint)]
        if top is not None:
            argv += ["--top", str(top)]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = culprit_report.main(argv)
    return code, out.getvalue()


class CulpritReport(unittest.TestCase):
    def test_every_stable_finding_is_new_against_an_empty_baseline(self):
        code, md = run(FINDINGS)
        self.assertEqual(code, 0)
        self.assertIn("**9 finding(s) not in", md)
        self.assertIn(f"`{DUP}`", md)
        self.assertIn(f"`{TLS}`", md)

    def test_query_findings_are_listed_never_compared(self):
        _, md = run(FINDINGS)
        self.assertIn("Heaviest statements flagged (2 of 2", md)
        self.assertIn("An insert into security_daily", md)
        self.assertNotIn("`heavy-query:", md)

    def test_a_baselined_finding_is_known_and_a_stale_entry_is_named(self):
        _, md = run(FINDINGS, f"{TLS}  # CI talks to Postgres in clear\nnot-seen:x\n")
        self.assertIn("**8 finding(s) not in", md)
        self.assertIn("1 known finding(s)", md)
        self.assertIn("`not-seen:x`", md)
        self.assertNotIn(f"`{TLS}`", md.split("1 known")[0])

    def test_a_missing_report_says_not_run_not_clean(self):
        code, md = run(FIXTURES / "absent.json")
        self.assertEqual(code, 0)
        self.assertIn("culprit produced no report", md)
        self.assertNotIn("No finding outside", md)

    def test_lint_issues_clean_and_unreadable(self):
        _, md = run(FINDINGS, lint=FIXTURES / "lint-drop-column.json")
        self.assertIn("1 issue(s)", md)
        self.assertIn("sql-lint:workload-break:public.local_packages.name", md)
        _, md = run(FINDINGS, lint=FIXTURES / "lint-clean.json")
        self.assertIn("found no issue in the changed migrations", md)
        _, md = run(FINDINGS, lint=FIXTURES / "absent.json")
        self.assertIn("produced no report for the changed migrations", md)

    def test_a_flagged_statement_shows_its_sql_from_top(self):
        _, md = run(FINDINGS, top=FIXTURES / "top-2026-11-28.json")
        self.assertIn("`INSERT INTO security_daily (registry, day,", md)
        _, md = run(FINDINGS, top=FIXTURES / "absent.json")
        self.assertNotIn("`INSERT INTO", md)

    def test_an_excerpt_is_one_line_bounded_and_backtick_free(self):
        ex = culprit_report.sql_excerpt("SELECT `a`\n  FROM t " + "x" * 300)
        self.assertNotIn("`", ex)
        self.assertNotIn("\n", ex)
        self.assertEqual(len(ex), culprit_report.SQL_CHARS)

    def test_a_pipe_in_a_title_cannot_break_the_table(self):
        self.assertEqual(culprit_report.cell("a | b\nc"), "a \\| b c")


if __name__ == "__main__":
    unittest.main()
