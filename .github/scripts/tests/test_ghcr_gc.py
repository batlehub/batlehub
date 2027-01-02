"""ghcr_gc.py — reachability cleanup of the GHCR image packages.

`fixtures/ghcr_gc/batlehub.json` is the real `batlehub` package, recorded on
2027-01-02: the Packages API's versions (trimmed to the fields read) and every
manifest the plan fetched, with the pull requests open at that moment.
"""

import datetime as dt
import io
import json
import sys
import unittest
import urllib.error
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import ghcr_gc as g  # noqa: E402

FIXTURE = json.loads((Path(__file__).parent / "fixtures/ghcr_gc/batlehub.json").read_text())
NOW = dt.datetime.fromisoformat(FIXTURE["recorded"])
DAY = dt.timedelta(hours=24)


def tags(v):
    return v["metadata"]["container"]["tags"]


def recorded(open_prs=None):
    return g.plan(
        FIXTURE["versions"],
        FIXTURE["manifests"].__getitem__,
        set(FIXTURE["open_prs"] if open_prs is None else open_prs),
        NOW,
        10,
        DAY,
    )


def version(n, digest, tag_list, age_days):
    created = (NOW - dt.timedelta(days=age_days)).isoformat().replace("+00:00", "Z")
    return {"id": n, "name": digest, "created_at": created, "metadata": {"container": {"tags": tag_list}}}


def hexd(n):
    return f"{n:064x}"


def next_estate(count):
    """`count` next-<sha> indexes, one a day, each with two per-arch children
    and a cosign attachment; `next` on the newest."""
    versions, manifests, n = [], {}, 0
    for i in range(count):
        index, amd, arm, att = (f"sha256:{hexd(100 * i + k)}" for k in (1, 2, 3, 4))
        age = count - i
        tag_list = [f"next-{i:07x}"] + (["next"] if i == count - 1 else [])
        versions += [
            version(n := n + 1, index, tag_list, age),
            version(n := n + 1, amd, [], age),
            version(n := n + 1, arm, [], age),
            version(n := n + 1, att, [f"sha256-{index[7:]}"], age),
        ]
        manifests[index] = {"manifests": [{"digest": amd}, {"digest": arm}]}
        manifests[amd] = manifests[arm] = {}
        manifests[att] = {"manifests": []}
    return versions, manifests


class Recorded(unittest.TestCase):
    def test_every_release_tag_is_kept(self):
        kept, _, roots = recorded()
        releases = {t for v in FIXTURE["versions"] for t in tags(v) if t[0].isdigit()}
        self.assertEqual(len(releases), 17)
        self.assertTrue(releases <= {t for v in kept for t in tags(v)})
        self.assertTrue(releases <= set(roots))

    def test_nothing_kept_points_at_something_deleted(self):
        kept, deleted, _ = recorded()
        gone = {v["name"] for v in deleted}
        for v in kept:
            for child in FIXTURE["manifests"].get(v["name"], {}).get("manifests", []):
                self.assertNotIn(child["digest"], gone, v["name"])

    def test_the_signature_of_every_kept_image_is_kept(self):
        kept, _, _ = recorded()
        kept_digests = {v["name"] for v in kept}
        for v in FIXTURE["versions"]:
            for t in tags(v):
                m = g.ATTACHED.fullmatch(t)
                if m and "sha256:" + m.group(1) in kept_digests:
                    self.assertIn(v["name"], kept_digests, t)

    def test_the_recorded_plan_deletes_the_closed_pr_images_and_superseded_indexes(self):
        _, deleted, _ = recorded()
        self.assertEqual(len(deleted), 61)
        self.assertEqual(sorted(t for v in deleted for t in tags(v)), ["pr-226", "pr-231", "pr-297"])

    def test_an_open_pr_keeps_its_image_and_arch_manifests(self):
        pr226 = next(v for v in FIXTURE["versions"] if "pr-226" in tags(v))
        children = {c["digest"] for c in FIXTURE["manifests"][pr226["name"]]["manifests"]}
        kept, deleted, _ = recorded(FIXTURE["open_prs"] + [226])
        self.assertTrue({pr226["name"]} | children <= {v["name"] for v in kept})
        self.assertEqual(len(deleted), 61 - 1 - len(children))


class ClosedPr(unittest.TestCase):
    def test_only_the_closed_prs_image_and_its_children_go(self):
        pr226 = next(v for v in FIXTURE["versions"] if "pr-226" in tags(v))
        children = {c["digest"] for c in FIXTURE["manifests"][pr226["name"]]["manifests"]}
        for open_prs in (FIXTURE["open_prs"], FIXTURE["open_prs"] + [226]):
            _, deleted, _ = g.pr_plan(FIXTURE["versions"], FIXTURE["manifests"].__getitem__, set(open_prs), NOW, 10, 226)
            self.assertEqual({v["name"] for v in deleted}, {pr226["name"]} | children)

    def test_a_child_shared_with_a_kept_image_stays(self):
        shared, own = f"sha256:{hexd(1)}", f"sha256:{hexd(2)}"
        pr, rel = f"sha256:{hexd(3)}", f"sha256:{hexd(4)}"
        versions = [
            version(1, pr, ["pr-7"], 0.1),
            version(2, rel, ["1.12.0"], 0.1),
            version(3, shared, [], 0.1),
            version(4, own, [], 0.1),
        ]
        manifests = {pr: {"manifests": [{"digest": shared}, {"digest": own}]}, rel: {"manifests": [{"digest": shared}]}, shared: {}, own: {}}
        _, deleted, _ = g.pr_plan(versions, manifests.__getitem__, set(), NOW, 10, 7)
        self.assertEqual({v["name"] for v in deleted}, {pr, own})


