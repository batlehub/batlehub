"""Diff BatleHub's Nexus REST answers against a real Nexus Repository's.

Usage: nexus_rest_diff.py <calls.json> <known.txt>

`calls.json` is a list of `{"call", "nexus": {"status", "body", "location"},
"batlehub": {…}}`, one per REST call made to both with the same query. Bodies
are compared after dropping what differs by construction (ids, timestamps,
the origin in a URL); every remaining difference is a finding unless
`known.txt` names it (`<call> <json path> <reason>`, one per line). A list
of assets or components is matched item by item on its path or coordinate,
so one item only one side lists is one finding, at `<list>[]~<key>`; a known
line may then name the key with a regex: `<call> <list>[]~<regex> <reason>`.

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
    "blobUpdated",
    "siesta-faultid",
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
    elif isinstance(a, list) and isinstance(b, list) and keyed(a + b):
        ka, kb = {key(x): x for x in a}, {key(y): y for y in b}
        for k in sorted(set(ka) | set(kb)):
            if k not in kb:
                out.append((f"{path}[]~{k}", "missing here", ""))
            elif k not in ka:
                out.append((f"{path}[]~{k}", "not in Nexus", ""))
            else:
                diff(ka[k], kb[k], f"{path}[0]", out)
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            out.append((path, "length", f"nexus {len(a)} batlehub {len(b)}"))
        for i, (x, y) in enumerate(zip(a, b)):
            diff(x, y, f"{path}[{i}]", out)
    elif a != b:
        out.append((path, "value", f"nexus {json.dumps(a)[:80]} batlehub {json.dumps(b)[:80]}"))


def key(item):
    """An asset by its path, a component by its coordinate."""
    if "path" in item:
        return item["path"].lstrip("/")
    return ":".join(str(item.get(k) or "") for k in ("group", "name", "version"))


def keyed(items):
    return bool(items) and all(
        isinstance(i, dict) and ("path" in i or ("name" in i and "version" in i)) for i in items
    )


def generic(path):
    return re.sub(r"\[\d+\]", "[]", path)


def main():
    calls = json.load(open(sys.argv[1], encoding="utf-8"))
    known = set()
    patterns = []
    for line in open(sys.argv[2], encoding="utf-8"):
        line = line.strip()
        if line and not line.startswith("#"):
            call, path = line.split()[:2]
            if "~" in path:
                where, _, regex = path.partition("~")
                patterns.append((call, where, re.compile(regex)))
            else:
                known.add((call, path))

    def is_known(call, path):
        if (call, path) in known:
            return True
        where, _, k = path.partition("~")
        return bool(k) and any(c == call and w == where and r.search(k) for c, w, r in patterns)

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
            hit = is_known(c["call"], generic(path))
            unknown += not hit
            mark = "known" if hit else "NEW  "
            print(f"{mark} {c['call']} {generic(path)} {what}: {detail}")
    print(f"{unknown} unknown difference(s) over {len(calls)} call(s)")
    return 1 if unknown else 0


if __name__ == "__main__":
    sys.exit(main())
