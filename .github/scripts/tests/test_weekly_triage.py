"""weekly_triage.py, with SonarCloud, GitHub and the Batch API replaced.

`sonar_issues.json` is api/issues/search as sonarcloud.io answered it on
2026-12-01 for `batleforc_batlehub` (createdAfter=2026-11-01, ps=3), trimmed to
the fields the script reads, with the issue keys replaced by `issue-key-N`
(gitleaks reads a Sonar key as a generic API key). `code_scanning_alerts.json` is three alerts from
GET /repos/batlehub/batlehub/code-scanning/alerts the same day (one Semgrep,
two Trivy, one of them older than the window), trimmed the same way.
The batch client is a fake with the SDK's attribute shape.
"""

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from types import SimpleNamespace as NS
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import weekly_triage  # noqa: E402

FIXTURES = Path(__file__).resolve().parent / "fixtures" / "weekly_triage"
SINCE = "2026-11-01"


def load(name):
    return json.loads((FIXTURES / name).read_text())


class FakeBatches:
    """Answers each request with `answer(model, custom_id)`; ends on the first retrieve."""

    def __init__(self, answer):
        self.answer, self.sent = answer, []

    def create(self, requests):
        self.sent.append(requests)
        return NS(id=f"b{len(self.sent)}", processing_status="in_progress")

    def retrieve(self, batch_id):
        return NS(id=batch_id, processing_status="ended")

    def results(self, batch_id):
        reqs = self.sent[int(batch_id[1:]) - 1]
        for r in reqs:
            v = self.answer(r["params"]["model"], r["custom_id"])
            if v is None:
                yield NS(custom_id=r["custom_id"], result=NS(type="errored"))
                continue
            block = NS(type="text", text=json.dumps(v))
            yield NS(custom_id=r["custom_id"], result=NS(type="succeeded", message=NS(content=[block])))


def fake_client(answer):
    return NS(messages=NS(batches=FakeBatches(answer)))


class Parse(unittest.TestCase):
    def test_sonar_issue_keeps_its_key_and_drops_the_project_prefix(self):
        f = weekly_triage.sonar_findings(load("sonar_issues.json"))
        self.assertEqual(len(f), 3)
        self.assertEqual(f[0]["fp"], "sonar:issue-key-1")
        self.assertEqual(f[0]["path"], "cli/src/local/client_setup/mod.rs")
        self.assertEqual(f[0]["line"], 2995)

    def test_code_scanning_drops_alerts_older_than_the_window(self):
        f = weekly_triage.code_scanning_findings(load("code_scanning_alerts.json"), SINCE)
        self.assertEqual([x["fp"] for x in f], ["code-scanning:2121", "code-scanning:2090"])
        self.assertEqual(f[0]["tool"], "Semgrep OSS")
        self.assertEqual(f[0]["path"], "crates/core/src/services/openpgp/mod.rs")

    def test_decisions_file_lists_judged_fingerprints(self):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "decisions.jsonl"
            p.write_text('{"fp": "sonar:A", "verdict": "false-positive"}\n\n{"fp": "code-scanning:7"}\n')
            self.assertEqual(weekly_triage.decided(p), {"sonar:A", "code-scanning:7"})
            self.assertEqual(weekly_triage.decided(Path(d) / "absent.jsonl"), set())

    def test_repository_decisions_file_parses(self):
        weekly_triage.decided()


class Context(unittest.TestCase):
    def test_marks_the_flagged_line_and_clips_at_file_edges(self):
        with tempfile.TemporaryDirectory() as d:
            (Path(d) / "a.rs").write_text("\n".join(f"l{n}" for n in range(1, 6)))
            ctx = weekly_triage.context("a.rs", 2, root=Path(d), radius=1)
        self.assertEqual(ctx.splitlines(), ["    1  l1", "    2> l2", "    3  l3"])

    def test_missing_file_or_line_says_so(self):
        self.assertEqual(weekly_triage.context("usr/local/bin/trivy", 1), "(no source in the checkout)")
        self.assertEqual(weekly_triage.context("README.md", None), "(no source in the checkout)")


