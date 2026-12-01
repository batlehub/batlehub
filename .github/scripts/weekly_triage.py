"""Weekly triage: what the scanners found this week, sorted by Claude before a human looks.

Reads the SonarCloud issues and the GitHub code-scanning alerts (CodeQL, Semgrep,
Trivy, postmortem: every tool that uploads SARIF) created since `--since`, drops
those already judged in `.github/triage/decisions.jsonl`, and sends the rest to
the Message Batches API: Haiku first, Sonnet for what Haiku escalates. Writes a
Markdown report; with `--dry-run` (or no ANTHROPIC_API_KEY) it lists the new
findings without calling Claude.

A finding is identified by the scanner's own stable id (Sonar issue key,
code-scanning alert number), never by its line, which moves on every analysis.
"""

import argparse
import json
import os
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DECISIONS = ROOT / ".github" / "triage" / "decisions.jsonl"
SONAR = "https://sonarcloud.io"
MODELS = (("claude-haiku-5-5", "low"), ("claude-sonnet-5-5", "medium"))
VERDICT = {
    "type": "json_schema",
    "schema": {
        "type": "object",
        "additionalProperties": False,
        "required": ["verdict", "reason"],
        "properties": {
            "verdict": {"type": "string", "enum": ["real", "false-positive", "escalate"]},
            "reason": {"type": "string"},
        },
    },
}
SYSTEM = """You triage one static-analysis finding in BatleHub, a Rust (actix-web) and Vue
package-registry proxy. You get the finding and the code around it. Answer:
- real: the code does what the rule warns about, on a path that ships;
- false-positive: it does not, or only in test, fuzz or example code, or the
  flagged construct is required by a wire protocol (MD5/SHA-1 that a package
  manager's format mandates is not a weakness here);
- escalate: you cannot tell from this context.
Give the reason in one or two sentences a maintainer can check against the code.
Never answer real or false-positive on a guess: escalate instead."""


def get_json(url, token=None):
    req = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json"})
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    with urllib.request.urlopen(req, timeout=60) as resp:
        return json.load(resp)


def sonar_findings(doc):
    return [
        {
            "fp": f"sonar:{i['key']}",
            "tool": "SonarCloud",
            "rule": i["rule"],
            "path": i["component"].split(":", 1)[-1],
            "line": i.get("line"),
            "message": i["message"],
        }
        for i in doc["issues"]
    ]


def code_scanning_findings(alerts, since):
    out = []
    for a in alerts:
        if a["created_at"] < since:
            continue
        loc = a["most_recent_instance"]["location"]
        out.append(
            {
                "fp": f"code-scanning:{a['number']}",
                "tool": a["tool"]["name"],
                "rule": a["rule"]["id"],
                "path": loc["path"],
                "line": loc.get("start_line"),
                "message": a["most_recent_instance"]["message"]["text"],
            }
        )
    return out


def decided(path=DECISIONS):
    if not path.exists():
        return set()
    lines = path.read_text().splitlines()
    return {json.loads(line)["fp"] for line in lines if line.strip()}


def context(path, line, root=ROOT, radius=15):
    src = root / path
    if not line or not src.is_file():
        return "(no source in the checkout)"
    lines = src.read_text(errors="replace").splitlines()
    lo, hi = max(line - radius, 1), min(line + radius, len(lines))
    return "\n".join(f"{n:>5}{'>' if n == line else ' '} {lines[n - 1]}" for n in range(lo, hi + 1))


def request(custom_id, finding, model, effort, root=ROOT):
    prompt = (
        f"Tool: {finding['tool']}\nRule: {finding['rule']}\n"
        f"File: {finding['path']}:{finding['line']}\nMessage: {finding['message']}\n\n"
        f"```\n{context(finding['path'], finding['line'], root)}\n```"
    )
    return {
        "custom_id": custom_id,
        "params": {
            "model": model,
            "max_tokens": 1024,
            "system": [{"type": "text", "text": SYSTEM, "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": prompt}],
            "output_config": {"effort": effort, "format": VERDICT},
        },
    }


