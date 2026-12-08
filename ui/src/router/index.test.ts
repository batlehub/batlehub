import { describe, it, expect, vi, beforeEach } from "vitest";
import { nextTick } from "vue";
import type { MeResponse } from "@/client/types.gen";

// The router transitively imports `useAuth`, which calls the generated SDK's
// `me()` at module load. Mock the SDK + client so no real `fetch` runs and we
// can drive the identity the guards see.
const { meMock, oidcRefreshMock, setConfigMock } = vi.hoisted(() => ({
  meMock: vi.fn(),
  oidcRefreshMock: vi.fn(),
  setConfigMock: vi.fn(),
}));

vi.mock("@/client/sdk.gen", () => ({
  me: meMock,
  oidcRefresh: oidcRefreshMock,
}));
vi.mock("@/client/client.gen", () => ({
  client: { setConfig: setConfigMock },
}));

import { router, generateOidcState } from "./index";
import { initAuth, useAuth } from "@/composables/useAuth";
import { ADMIN_PAGE_VERBS } from "@/config/adminSections";
import { SECURITY_PAGE_VERBS } from "@/config/securitySections";
import { REVERSE_REDIRECTS } from "@/config/navigation";

// `useAuth` no longer initializes itself at import time (see `initAuth`'s doc
// comment) — call it once here, mirroring what `clientInit.ts` does in the app,
// so the singleton's initial identity fetch actually runs against the mocks above.
initAuth();

const ANON: MeResponse = {
  role: "anonymous",
  groups: [],
  has_registry_access: true,
  verbs: [],
  registries: {},
};
const ANON_NO_ACCESS: MeResponse = {
  role: "anonymous",
  groups: [],
  has_registry_access: false,
  verbs: [],
  registries: {},
};
const USER: MeResponse = {
  role: "user",
  groups: [],
  has_registry_access: true,
  verbs: [],
  registries: {},
};
const USER_OIDC: MeResponse = {
  role: "user",
  groups: [],
  has_registry_access: true,
  auth_provider: "keycloak",
  verbs: [],
  registries: {},
};
const ADMIN: MeResponse = {
  role: "admin",
  groups: ["admins"],
  has_registry_access: true,
  // Every admin page's verb and every security page's (RFC 0050: the scans
  // and findings pages left the admin table).
  verbs: [
    ...new Set([
      ...Object.values(ADMIN_PAGE_VERBS),
      ...Object.values(SECURITY_PAGE_VERBS).flatMap((v) => (typeof v === "string" ? [v] : v)),
    ]),
  ],
  registries: {},
};
/** RFC 0042: a non-admin delegated the audit trail and nothing else. */
const AUDITOR: MeResponse = { ...USER, verbs: ["audit:read"] };

/**
 * Drive the singleton `useAuth` state to a deterministic identity. Setting the
 * access token triggers an async identity refetch (the `watch(token)` in
 * `useAuth`), so we point `me()` at the same identity and wait for it to settle,
 * then re-assert — leaving no pending refetch to clobber the state mid-navigation.
 */
async function setAuth(
  identity: MeResponse | null,
  token: string,
  oidcProvider = "",
): Promise<void> {
  const auth = useAuth();
  // What the OIDC callback stores; a pasted token leaves it empty.
  auth.oidcProvider.value = oidcProvider;
  meMock.mockResolvedValue({ data: identity });
  auth.token.value = token;
  await nextTick();
  await vi.waitFor(() => expect(auth.identityReady.value).toBe(true));
  auth.identity.value = identity;
  auth.identityReady.value = true;
}

/** Navigate and resolve to the final path (after any guard redirect). */
async function go(
  to: string | { path: string; query?: Record<string, string>; hash?: string },
): Promise<string> {
  await router.push(to);
  await router.isReady();
  return router.currentRoute.value.path;
}

/** Build the `#…` the backend now redirects to. Tokens ride in the fragment so
 *  they never reach the server hosting this SPA — see `handleOidcCallback`. */
