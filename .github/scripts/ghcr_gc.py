#!/usr/bin/env python3
"""Delete the GHCR image versions nothing reachable points at any more.

"Untagged" is not "unused" on GHCR: a multi-arch index carries the tag and its
per-arch manifests carry none, and cosign's signatures and attestations hang
off a `sha256-<digest>` tag whose own children are untagged. So this keeps by
reachability, never by tag:

  roots     every version with a tag kept by `tag_kept`: releases and any tag
            it does not know, `next`, the newest `--keep-next` `next-<sha>`,
            and `pr-<n>` while pull request n is open.
  closure   a root's manifest children (recursively), and the version tagged
            `sha256-<hex>[.sig|.att|.sbom]` for every kept `sha256:<hex>`,
            with its own children.
  delete    everything else older than `--grace-hours`: a push uploads the
            per-arch manifests before the index that adopts them.

With `--pr N` (a pull request just closed) the deletions are only what the
image `pr-N` reached and nothing kept still reaches, with no grace: the rest
of the plan is left to the scheduled run.

A manifest that cannot be read aborts the run before anything is deleted:
keeping is decided on complete knowledge or not at all. With `--delete` each
kept tag is resolved again afterwards, and a missing one fails the run.

Usage (GITHUB_TOKEN needs read:packages, and delete:packages for --delete):
  ghcr_gc.py --org batlehub --repo batlehub/batlehub --package batlehub [--package …] [--pr N] [--delete]
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Callable, Iterable

API = "https://api.github.com"
REGISTRY = "ghcr.io"
ACCEPT = ", ".join(
    [
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    ]
)
NEXT_SHA = re.compile(r"next-[0-9a-f]{7,40}")
PR = re.compile(r"pr-([0-9]+)")
ATTACHED = re.compile(r"sha256-([0-9a-f]{64})(?:\.(?:sig|att|sbom))?")


class Unreadable(Exception):
    """A manifest a kept version needs could not be read."""


def tag_kept(tag: str, newest_next: set[str], open_prs: set[int]) -> bool | None:
    """True/False for a tag that decides on its own; None for an attachment tag,
    which follows the digest it names."""
    if ATTACHED.fullmatch(tag):
        return None
    if NEXT_SHA.fullmatch(tag):
        return tag in newest_next
    if m := PR.fullmatch(tag):
        return int(m.group(1)) in open_prs
    return True


def reach(
    starts: Iterable[str],
    by_digest: dict[str, dict],
    attached: dict[str, list[str]],
    manifest: Callable[[str], dict],
) -> set[str]:
    """Every digest `starts` reach through manifest children and attachments."""
    seen: set[str] = set()
    todo = list(starts)
    while todo:
        d = todo.pop()
        if d in seen:
            continue
        seen.add(d)
        todo.extend(attached.get(d, []))
        if d not in by_digest:
            continue
        try:
            m = manifest(d)
        except Exception as e:  # noqa: BLE001 — any failure means incomplete knowledge
            raise Unreadable(f"{d}: {e}") from e
        todo.extend(c["digest"] for c in m.get("manifests", []))
    return seen


def attachments(versions: list[dict]) -> dict[str, list[str]]:
    out: dict[str, list[str]] = {}
    for v in versions:
        for t in v["metadata"]["container"]["tags"]:
            if m := ATTACHED.fullmatch(t):
                out.setdefault("sha256:" + m.group(1), []).append(v["name"])
    return out


def plan(
    versions: list[dict],
    manifest: Callable[[str], dict],
    open_prs: set[int],
    now: dt.datetime,
    keep_next: int,
    grace: dt.timedelta,
) -> tuple[list[dict], list[dict], list[str]]:
    """(kept, deleted, root tags). `versions` are the Packages API's objects:
    `id`, `name` (the digest), `created_at`, `metadata.container.tags`."""
    tags_of = {v["name"]: v["metadata"]["container"]["tags"] for v in versions}
    by_digest = {v["name"]: v for v in versions}
    nexts = sorted(
        (v for v in versions if any(NEXT_SHA.fullmatch(t) for t in tags_of[v["name"]])),
        key=lambda v: v["created_at"],
        reverse=True,
    )
    newest_next = {t for v in nexts[:keep_next] for t in tags_of[v["name"]] if NEXT_SHA.fullmatch(t)}
    attached = attachments(versions)
    roots = [
        v["name"]
        for v in versions
        if any(tag_kept(t, newest_next, open_prs) for t in tags_of[v["name"]])
    ]
    root_tags = sorted(
        t for d in roots for t in tags_of[d] if tag_kept(t, newest_next, open_prs)
    )
    keep = reach(roots, by_digest, attached, manifest)
    cutoff = now - grace
    kept, deleted = [], []
    for v in versions:
        old = dt.datetime.fromisoformat(v["created_at"].replace("Z", "+00:00")) < cutoff
        (deleted if v["name"] not in keep and old else kept).append(v)
    return kept, deleted, root_tags


def pr_plan(
    versions: list[dict],
    manifest: Callable[[str], dict],
    open_prs: set[int],
    now: dt.datetime,
    keep_next: int,
    pr: int,
) -> tuple[list[dict], list[dict], list[str]]:
    """`plan` narrowed to what the closed pull request `pr`'s image reached."""
    kept, deleted, root_tags = plan(versions, manifest, open_prs - {pr}, now, keep_next, dt.timedelta(0))
    tag = f"pr-{pr}"
    by_digest = {v["name"]: v for v in versions}
    mine = reach(
        (v["name"] for v in versions if tag in v["metadata"]["container"]["tags"]),
        by_digest, attachments(versions), manifest,
    )
    return kept, [v for v in deleted if v["name"] in mine], root_tags