def run_batch(client, requests, poll=60, timeout=7200):
    batch = client.messages.batches.create(requests=requests)
    deadline = time.monotonic() + timeout
    while batch.processing_status != "ended":
        if time.monotonic() > deadline:
            raise SystemExit(f"batch {batch.id} still running after {timeout} s")
        time.sleep(poll)
        batch = client.messages.batches.retrieve(batch.id)
    verdicts = {}
    for r in client.messages.batches.results(batch.id):
        if r.result.type == "succeeded":
            text = next(b.text for b in r.result.message.content if b.type == "text")
            verdicts[r.custom_id] = json.loads(text)
        else:
            verdicts[r.custom_id] = {"verdict": "escalate", "reason": f"batch request {r.result.type}"}
    return verdicts


def triage(client, findings, root=ROOT):
    verdicts, todo = {}, {f"f{n}": f for n, f in enumerate(findings)}
    for model, effort in MODELS:
        if not todo:
            break
        got = run_batch(client, [request(cid, f, model, effort, root) for cid, f in todo.items()])
        for cid, v in got.items():
            verdicts[todo[cid]["fp"]] = {**v, "model": model}
        todo = {cid: f for cid, f in todo.items() if got.get(cid, {}).get("verdict") == "escalate"}
    return verdicts


def report(findings, verdicts, since):
    head = f"## Weekly triage: {len(findings)} new finding(s) since {since}\n"
    if not findings:
        return head
    order = {"real": 0, "escalate": 1, "false-positive": 2, None: 3}
    rows = sorted(findings, key=lambda f: order[verdicts.get(f["fp"], {}).get("verdict")])
    out = [head, "| Verdict | Tool | Rule | Where | Reason | fp |", "| --- | --- | --- | --- | --- | --- |"]
    for f in rows:
        v = verdicts.get(f["fp"], {})
        reason = v.get("reason", f["message"]).replace("|", "\\|").replace("\n", " ")
        out.append(
            f"| {v.get('verdict', 'untriaged')} | {f['tool']} | `{f['rule']}` "
            f"| `{f['path']}:{f['line']}` | {reason} | `{f['fp']}` |"
        )
    out.append(
        "\nA verdict a maintainer confirms goes into `.github/triage/decisions.jsonl` "
        "(`fp`, `verdict`, `reason`, `date`) so next week skips it; a false positive that "
        "comes back every week is closed in the scanner's configuration instead."
    )
    return "\n".join(out) + "\n"


def collect(since, repo, sonar_project, token):
    q = urllib.parse.urlencode(
        {"componentKeys": sonar_project, "resolved": "false", "createdAfter": since, "ps": 500}
    )
    findings = sonar_findings(get_json(f"{SONAR}/api/issues/search?{q}"))
    page = 1
    while True:
        alerts = get_json(
            f"https://api.github.com/repos/{repo}/code-scanning/alerts?state=open&per_page=100&page={page}",
            token,
        )
        findings += code_scanning_findings(alerts, since)
        if len(alerts) < 100:
            break
        page += 1
    known = decided()
    return [f for f in findings if f["fp"] not in known]


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--since", required=True, help="ISO date, e.g. 2026-11-24")
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "batlehub/batlehub"))
    p.add_argument("--sonar-project", default="batleforc_batlehub")
    p.add_argument("--dry-run", action="store_true", help="list the new findings, call no model")
    args = p.parse_args(argv)
    findings = collect(args.since, args.repo, args.sonar_project, os.environ.get("GITHUB_TOKEN"))
    verdicts = {}
    if findings and not args.dry_run and os.environ.get("ANTHROPIC_API_KEY"):
        import anthropic

        verdicts = triage(anthropic.Anthropic(), findings)
    elif findings and not args.dry_run:
        print("ANTHROPIC_API_KEY is not set: the findings are listed untriaged", file=sys.stderr)
    sys.stdout.write(report(findings, verdicts, args.since))


if __name__ == "__main__":
    main()