class Triage(unittest.TestCase):
    def setUp(self):
        self.findings = weekly_triage.code_scanning_findings(load("code_scanning_alerts.json"), SINCE)

    def test_request_is_cached_structured_and_carries_the_code(self):
        r = weekly_triage.request("f0", self.findings[0], "claude-haiku-5-5", "low")
        self.assertEqual(r["custom_id"], "f0")
        p = r["params"]
        self.assertEqual(p["system"][0]["cache_control"], {"type": "ephemeral"})
        self.assertEqual(p["output_config"], {"effort": "low", "format": weekly_triage.VERDICT})
        self.assertIn("crates/core/src/services/openpgp/mod.rs:752", p["messages"][0]["content"])
        self.assertIn("  752>", p["messages"][0]["content"])

    def test_only_escalations_go_to_the_second_model(self):
        def answer(model, cid):
            if model == "claude-haiku-5-5":
                return {"verdict": "escalate" if cid == "f0" else "false-positive", "reason": "h"}
            return {"verdict": "real", "reason": "s"}

        client = fake_client(answer)
        with mock.patch.object(weekly_triage.time, "sleep"):
            v = weekly_triage.triage(client, self.findings)
        sent = client.messages.batches.sent
        self.assertEqual([len(b) for b in sent], [2, 1])
        self.assertEqual(sent[1][0]["params"]["model"], "claude-sonnet-5-5")
        self.assertEqual(v["code-scanning:2121"], {"verdict": "real", "reason": "s", "model": "claude-sonnet-5-5"})
        self.assertEqual(v["code-scanning:2090"]["verdict"], "false-positive")

    def test_a_failed_request_is_escalated_not_dropped(self):
        client = fake_client(lambda model, cid: None)
        with mock.patch.object(weekly_triage.time, "sleep"):
            v = weekly_triage.triage(client, self.findings[:1])
        self.assertEqual(v["code-scanning:2121"]["verdict"], "escalate")
        self.assertEqual(len(client.messages.batches.sent), 2)

    def test_a_batch_that_never_ends_fails_loud(self):
        client = fake_client(lambda m, c: None)
        client.messages.batches.retrieve = lambda bid: NS(id=bid, processing_status="in_progress")
        with mock.patch.object(weekly_triage.time, "sleep"), self.assertRaises(SystemExit):
            weekly_triage.run_batch(client, [], timeout=-1)


class Report(unittest.TestCase):
    def test_real_first_and_pipes_escaped(self):
        f = weekly_triage.code_scanning_findings(load("code_scanning_alerts.json"), SINCE)
        v = {
            "code-scanning:2121": {"verdict": "false-positive", "reason": "a | b"},
            "code-scanning:2090": {"verdict": "real", "reason": "r"},
        }
        rows = [line for line in weekly_triage.report(f, v, SINCE).splitlines() if line.startswith("| ")]
        self.assertTrue(rows[2].startswith("| real |"))
        self.assertIn("a \\| b", rows[3])

    def test_empty_week(self):
        self.assertEqual(weekly_triage.report([], {}, SINCE), f"## Weekly triage: 0 new finding(s) since {SINCE}\n")


class Main(unittest.TestCase):
    def test_skips_decided_findings_and_warns_without_a_key(self):
        def get_json(url, token=None):
            return load("sonar_issues.json") if "sonarcloud" in url else load("code_scanning_alerts.json")

        out, err = io.StringIO(), io.StringIO()
        with (
            mock.patch.object(weekly_triage, "get_json", get_json),
            mock.patch.object(weekly_triage, "decided", lambda: {"sonar:issue-key-1"}),
            mock.patch.dict("os.environ", {}, clear=True),
            redirect_stdout(out),
            redirect_stderr(err),
        ):
            weekly_triage.main(["--since", SINCE])
        self.assertIn("4 new finding(s)", out.getvalue())
        self.assertNotIn("issue-key-1", out.getvalue())
        self.assertIn("ANTHROPIC_API_KEY", err.getvalue())


if __name__ == "__main__":
    unittest.main()
