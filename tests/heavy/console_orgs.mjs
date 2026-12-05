#!/usr/bin/env node
// RFC 0015-bis §6.P, the console half: open each organisation page as one
// caller and record what it asked the API and what it drew. Prints one JSON
// line per path; tests/heavy/console_fetch.sh owns the server and the asserts.
//
//   node console_orgs.mjs --base <origin> --token <bearer> --paths /a,/b
//        (--cdp <http://host:port> | --chrome <binary>)
import { args, emit, need, openPage, poll } from "./browser.mjs";

const BASE = need("base");
const TOKEN = args.token ?? "";
const PATHS = need("paths").split(",");

const { page, close } = await openPage(1440);
let api = [];
page.on("response", (res) => {
  const url = new URL(res.url());
  if (url.pathname.startsWith("/api/v1/")) api.push({ path: url.pathname, status: res.status() });
});

try {
  await page.evaluateOnNewDocument((value) => {
    localStorage.clear();
    if (value) localStorage.setItem("batlehub_access_token", value);
  }, TOKEN);
  for (const path of PATHS) {
    api = [];
    await page.goto(`${BASE}${path}`, { waitUntil: "networkidle2", timeout: 60000 });
    // The page has settled once its spinner is gone and `main` has text.
    const seen = await poll(
      () => page.evaluate(() => ({
        notFound: document.querySelector('[data-testid="org-not-found"]') !== null,
        text: (document.querySelector("main")?.innerText ?? "").slice(0, 2000),
      })),
      (s) => s.notFound || s.text.trim().length > 0,
    );
    emit({ path, landed: new URL(page.url()).pathname, api, ...seen });
  }
} finally {
  await close();
}