class NextRetention(unittest.TestCase):
    def test_ten_newest_next_images_are_kept_with_children_and_signatures(self):
        versions, manifests = next_estate(12)
        kept, deleted, roots = g.plan(versions, manifests.__getitem__, set(), NOW, 10, DAY)
        self.assertEqual(len(kept), 40)
        self.assertEqual(len(deleted), 8)
        self.assertEqual({t for v in deleted for t in tags(v) if t.startswith("next")}, {"next-0000000", "next-0000001"})
        self.assertIn("next", roots)

    def test_an_old_next_sha_sharing_a_version_with_a_release_is_kept(self):
        versions, manifests = next_estate(12)
        tags(versions[0]).append("1.12.0")
        kept, _, _ = g.plan(versions, manifests.__getitem__, set(), NOW, 10, DAY)
        self.assertIn(versions[0]["name"], {v["name"] for v in kept})

    def test_an_unknown_tag_is_kept(self):
        self.assertTrue(g.tag_kept("latest", set(), set()))
        self.assertTrue(g.tag_kept("nextgen", set(), set()))

    def test_unreachable_but_younger_than_the_grace_is_kept(self):
        versions = [version(1, f"sha256:{hexd(1)}", [], 0.5)]
        kept, deleted, _ = g.plan(versions, {}.__getitem__, set(), NOW, 10, DAY)
        self.assertEqual((len(kept), len(deleted)), (1, 0))

    def test_an_unreadable_manifest_aborts_the_plan(self):
        versions, manifests = next_estate(2)
        del manifests[versions[0]["name"]]
        with self.assertRaises(g.Unreadable):
            g.plan(versions, manifests.__getitem__, set(), NOW, 10, DAY)


class FakeGhcr:
    def __init__(self, versions, manifests, missing_after_delete=()):
        self._versions, self._manifests = versions, manifests
        self.deleted, self.missing = [], set(missing_after_delete)

    def open_prs(self, repo):
        return set()

    def versions(self, package):
        return self._versions

    def manifest(self, image, ref, method="GET"):
        if method == "HEAD":
            if self.deleted and ref in self.missing:
                raise urllib.error.HTTPError(ref, 404, "gone", {}, None)
            return {}
        return self._manifests[ref]

    def delete(self, package, version_id):
        self.deleted.append(version_id)


class Main(unittest.TestCase):
    def run_main(self, fake, *extra):
        argv = ["--org", "o", "--repo", "o/r", "--package", "p", "--keep-next", "10", *extra]
        with mock.patch.object(g, "Ghcr", return_value=fake), mock.patch.dict("os.environ", {"GITHUB_TOKEN": "t"}, clear=True):
            out = io.StringIO()
            with redirect_stdout(out):
                code = g.main(argv)
        return code, out.getvalue()

    def test_a_dry_run_deletes_nothing(self):
        fake = FakeGhcr(*next_estate(12))
        code, out = self.run_main(fake)
        self.assertEqual((code, fake.deleted), (0, []))
        self.assertIn("keep 40, delete 8", out)

    def test_delete_removes_the_plan_and_checks_the_roots(self):
        fake = FakeGhcr(*next_estate(12))
        code, _ = self.run_main(fake, "--delete")
        self.assertEqual((code, len(fake.deleted)), (0, 8))

    def test_a_root_gone_after_the_delete_fails_the_run(self):
        fake = FakeGhcr(*next_estate(12), missing_after_delete={"next"})
        code, out = self.run_main(fake, "--delete")
        self.assertEqual(code, 1)
        self.assertIn("no longer resolves", out)

    def test_pr_mode_deletes_only_that_image(self):
        versions, manifests = next_estate(12)
        versions.append(version(99, f"sha256:{hexd(99)}", ["pr-5"], 0.1))
        manifests[f"sha256:{hexd(99)}"] = {}
        fake = FakeGhcr(versions, manifests)
        code, _ = self.run_main(fake, "--pr", "5", "--delete")
        self.assertEqual((code, fake.deleted), (0, [99]))

    def test_an_unreadable_manifest_deletes_nothing_and_fails(self):
        versions, manifests = next_estate(12)
        del manifests[versions[-4]["name"]]
        fake = FakeGhcr(versions, manifests)
        code, _ = self.run_main(fake, "--delete")
        self.assertEqual((code, fake.deleted), (1, []))


if __name__ == "__main__":
    unittest.main()
