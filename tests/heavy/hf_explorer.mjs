// The Explorer's Hugging Face columns (RFC 0058 phase 4), read off the
// rendered page: one JSON line with every commit row's short SHA, refs,
// licence-and-gated line and cached line, and a screenshot.
//
//   node tests/heavy/hf_explorer.mjs --base <origin> --registry <r> --name <org/repo>
//        --rows <n> --token <bearer> --shots <dir> (--cdp <url> | --chrome <bin>)
import path from "node:path";
import { args, need, emit, openPage, poll } from "./browser.mjs";

const BASE = need("base");
const want = Number(need("rows"));
const { page, close } = await openPage(1440);
const errors = [];
page.on("pageerror", (e) => errors.push(String(e.message).split("\n")[0].slice(0, 160)));

try {
  // Before the app's first script: `initAuth` reads the token at import.
  await page.evaluateOnNewDocument((value) => {
    localStorage.clear();
    if (value) localStorage.setItem("batlehub_access_token", value);
  }, args.token ?? "");
  const url = `${BASE}/packages/${need("registry")}/${encodeURIComponent(need("name"))}`;
  await page.goto(url, { waitUntil: "networkidle2", timeout: 60000 });
  const read = () =>
    page.$$eval("[data-testid=commit-sha]", (shas) =>
      shas.map((sha) => {
        const cell = sha.closest("td");
        const text = (sel) => cell?.querySelector(sel)?.textContent?.trim() ?? null;
        return {
          sha: sha.textContent.trim(),
          full: sha.getAttribute("title"),
          refs: text("[data-testid=commit-refs]"),
          facts: cell?.querySelector("p")?.textContent?.replace(/\s+/g, " ").trim() ?? null,
          cached: text("[data-testid=hub-cached]"),
        };
      }),
    );
  const rows = await poll(read, (r) => r.length >= want, 30000);
  await page.screenshot({ path: path.join(need("shots"), "hf-explorer.png"), fullPage: true });
  emit({ url, rows, errors });
} finally {
  await close();
}