function oidcFragment(params: Record<string, string>): string {
  return `#${new URLSearchParams(params)}`;
}

describe("router navigation guards (integration)", () => {
  beforeEach(async () => {
    meMock.mockReset().mockResolvedValue({ data: ANON });
    oidcRefreshMock.mockReset();
    setConfigMock.mockClear();
    useAuth().logout();
    localStorage.clear();
    sessionStorage.clear();
    // Settle the refetch kicked off by logout() clearing the token.
    await setAuth(ANON, "");
    // Neutral starting point: `/login` is always reachable.
    await router.replace("/login");
  });

  // ── Public access & anonymous gating ──────────────────────────────────────

  it("lets an anonymous user with registry access reach a public page", async () => {
    await setAuth(ANON, "");
    expect(await go("/packages")).toBe("/packages");
  });

  it("redirects an anonymous user without registry access to /login", async () => {
    await setAuth(ANON_NO_ACCESS, "");
    expect(await go("/packages")).toBe("/login");
  });

  it("never traps the anonymous-no-access user on /login itself", async () => {
    await setAuth(ANON_NO_ACCESS, "");
    expect(await go("/login")).toBe("/login");
  });

  // ── requiresAuth ──────────────────────────────────────────────────────────

  it("redirects an unauthenticated user away from a requiresAuth route", async () => {
    await setAuth(ANON, "");
    expect(await go("/profile")).toBe("/login");
  });

  it("preserves the original destination as a ?redirect query", async () => {
    await setAuth(ANON, "");
    await router.push("/me/profile");
    await router.isReady();
    expect(router.currentRoute.value.query.redirect).toBe("/me/profile");
  });

  it("lets an authenticated user reach a requiresAuth route", async () => {
    await setAuth(USER, "tok");
    expect(await go("/me/profile")).toBe("/me/profile");
  });

  // ── requiresOidcAuth ────────────────────────────────────────────────────────

  it("sends a signed-in, non-OIDC user to their profile, not to sign-in", async () => {
    await setAuth(USER, "tok"); // authenticated but no auth_provider
    expect(await go("/me/tokens")).toBe("/me/profile");
    // …told why there, rather than bounced without a word.
    expect(router.currentRoute.value.query.from).toBe("tokens");
  });

  it("redirects a static-token user, whose identity still names a provider", async () => {
    // `/me` answers `auth_provider: "static-token"` for a pasted static token:
    // a non-empty provider is not an OIDC session.
    await setAuth({ ...USER, auth_provider: "static-token" }, "tok");
    expect(await go("/me/tokens")).toBe("/me/profile");
  });

  it("lets an OIDC-authenticated user reach a requiresOidcAuth route", async () => {
    await setAuth(USER_OIDC, "tok", "keycloak");
    expect(await go("/me/tokens")).toBe("/me/tokens");
  });

  // ── admin pages, by verb (RFC 0042 §4.3) ──────────────────────────────────

  it("sends a signed-in caller holding no admin verb home, not to sign in again", async () => {
    await setAuth(USER, "tok");
    expect(await go("/admin/system/health")).toBe("/");
  });

  it("sends an anonymous caller to sign in", async () => {
    await setAuth(ANON, "");
    expect(await go("/admin/system/health")).toBe("/login");
  });

  it("opens the security console to a security verb, and to nobody else", async () => {
    await setAuth(AUDITOR, "tok");
    // RFC 0050 §4.2: audit:read alone reads Exposure only, where the space opens.
    expect(await go("/security")).toBe("/security/exposure");
    await go("/setup"); // leave it first: a push to the current route is not a navigation
    await setAuth(USER, "tok");
    expect(await go("/security")).toBe("/");
  });

  // ── the security space, page by page (RFC 0050 §4.2, T9) ─────────────────

  it("opens each /security page on its own verb, the refused one landing in its group", async () => {
    await setAuth({ ...USER, verbs: ["flags:read"] }, "tok");
    // Obs. 10: a flags-only viewer opening Holds lands on Flags, not on Holds.
    expect(await go("/security/holds")).toBe("/security/flags");
    expect(await go("/security")).toBe("/security");
    expect(await go("/security/trends")).toBe("/security");
    await setAuth({ ...USER, verbs: ["findings:read"] }, "tok");
    // No overview without quarantine:read or flags:read: the space opens on Findings.
    expect(await go("/security/coverage")).toBe("/security/findings");
    await go("/setup");
    expect(await go("/security")).toBe("/security/findings");
    await setAuth({ ...USER, verbs: ["audit:read"] }, "tok");
    expect(await go("/security/scanners")).toBe("/security/exposure");
  });

  it("refuses a /security route that carries no verb (T9)", async () => {
    await setAuth(ADMIN, "tok");
    const remove = router.addRoute({
      path: "/security/unlisted",
      component: { template: "<div />" },
      meta: { securityArea: true },
    });
    try {
      expect(await go("/security/unlisted")).toBe("/security");
    } finally {
      remove();
    }
  });

  it("keeps query and lands on the anchor of a moved page (decision 34)", async () => {
    await setAuth(ADMIN, "tok");
    await router.push("/admin/security/scans?tab=failures");
    expect(router.currentRoute.value.fullPath).toBe("/security/scanners?tab=failures");
    // RFC 0050 §17.8: the old access check's query is read again unchanged,
    // by the simulation panel, so it passes through as it came.
    await router.push(
      "/admin/access/check?registry=npm&name=lodash&user_id=alice&client_ip=10.0.0.1",
    );
    expect(router.currentRoute.value.fullPath).toBe(
      "/admin/access/authorization?registry=npm&name=lodash&user_id=alice&client_ip=10.0.0.1#simulate",
    );
    await router.push("/admin/access-check?role=admin");
    expect(router.currentRoute.value.fullPath).toBe(
      "/admin/access/authorization?role=admin#simulate",
    );
    await router.push("/admin/access/blocks");
    expect(router.currentRoute.value.path).toBe("/admin/instance-security/blocks");
    await router.push("/admin/security/findings#x");
    expect(router.currentRoute.value.fullPath).toBe("/security/findings#x");
  });

  it("lets a delegate reach the page of their verb, and only that page", async () => {
    await setAuth(AUDITOR, "tok");
    expect(await go("/admin/system/audit-log")).toBe("/admin/system/audit-log");
    // Same section first, so the health tab falls back to the audit log.
    expect(await go("/admin/system/health")).toBe("/admin/system/audit-log");
    expect(await go("/admin/system/configuration")).toBe("/admin/system/audit-log");
    expect(await go("/admin")).toBe("/admin/system/audit-log");
  });

  it("gates one registry's page, a dynamic path, on its meta verb (RFC 0044)", async () => {
    await setAuth({ ...USER, verbs: ["stats:read"] }, "tok");
    expect(await go("/admin/registries")).toBe("/admin/registries");
    expect(await go("/admin/registry/npm1")).toBe("/admin/registries");
    await setAuth({ ...USER, verbs: ["system:read"] }, "tok");
    expect(await go("/admin/registry/npm1")).toBe("/admin/registry/npm1");
  });

  it("lets an admin reach an admin route", async () => {
    await setAuth(ADMIN, "tok");
    expect(await go("/admin/system/health")).toBe("/admin/system/health");
  });

  // ── Admin nav regrouping: old flat paths redirect to their new section ─────

  it.each([
    ["/admin/packages", "/admin/packages/all"],
    ["/admin/bulk", "/admin/packages/bulk"],
    // RFC 0004 Phase 5 (*merge*): one route answers "who is blocked, and why".
    ["/admin/users", "/admin/instance-security/blocks"],
    ["/admin/ip-blocks", "/admin/instance-security/blocks"],
    ["/admin/security/users", "/admin/instance-security/blocks"],
    ["/admin/security/ip-blocks", "/admin/instance-security/blocks"],
    ["/admin/access-check", "/admin/access/authorization"],
    ["/admin/team-namespaces", "/admin/access/organisations"],
    ["/admin/beta-channel", "/admin/access/beta-channel"],
    ["/admin/config-reload", "/admin/system/configuration"],
    ["/admin/warming", "/admin/registries/warming"],
    // RFC 0004 Phase 5 (*remove*): the explore-cache page is gone and its
    // control lives on the health page, so both former paths land there.
    ["/admin/explore-cache", "/admin/system/health"],
    ["/admin/operations/explore-cache", "/admin/system/health"],
    ["/admin/health", "/admin/system/health"],
    // RFC 0004 Phase 5: SBOM moved to Operations — it performs, it does not observe.
    ["/admin/sbom", "/admin/packages/sbom"],
    ["/admin/observability/sbom", "/admin/packages/sbom"],
    ["/admin/audit-log", "/admin/system/audit-log"],
  ])("redirects the old admin path %s to %s", async (oldPath, newPath) => {
    await setAuth(ADMIN, "tok");
    expect(await go(oldPath)).toBe(newPath);
  });

  it.each([
    ["/admin", "/admin/dashboard"],
    // RFC 0050 §6.6: the scans and findings left for the security space.
    ["/admin/security", "/security"],
    ["/admin/access", "/admin/access/authorization"],
    ["/admin/system", "/admin/system/health"],
    // Retired section roots (RFC 0046 phase 3) still land in their section.
    ["/admin/namespaces", "/admin/access/organisations"],
    ["/admin/operations", "/admin/registries/upstream"],
    ["/admin/observability", "/admin/system/health"],
  ])("redirects the section base path %s to its first tab %s", async (basePath, firstTab) => {
    await setAuth(ADMIN, "tok");
    expect(await go(basePath)).toBe(firstTab);
  });

  // ── OIDC callback handling ──────────────────────────────────────────────────

  it("accepts an OIDC callback whose state matches and lands on /packages", async () => {
    await setAuth(ANON, "");
    const state = generateOidcState();
    const path = await go({
      path: "/login",
      hash: oidcFragment({
        oidc_access_token: "access-xyz",
        oidc_refresh_token: "refresh-xyz",
        oidc_expires_in: "3600",
        oidc_state: state,
        oidc_provider: "keycloak",
      }),
    });
    expect(path).toBe("/packages");
    expect(localStorage.getItem("batlehub_access_token")).toBe("access-xyz");
    expect(localStorage.getItem("batlehub_refresh_token")).toBe("refresh-xyz");
  });

  it.each([
    ["/setup?kind=npm", "/setup?kind=npm"],
    ["//evil.example/x", "/packages"],
    ["/\\evil.example", "/packages"],
  ])("returns an SSO sign-in started for %s to %s", async (redirect, landing) => {
    await setAuth(ANON, "");
    const state = generateOidcState(redirect);
    await go({
      path: "/login",
      hash: oidcFragment({ oidc_access_token: "access-xyz", oidc_state: state }),
    });
    expect(router.currentRoute.value.fullPath).toBe(landing);
    expect(sessionStorage.getItem("oidc_redirect")).toBeNull();
  });

  it("rejects an OIDC callback whose state does not match (CSRF) and surfaces an error", async () => {
    await setAuth(ANON, "");
    generateOidcState(); // a different expected state is stored
    const path = await go({
      path: "/login",
      hash: oidcFragment({ oidc_access_token: "access-xyz", oidc_state: "forged-state" }),
    });
    expect(path).toBe("/login");
    /* The guard forwards a catalogue *key*, not a sentence: it has no `setup`,
       and a rendered sentence in a query string is pinned to whichever locale
       was active when the redirect was built — a different page load entirely,
       for an OIDC round-trip. `LoginPage` resolves it. */
    expect(String(router.currentRoute.value.query.error)).toBe("loginPage.oidcStateMismatch");
    // No tokens were stored from the forged callback.
    expect(localStorage.getItem("batlehub_access_token")).toBeNull();
  });

  it("rejects an OIDC callback with no expected state at all", async () => {
    await setAuth(ANON, "");
    sessionStorage.clear(); // nothing was generated → no expected state
    const path = await go({
      path: "/login",
      hash: oidcFragment({ oidc_access_token: "access-xyz", oidc_state: "whatever" }),
    });
    expect(path).toBe("/login");
    expect(localStorage.getItem("batlehub_access_token")).toBeNull();
  });

  it("consumes a callback fragment from the address bar exactly once", async () => {
    /* The fragment is read from `window.location`, because vue-router decodes
       `to.hash` a second time and mangles an opaque refresh token. `location`
       is only rewritten when a navigation *finalizes*, and a guard that returns
       a redirect never gets there — so the fragment was still in the address
       bar when `beforeEach` re-ran for `/packages`, the state had already been
       taken out of `sessionStorage` by the first pass, and a sign-in that had
       just succeeded bounced to `/login?error=oidcStateMismatch`. */
    await setAuth(ANON, "");
    const state = generateOidcState();
    /* `replaceState`, so the address bar carries the fragment without firing a
       navigation of its own — which is what a landing from the IdP looks like
       to the first guard run. */
    const frag = oidcFragment({ oidc_access_token: "access-xyz", oidc_state: state });
    window.history.replaceState(window.history.state, "", `/login${frag}`);
    try {
      // A distinct location, so the guard actually runs: the suite's setup has
      // already parked an anonymous session on `/login`, and vue-router skips
      // the guards for a push to where it already is.
      const path = await go({ path: "/login", query: { cb: "1" } });
      expect(path).toBe("/packages");
      expect(localStorage.getItem("batlehub_access_token")).toBe("access-xyz");
      expect(window.location.hash).toBe("");
    } finally {
      window.history.replaceState(window.history.state, "", "/");
    }
  });

  it("ignores tokens offered in the query string", async () => {
    /* The fragment is the whole point of the change: a query string reaches the
       server hosting this SPA and lands in its access log. If a callback ever
       arrives shaped the old way, it must not authenticate anyone. */
    await setAuth(ANON, "");
    const state = generateOidcState();
    const path = await go({
      path: "/login",
      query: { oidc_access_token: "access-xyz", oidc_state: state },
    });
    expect(path).toBe("/login");
    expect(localStorage.getItem("batlehub_access_token")).toBeNull();
  });

  it("surfaces an upstream oidc_error on the login page", async () => {
    await setAuth(ANON, "");
    const path = await go({
      path: "/login",
      query: { oidc_error: "access_denied" },
    });
    expect(path).toBe("/login");
    expect(router.currentRoute.value.query.error).toBe("access_denied");
  });

  // ── Every registered route resolves for an admin ────────────────────────────
  // Exercises each route record (and its lazy component loader), catching a
  // mis-registered route or a guard that wrongly blocks a privileged user.

  it("resolves every registered route for an OIDC admin", async () => {
    const ADMIN_OIDC: MeResponse = { ...ADMIN, auth_provider: "keycloak" };
    await setAuth(ADMIN_OIDC, "tok", "keycloak");

    const paths = [
      "/packages",
      "/packages/npm1/left-pad",
      "/setup",
      "/",
      "/tools/access-check",
      "/tools/url-mapper",
      "/me/profile",
      "/me/tokens",
      "/me/orgs",
      "/orgs/acme",
      "/me/cli",
      "/admin/dashboard",
      "/admin/registries",
      "/admin/registries/upstream",
      "/admin/registries/warming",
      "/admin/registries/imports",
      "/admin/registries/air-gap",
      "/admin/packages/all",
      "/admin/packages/bulk",
      "/admin/packages/sbom",
      "/admin/access/authorization",
      "/admin/instance-security",
      "/admin/instance-security/blocks",
      "/security",
      "/security/holds",
      "/security/findings",
      "/security/flags",
      "/security/exposure",
      "/security/trends",
      "/security/coverage",
      "/security/coverage/npm",
      "/security/scanners",
      "/admin/access/organisations",
      "/admin/access/beta-channel",
      "/admin/system/configuration",
      "/admin/system/banner",
      "/admin/system/health",
      "/admin/system/audit-log",
      "/admin/system/notifications",
      "/admin/system/inbound-events",
    ];

    for (const p of paths) {
      expect(await go(p)).toBe(p);
    }

    // "/" is a real surface now, not a redirect: it adapts to the viewer and to
    // whether the instance has been configured yet (RFC 0003 §4.3).
    expect(await go("/packages")).toBe("/packages");
  }, 15000);
});

