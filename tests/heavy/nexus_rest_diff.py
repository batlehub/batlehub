"""Diff BatleHub's Nexus REST answers against a real Nexus Repository's.

Usage: nexus_rest_diff.py <calls.json> <known.txt>

`calls.json` is a list of `{"call", "nexus": {"status", "body", "location"},
"batlehub": {…}}`, one per REST call made to both with the same query. Bodies
are compared after dropping what differs by construction (ids, timestamps,
the origin in a URL); every remaining difference is a finding unless
`known.txt` names it (`<call> <json path> <reason>`, one per line).

Exit 0 when every finding is known, 1 otherwise. Prints every finding, known
or not, so the run records what the two servers disagree on.
"""

import json
import re
import sys

# Values that differ between two servers holding the same content.
VOLATILE = {
    "id",
    "lastModified",
    "blobCreated",
    "lastDownloaded",
    "uploader",
    "uploaderIp",
    "continuationToken",
}
ORIGIN = re.compile(r"^https?://[^/]+")


def normalise(value, key=None):
    if isinstance(value, dict):
        return {k: normalise(v, k) for k, v in value.items()}
    if isinstance(value, list):
        items = [normalise(v) for v in value]
        return sorted(items, key=lambda v: json.dumps(v, sort_keys=True))
    if key in VOLATILE:
        return None if value is None else "<volatile>"
    if isinstance(value, str) and key in ("downloadUrl", "url"):
        return ORIGIN.sub("", value)
    return value


def diff(a, b, path, out):
    """Findings between Nexus's `a` and BatleHub's `b` at `path`."""
    if isinstance(a, dict) and isinstance(b, dict):
        for k in sorted(set(a) | set(b)):
            p = f"{path}.{k}"
            if k not in b:
                out.append((p, "missing here", json.dumps(a[k])[:120]))
            elif k not in a:
                out.append((p, "not in Nexus", json.dumps(b[k])[:120]))
            else:
                diff(a[k], b[k], p, out)
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            out.append((path, "length", f"nexus {len(a)} batlehub {len(b)}"))
        for i, (x, y) in enumerate(zip(a, b)):
            diff(x, y, f"{path}[{i}]", out)
    elif a != b:
        out.append((path, "value", f"nexus {json.dumps(a)[:80]} batlehub {json.dumps(b)[:80]}"))


def generic(path):
    return re.sub(r"\[\d+\]", "[]", path)


def main():
    calls = json.load(open(sys.argv[1], encoding="utf-8"))
    known = set()
    for line in open(sys.argv[2], encoding="utf-8"):
        line = line.strip()
        if line and not line.startswith("#"):
            call, path = line.split()[:2]
            known.add((call, path))
    unknown = 0
    for c in calls:
        findings = []
        n, b = c["nexus"], c["batlehub"]
        if n["status"] != b["status"]:
            findings.append(("status", "value", f"nexus {n['status']} batlehub {b['status']}"))
        if n.get("location") or b.get("location"):
            ln, lb = (ORIGIN.sub("", x.get("location") or "") for x in (n, b))
            if ln != lb:
                findings.append(("location", "value", f"nexus {ln} batlehub {lb}"))
        if isinstance(n.get("body"), (dict, list)) or isinstance(b.get("body"), (dict, list)):
            diff(normalise(n.get("body")), normalise(b.get("body")), "$", findings)
        for path, what, detail in findings:
            is_known = (c["call"], generic(path)) in known
            unknown += not is_known
            mark = "known" if is_known else "NEW  "
            print(f"{mark} {c['call']} {generic(path)} {what}: {detail}")
    print(f"{unknown} unknown difference(s) over {len(calls)} call(s)")
    return 1 if unknown else 0


if __name__ == "__main__":
    sys.exit(main())