def _request(url: str, headers: dict, method: str = "GET") -> urllib.request.Request:
    return urllib.request.Request(url, headers=headers, method=method)


class Ghcr:
    def __init__(self, org: str, token: str):
        self.org, self.token = org, token
        self.api_headers = {"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"}
        self._registry_tokens: dict[str, str] = {}

    def api(self, path: str, method: str = "GET"):
        with urllib.request.urlopen(_request(API + path, self.api_headers, method)) as r:
            body = r.read()
            return json.loads(body) if body else None

    def versions(self, package: str) -> list[dict]:
        out, page = [], 1
        q = urllib.parse.quote(package, safe="")
        while True:
            batch = self.api(f"/orgs/{self.org}/packages/container/{q}/versions?per_page=100&page={page}")
            out += batch
            if len(batch) < 100:
                return out
            page += 1

    def open_prs(self, repo: str) -> set[int]:
        out, page = set(), 1
        while True:
            batch = self.api(f"/repos/{repo}/pulls?state=open&per_page=100&page={page}")
            out |= {p["number"] for p in batch}
            if len(batch) < 100:
                return out
            page += 1

    def _registry_token(self, image: str) -> str:
        if image not in self._registry_tokens:
            basic = base64.b64encode(f"x:{self.token}".encode()).decode()
            url = f"https://{REGISTRY}/token?scope=repository:{image}:pull&service={REGISTRY}"
            with urllib.request.urlopen(_request(url, {"Authorization": f"Basic {basic}"})) as r:
                self._registry_tokens[image] = json.load(r)["token"]
        return self._registry_tokens[image]

    def manifest(self, image: str, ref: str, method: str = "GET") -> dict:
        headers = {"Authorization": f"Bearer {self._registry_token(image)}", "Accept": ACCEPT}
        with urllib.request.urlopen(_request(f"https://{REGISTRY}/v2/{image}/manifests/{ref}", headers, method)) as r:
            return json.load(r) if method == "GET" else {}

    def delete(self, package: str, version_id: int) -> None:
        q = urllib.parse.quote(package, safe="")
        self.api(f"/orgs/{self.org}/packages/container/{q}/versions/{version_id}", "DELETE")


def describe(v: dict) -> str:
    tags = ",".join(v["metadata"]["container"]["tags"]) or "-"
    return f"{v['name']}  {v['created_at']}  {tags}"


def main(argv: Iterable[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--org", required=True)
    p.add_argument("--repo", required=True, help="owner/name, for its open pull requests")
    p.add_argument("--package", action="append", required=True)
    p.add_argument("--keep-next", type=int, default=10)
    p.add_argument("--grace-hours", type=float, default=24)
    p.add_argument("--pr", type=int, help="only what this closed pull request's image reached")
    p.add_argument("--delete", action="store_true", help="without it, only print the plan")
    a = p.parse_args(argv)
    token = os.environ.get("GITHUB_TOKEN") or sys.exit("GITHUB_TOKEN is not set")
    gh = Ghcr(a.org, token)
    open_prs = gh.open_prs(a.repo)
    now = dt.datetime.now(dt.timezone.utc)
    summary = [f"## GHCR cleanup ({'delete' if a.delete else 'dry run'})", ""]
    failed = False
    for package in a.package:
        image = f"{a.org}/{package}"
        versions = gh.versions(package)
        try:
            fetch = lambda d: gh.manifest(image, d)  # noqa: E731
            if a.pr is None:
                kept, deleted, root_tags = plan(
                    versions, fetch, open_prs, now, a.keep_next, dt.timedelta(hours=a.grace_hours)
                )
            else:
                kept, deleted, root_tags = pr_plan(versions, fetch, open_prs, now, a.keep_next, a.pr)
        except Unreadable as e:
            print(f"::error::{package}: a manifest could not be read, nothing deleted: {e}")
            failed = True
            continue
        line = f"{package}: {len(versions)} versions, keep {len(kept)}, delete {len(deleted)}"
        print(line)
        summary += [f"- **{line}**", "", "<details><summary>to delete</summary>", "", "```"]
        summary += [describe(v) for v in deleted] + ["```", "", "</details>", ""]
        for v in deleted:
            print(f"  {'delete' if a.delete else 'would delete'} {describe(v)}")
            if a.delete:
                gh.delete(package, v["id"])
        if a.delete:
            for t in root_tags:
                try:
                    gh.manifest(image, t, "HEAD")
                except urllib.error.HTTPError as e:
                    print(f"::error::{image}:{t} no longer resolves after the cleanup ({e.code})")
                    failed = True
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a", encoding="utf-8") as f:
            f.write("\n".join(summary) + "\n")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
