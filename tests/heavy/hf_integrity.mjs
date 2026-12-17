// Heavy case 38 (RFC 0058 §14 q61): a Xet file's integrity check, read off
// the rendered console while the file pass runs. One JSON line:
//
//   - `versions`: each read of the package page (reloaded, the badge does
//     not poll), the commit row's integrity badge state and text, until the
//     check ends;
//   - `catalogue`: the repository's row badge, read once while verifying;
//   - `tab`: the Security › Scans integrity tab, its rows' text and state,
//     read once while verifying and once after the audit failure is in.
//
//   node tests/heavy/hf_integrity.mjs --base <origin> --registry <r> --name <org/repo>
//        --bad <file failed by the audit> --token <admin bearer> --shots <dir>
//        (--cdp <url> | --chrome <bin>)
import path from "node:path";
import { args, need, emit, openPage, poll, sleep } from "./browser.mjs";

const BASE = need("base");
const REGISTRY = need("registry");
const NAME = need("name");
const { page, close } = await openPage(1440);
const errors = [];
page.on("pageerror", (e) => errors.push(String(e.message).split("\n")[0].slice(0, 160)));

const badges = (scope) =>
  page.$$eval(`${scope} [data-testid=integrity-badge]`, (bs) =>
    bs.map((b) => ({ state: b.getAttribute("data-state"), text: b.textContent.trim() })),
  );

async function versionBadge() {
  await page.goto(`${BASE}/packages/${REGISTRY}/${encodeURIComponent(NAME)}`, {
    waitUntil: "networkidle2",
    timeout: 60000,
  });
  await poll(() => page.$$("[data-testid=commit-sha]"), (r) => r.length > 0, 15000);
  const [b] = await badges("tbody");
  return { at: Date.now(), ...(b ?? { state: null, text: null }) };
}

async function catalogueBadge() {
  await page.goto(`${BASE}/packages?registry=${REGISTRY}`, { waitUntil: "networkidle2", timeout: 60000 });
  const row = await poll(() => badges("tbody"), (r) => r.length > 0, 15000);
  return row[0] ?? null;
}

async function tab() {
  await page.goto(`${BASE}/security/scanners?tab=integrity`, { waitUntil: "networkidle2", timeout: 60000 });
  return poll(
    () =>
      page.$$eval("[data-testid=integrity-row]", (rows) =>
        rows.map((r) => ({
          text: r.textContent.replace(/\s+/g, " ").trim(),
          state: r.querySelector("[data-testid=integrity-badge]")?.getAttribute("data-state") ?? null,
        })),
      ),
    (r) => r.length > 0,
    15000,
  );
}

try {
  await page.evaluateOnNewDocument((value) => {
    localStorage.clear();
    localStorage.setItem("batlehub_access_token", value);
  }, need("token"));

  const versions = [];
  let catalogue = null;
  let tabRunning = null;
  const t0 = Date.now();
  // Until the check ends, or 15 minutes.
  while (Date.now() - t0 < 15 * 60000) {
    const v = await versionBadge();
    versions.push(v);
    if (v.state === "verifying" && !catalogue) {
      catalogue = await catalogueBadge();
      tabRunning = await tab();
      await page.screenshot({ path: path.join(need("shots"), "hf-integrity-tab.png"), fullPage: true });
    }
    if (v.state === "verified" || v.state?.endsWith("mismatch")) break;
    await sleep(1000);
  }
  await versionBadge();
  await page.screenshot({ path: path.join(need("shots"), "hf-integrity-row.png"), fullPage: true });
  // The audit failure of the other file, once it is recorded.
  const bad = need("bad");
  let tabEnd = await tab();
  const t1 = Date.now();
  while (!tabEnd.some((r) => r.text.includes(bad) && r.state === "sha256_mismatch") && Date.now() - t1 < 5 * 60000) {
    await sleep(2000);
    tabEnd = await tab();
  }
  emit({ versions, catalogue, tabRunning, tabEnd, errors });
} finally {
  await close();
}