// ── Information architecture (RFC 0003 §4.2, §9) ────────────────────────────

describe("information architecture", () => {
  /* Own reset: the suite above owns its beforeEach, and without one here each
     test inherits wherever the last one finished — where push() to the current
     path is a duplicate navigation that never runs a guard. */
  beforeEach(async () => {
    meMock.mockReset().mockResolvedValue({ data: ANON });
    useAuth().logout();
    localStorage.clear();
    sessionStorage.clear();
    await setAuth(ANON, "");
    await router.replace("/login");
  });

  /**
   * Deep links in docs/, bookmarks and CI scripts point at the old paths, so a
   * redirect that drops one is a review blocker. These assert the whole §9 table,
   * not a sample — the table is data, and data is exactly what rots silently.
   */
  describe("legacy paths keep resolving", () => {
    const ACCOUNT: [string, string][] = [
      ["/profile", "/me/profile"],
      ["/my-namespace", "/me/orgs"],
      ["/me/namespace", "/me/orgs"],
      ["/cli", "/me/cli"],
    ];

    it.each(ACCOUNT)("%s lands on %s", async (from, to) => {
      await setAuth(USER, "tok");
      expect(await go(from)).toBe(to);
    });

    const ADMIN_ALIASES: [string, string][] = [
      ["/admin/bulk", "/admin/packages/bulk"],
      ["/admin/users", "/admin/instance-security/blocks"],
      ["/admin/ip-blocks", "/admin/instance-security/blocks"],
      ["/admin/security/users", "/admin/instance-security/blocks"],
      ["/admin/security/ip-blocks", "/admin/instance-security/blocks"],
      ["/admin/access-check", "/admin/access/authorization"],
      ["/admin/team-namespaces", "/admin/access/organisations"],
      ["/admin/access/team-namespaces", "/admin/access/organisations"],
      ["/admin/beta-channel", "/admin/access/beta-channel"],
      ["/admin/config-reload", "/admin/system/configuration"],
      ["/admin/warming", "/admin/registries/warming"],
      ["/admin/explore-cache", "/admin/system/health"],
      ["/admin/operations/explore-cache", "/admin/system/health"],
      ["/admin/health", "/admin/system/health"],
      ["/admin/sbom", "/admin/packages/sbom"],
      ["/admin/observability/sbom", "/admin/packages/sbom"],
      ["/admin/audit-log", "/admin/system/audit-log"],
    ];

    it.each(ADMIN_ALIASES)("%s lands on %s", async (from, to) => {
      await setAuth(ADMIN, "tok");
      expect(await go(from)).toBe(to);
    });

    const DIAGNOSTICS: [string, string][] = [
      ["/access-check", "/tools/access-check"],
      ["/path-mapper", "/tools/url-mapper"],
    ];

    it.each(DIAGNOSTICS)("%s lands on %s", async (from, to) => {
      await setAuth(ANON, "");
      expect(await go(from)).toBe(to);
    });

    /** A bookmark carries its query; losing it silently changes what you see. */
    it("preserves the query string across a redirect", async () => {
      await setAuth(ADMIN, "tok");
      await router.push("/admin/warming?registry=npm1");
      await router.isReady();
      expect(router.currentRoute.value.path).toBe("/admin/registries/warming");
      expect(router.currentRoute.value.query.registry).toBe("npm1");
    });

    /**
     * RFC 0046 §6.P obs. 6, as a unit: each old path of the §15 Q8 table lands
     * on its new page with the query string intact. The reverse table names
     * every one of them, and is inert now that each new path is a route.
     */
    it.each(Object.entries(REVERSE_REDIRECTS))(
      "the old path behind %s (%s) lands on its section-tree page",
      async (newPath, oldPath) => {
        await setAuth(ADMIN, "tok");
        expect(router.resolve(newPath).name, newPath).not.toBe("not-found");
        await router.push(`${oldPath}?registry=npm`);
        expect(router.currentRoute.value.path.startsWith(newPath)).toBe(true);
        expect(router.currentRoute.value.query.registry).toBe("npm");
      },
    );

    it("moves one registry's old page to the new one, segment re-encoded (T5)", async () => {
      await setAuth(ADMIN, "tok");
      expect(await go("/admin/observability/registries/npm")).toBe("/admin/registry/npm");
      await router.push("/admin/observability/registries/%2F..%2Fx?tab=scan");
      expect(router.currentRoute.value.fullPath).toBe("/admin/registry/%2F..%2Fx?tab=scan");
      // Several slashes match no pattern: never a path elsewhere, never an origin.
      await router.push("/admin/observability/registries///evil.example");
      expect(router.currentRoute.value.path.startsWith("//")).toBe(false);
      expect(router.currentRoute.value.path.includes("evil.example")).toBe(
        router.currentRoute.value.path.startsWith("/admin/observability/registries/"),
      );
    });

    const SECTIONS: [string, string][] = [
      ["/me", "/me/profile"],
      ["/tools", "/tools/access-check"],
      ["/admin", "/admin/dashboard"],
      ["/admin/packages", "/admin/packages/all"],
      // RFC 0046 §15 Q8: the section roots of the regrouped tree.
      ["/admin/security", "/security"],
      ["/admin/access", "/admin/access/authorization"],
      ["/admin/system", "/admin/system/health"],
    ];

    /** RFC 0046 phase 3: the four retired section roots still land in their section. */
    it.each([
      ["/admin/namespaces", "/admin/access/organisations"],
      ["/admin/operations", "/admin/registries/upstream"],
      ["/admin/observability", "/admin/system/health"],
      ["/admin/notifications", "/admin/system/notifications"],
    ])("retired root %s lands on %s", async (from, to) => {
      await setAuth(ADMIN, "tok");
      expect(await go(from)).toBe(to);
    });

    it.each(SECTIONS)("section index %s lands on %s", async (from, to) => {
      await setAuth(ADMIN, "tok");
      expect(await go(from)).toBe(to);
    });

    /**
     * A section root needs a real *route*, not only an entry in the guard's
     * table. `RouterLink` resolves its `href` statically, so every sidebar link
     * to a guard-only path logged `[VUE_ROUTER_R0004] No match found` on each
     * render and produced a wrong `href` — clicking worked because the guard
     * caught it, middle-click and copy-link-address did not.
     */
    it.each(SECTIONS)("%s resolves to a real route, not just a guard", (from) => {
      expect(router.resolve(from).name, `${from} has no matching route`).not.toBe("not-found");
    });
  });

  it("shows a page-not-found page for an address no route or redirect knows", async () => {
    await setAuth(ADMIN, "tok");
    await go("/no/such/page?x=1");
    expect(router.currentRoute.value.name).toBe("not-found");
    expect(router.currentRoute.value.fullPath).toBe("/no/such/page?x=1");
  });

  describe("the hubs keep their guards", () => {
    /** Moving a route must not weaken what protected it. */
    it("sends an unauthenticated visitor from an account tab to /login", async () => {
      await setAuth(ANON, "");
      expect(await go("/me/orgs")).toBe("/login");
    });

    it("keeps /me/tokens OIDC-only after the move", async () => {
      await setAuth(USER, "tok"); // authenticated, but no auth_provider
      expect(await go("/me/tokens")).toBe("/me/profile");
    });

    it("lets an OIDC user reach /me/tokens", async () => {
      await setAuth(USER_OIDC, "tok", "keycloak");
      expect(await go("/me/tokens")).toBe("/me/tokens");
    });

    it("keeps the admin guard on a legacy admin alias", async () => {
      await setAuth(USER, "tok");
      // Signed in without any admin verb: home, not a sign-in loop (RFC 0042).
      expect(await go("/admin/users")).toBe("/");
    });

    /** Diagnostics are public; a denied request is where they get linked from. */
    it("lets an anonymous visitor use the diagnostics hub", async () => {
      await setAuth(ANON, "");
      expect(await go("/tools/url-mapper")).toBe("/tools/url-mapper");
    });
  });

  describe("the catalog has one address", () => {
    /**
     * A package used to have two URLs — `/packages/detail?registry=&name=` and
     * `/explore/packages/:registry/:name` — and only one survived a copy-paste.
     * Both now resolve to the canonical path form (RFC 0003 §9).
     */
    it("sends /explore to the merged catalog", async () => {
      await setAuth(ANON, "");
      expect(await go("/explore")).toBe("/packages");
    });

    it("converts the explore detail URL to the canonical one", async () => {
      await setAuth(ANON, "");
      expect(await go("/explore/packages/npm1/left-pad")).toBe("/packages/npm1/left-pad");
    });

    it("converts the query-param detail URL to the canonical one", async () => {
      await setAuth(ANON, "");
      expect(await go("/packages/detail?registry=npm1&name=left-pad")).toBe(
        "/packages/npm1/left-pad",
      );
    });

    it("converts the admin detail URL to the same canonical page", async () => {
      await setAuth(ADMIN, "tok");
      expect(await go("/admin/packages/detail?registry=npm1&name=left-pad")).toBe(
        "/packages/npm1/left-pad",
      );
    });

    /** Version and artifact select *within* a package, so they stay as query. */
    it("keeps the version and artifact query across the conversion", async () => {
      await setAuth(ANON, "");
      await router.push(
        "/packages/detail?registry=npm1&name=left-pad&version=1.3.0&artifact=x.tgz",
      );
      await router.isReady();
      expect(router.currentRoute.value.path).toBe("/packages/npm1/left-pad");
      expect(router.currentRoute.value.query.version).toBe("1.3.0");
      expect(router.currentRoute.value.query.artifact).toBe("x.tgz");
      expect(router.currentRoute.value.query.registry).toBeUndefined();
    });

    /** Without both parts we cannot name a package; the catalog is honest. */
    it("falls back to the catalog when the old URL names no package", async () => {
      await setAuth(ANON, "");
      expect(await go("/packages/detail")).toBe("/packages");
    });

    it("round-trips a scoped npm name", async () => {
      await setAuth(ANON, "");
      expect(await go("/packages/detail?registry=npm1&name=%40scope%2Fpkg")).toBe(
        "/packages/npm1/%40scope%2Fpkg",
      );
    });
  });

  describe("the home route", () => {
    it("no longer redirects — it renders for whoever asks", async () => {
      await setAuth(ANON, "");
      expect(await go("/")).toBe("/");
    });

    it("is still closed to an anonymous viewer with no registry access", async () => {
      await setAuth(ANON_NO_ACCESS, "");
      expect(await go("/")).toBe("/login");
    });
  });
});

/** vue-router hands `to.hash` over decoded; decoding it again threw on a `%`. */
describe("scrollBehavior", () => {
  it("finds an anchor by its decoded hash without decoding it twice", () => {
    const el = document.createElement("div");
    el.id = "50%off";
    document.body.appendChild(el);
    const scroll = router.options.scrollBehavior!;
    const to = { path: "/b", hash: "#50%off" } as never;
    const from = { path: "/a", hash: "" } as never;
    expect(scroll(to, from, null)).toEqual({ el, top: 64 });
    el.remove();
  });
});
