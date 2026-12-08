import { watch, type Ref } from "vue";
import {
  createRouter,
  createWebHistory,
  type RouteLocationNormalized,
  type RouteLocationRaw,
} from "vue-router";
import { useAuth, storeTokens } from "@/composables/useAuth";
import {
  LEGACY_REDIRECTS,
  LEGACY_REGISTRY_HUB,
  packagePath,
  REVERSE_REDIRECTS,
  REVERSE_REGISTRY_HUB,
  SECTION_INDEXES,
  SECURITY_VERBS,
} from "@/config/navigation";
import {
  ADMIN_PAGE_VERBS,
  ADMIN_SECTIONS,
  canOpen,
  firstAdminPage,
  type PageVerb,
} from "@/config/adminSections";
import {
  firstSecurityPage,
  SECURITY_PAGE_VERBS,
  securitySectionOf,
} from "@/config/securitySections";

const OIDC_STATE_KEY = "oidc_state";
const OIDC_REDIRECT_KEY = "oidc_redirect";
const NOT_FOUND = "not-found";

/** A `redirect` from the address bar, kept only when it is a path of this app. */
export function safeRedirect(value: unknown): string {
  return typeof value === "string" && /^\/(?![/\\])/.test(value) ? value : "/packages";
}

/**
 * The `/security` pages, each carrying its verb from `SECURITY_SECTIONS` in
 * `meta.verb` — the one the guard reads, so a page added without a table row
 * has no verb and is refused (RFC 0050 T9).
 */
const SECURITY_PAGES = {
  "/security": () => import("@/pages/security/SecurityOverview.vue"),
  "/security/holds": () => import("@/pages/security/SecurityHolds.vue"),
  "/security/findings": () => import("@/pages/security/SecurityFindings.vue"),
  "/security/flags": () => import("@/pages/security/SecurityFlags.vue"),
  "/security/exposure": () => import("@/pages/security/SecurityExposure.vue"),
  "/security/trends": () => import("@/pages/security/SecurityTrends.vue"),
  "/security/coverage": () => import("@/pages/security/SecurityCoverage.vue"),
  "/security/scanners": () => import("@/pages/security/SecurityScanners.vue"),
};
const SECURITY_ROUTES = Object.entries(SECURITY_PAGES).map(([path, component]) => ({
  path: path.slice("/security".length).replace(/^\//, ""),
  component,
  meta: { verb: SECURITY_PAGE_VERBS[path] },
}));

type AuthState = ReturnType<typeof useAuth>;

/* The backend delivers the tokens in the URL **fragment**, not the query string:
   a fragment is never transmitted to a server, so it stays out of the access log
   of whatever serves this SPA and out of any proxy in front of it. Returning a
   route without the hash is what then clears it from the address bar, so it
   survives only until the first navigation. */
function oidcCallbackParams(to: RouteLocationNormalized): URLSearchParams | null {
  /* `window.location.hash`, not `to.hash`. vue-router's `parseURL` returns
     `hash: decode(hash)` — it runs `decodeURIComponent` over the *whole*
     fragment before any guard sees it. The backend percent-encodes each value
     individually (`url_encode` in `sso.rs`), so by the time `to.hash` exists
     that encoding has already been undone once and `URLSearchParams` would
     decode a second time. The access token and state survive it (base64url and
     hex have nothing to decode), but the refresh token is an opaque
     provider-issued string: one containing `+` comes back with a space, and one
     containing `&` splits into two parameters. The user is signed in and then
     unrecoverably signed out at the first refresh, with nothing to explain it.

     `to.hash` is still what the guard is triggered on; this reads the raw bytes
     of the same fragment. */
  const strip = (h: string) => (h.startsWith("#") ? h.slice(1) : h);
  const live = typeof window !== "undefined" ? strip(window.location.hash) : "";
  /* An OIDC callback is always a full page load — the IdP redirected here — so
     the address bar holds this navigation's own fragment. Falling back to
     `to.hash` keeps an in-app navigation (where the address bar still shows the
     *previous* URL) reading the route it was given. */
  const raw = live.includes("oidc_access_token=") ? live : strip(to.hash);
  if (!raw) return null;
  const params = new URLSearchParams(raw);
  return params.has("oidc_access_token") ? params : null;
}

function handleOidcCallback(to: RouteLocationNormalized): RouteLocationRaw | null {
  const params = oidcCallbackParams(to);
  if (!params) return null;

  /* Consume the fragment the moment it is read, because it is read from the
     address bar and a guard redirect does not touch the address bar.
     `finalizeNavigation` is what calls `pushState`, and a guard that returns a
     location never gets there — so `window.location.hash` still carried the
     callback fragment when `beforeEach` re-ran for `/packages`, this function
     parsed the same parameters a second time, found the state already taken out
     of `sessionStorage` by the first pass, and bounced a sign-in that had just
     succeeded to `/login?error=oidcStateMismatch`. (Vue Router's
     infinite-redirect counter is `NODE_ENV !== "production"`-only, so a release
     build has nothing to stop the third pass doing it again.)

     Doing it here rather than leaving it to the returned route also takes the
     token out of the address bar one navigation earlier, which is where the
     comment above wanted it. */
  if (typeof window !== "undefined" && window.location.hash.includes("oidc_access_token=")) {
    window.history.replaceState(
      window.history.state,
      "",
      window.location.pathname + window.location.search,
    );
  }

  const incomingState = params.get("oidc_state") ?? "";
  const expectedState = sessionStorage.getItem(OIDC_STATE_KEY) ?? "";
  const destination = safeRedirect(sessionStorage.getItem(OIDC_REDIRECT_KEY));
  sessionStorage.removeItem(OIDC_STATE_KEY);
  sessionStorage.removeItem(OIDC_REDIRECT_KEY);

  /* The server has already checked that this state is one it issued, has not
     expired and has not been redeemed before. What it cannot check is that the
     login started in *this* browser — it has no way to tell two browsers apart.
     That is what this comparison is for, and why removing it would leave a real
     gap even though the server-side check exists. */
  if (!incomingState || incomingState !== expectedState) {
    /* A catalogue *key*, not a sentence. The router has no `setup` and the
       destination does — and putting a rendered sentence in a query string also
       pins it to the locale that was active when the redirect was built, which
       for an OIDC round-trip is a different page load entirely. `LoginPage`
       translates anything it recognises and shows the rest verbatim, so an
       error forwarded from the backend still reads. */
    return { path: "/login", query: { error: "loginPage.oidcStateMismatch" } };
  }

  const expiresIn = params.get("oidc_expires_in");
  storeTokens(
    String(params.get("oidc_access_token")),
    params.get("oidc_refresh_token"),
    expiresIn ? Number(expiresIn) : null,
    params.get("oidc_provider"),
  );
  return destination;
}

function handleOidcError(to: RouteLocationNormalized): RouteLocationRaw | null {
  if (!to.query.oidc_error) return null;
  sessionStorage.removeItem(OIDC_STATE_KEY);
  sessionStorage.removeItem(OIDC_REDIRECT_KEY);
  return { path: "/login", query: { error: String(to.query.oidc_error) } };
}

function waitForIdentity(identityReady: Ref<boolean>): Promise<void> {
  if (identityReady.value) return Promise.resolve();
  return new Promise<void>((resolve) => {
    const stop = watch(identityReady, (ready) => {
      if (ready) {
        stop();
        resolve();
      }
    });
  });
}

function checkAnonymousAccess(
  to: RouteLocationNormalized,
  { identity }: Pick<AuthState, "identity">,
): RouteLocationRaw | null {
  if (
    to.path !== "/login" &&
    identity.value?.role === "anonymous" &&
    identity.value?.has_registry_access === false
  ) {
    return { path: "/login" };
  }
  return null;
}

function checkMetaGuards(
  to: RouteLocationNormalized,
  {
    isAuthenticated,
    can,
    canAny,
    isOidcSession,
  }: Pick<AuthState, "isAuthenticated" | "can" | "canAny" | "isOidcSession">,
): RouteLocationRaw | undefined {
  if (to.meta.requiresAuth && !isAuthenticated.value) {
    return { path: "/login", query: { redirect: to.fullPath } };
  }
  if (to.meta.requiresOidcAuth && !isOidcSession.value) {
    // Signed in, just not through OIDC: sending them to "Sign in" reads as
    // being logged out. Their account hub is where the session does work.
    // Said there, not silently: the tokens tab is absent and the link they
    // followed was not wrong.
    if (isAuthenticated.value) return { path: "/me/profile", query: { from: "tokens" } };
    return { path: "/login", query: { redirect: to.fullPath } };
  }
  // RFC 0042 §4.3: an admin page is gated on the verb its reads ask for, not
  // on the role. A page missing from the table is refused (fail closed). A
  // signed-in caller is not sent to sign in again: they land on the first page
  // of the same section they may open, else of any section, else home.
  if (to.meta.securityArea && !canAny(SECURITY_VERBS)) {
    return isAuthenticated.value
      ? { path: "/" }
      : { path: "/login", query: { redirect: to.fullPath } };
  }
  // RFC 0050 §4.2: each `/security` page asks its own verb; a route without
  // one is refused (T9). A refused viewer lands on the first page they may
  // read in the same group, else in the space — never on an empty page.
  if (to.meta.securityArea) {
    const verb = to.meta.verb as PageVerb | undefined;
    if (!verb || !canOpen(can, verb)) {
      if (!isAuthenticated.value) return { path: "/login", query: { redirect: to.fullPath } };
      const section = securitySectionOf(to.path);
      return {
        path: (section && firstSecurityPage(can, section)) ?? firstSecurityPage(can) ?? "/",
      };
    }
  }
  if (to.meta.adminArea) {
    // A dynamic page (`…/registries/:name`) names its verb in `meta.verb`.
    const verb = (to.meta.verb as PageVerb | undefined) ?? ADMIN_PAGE_VERBS[to.path];
    if (!verb || !canOpen(can, verb)) {
      if (!isAuthenticated.value) return { path: "/login", query: { redirect: to.fullPath } };
      // The section listing the page, so a refused sub-page lands on its
      // summary (`…/instance-security/blocks` → `…/instance-security`); one
      // registry's page (`/admin/registry/…`) belongs to the Registries section.
      const owner =
        ADMIN_SECTIONS.find((s) => s.pages.some((p) => p.to === to.path)) ??
        ADMIN_SECTIONS.find((s) => s.also && to.path.startsWith(s.also));
      const section = owner?.to ?? to.path.split("/").slice(0, 3).join("/") + "/";
      return { path: firstAdminPage(can, section) ?? firstAdminPage(can) ?? "/" };
    }
  }
}

/**
 * Legacy paths resolve through one guard fed by `LEGACY_REDIRECTS`, rather than
 * ~20 hand-written `redirect` entries added one per moved page — which is how
 * the section list and its aliases drifted apart in the first place. Query and
 * hash are preserved: a bookmark with `?registry=npm1` keeps it (RFC 0003 §9).
 */
function handleLegacyPath(to: RouteLocationNormalized): RouteLocationRaw | null {
  const target =
    LEGACY_REDIRECTS[to.path] ??
    SECTION_INDEXES[to.path] ??
    legacyRegistryHub(to.path) ??
    reverseRedirect(to);
  if (!target) return null;
  // RFC 0050 decision 34: a target may name an anchor (`…#explain`); the
  // visitor's own hash, when they carried one, still wins.
  const [path = target, anchor] = target.split("#");
  return {
    path,
    query: to.query,
    hash: to.hash || (anchor ? `#${anchor}` : ""),
  };
}

/**
 * A path segment taken from the address bar, decoded once and re-encoded, so
 * `%2F..%2F` stays one segment and `//evil.example` never becomes an origin.
 * `null` for a segment that does not decode.
 */
export function reencodeSegment(segment: string): string | null {
  try {
    return encodeURIComponent(decodeURIComponent(segment));
  } catch {
    return null;
  }
}

/**
 * One registry's old page (RFC 0044), `observability/registries/:name`, to its
 * new one. The table is keyed by exact path, so the pattern needs this; the
 * segment is re-encoded and the result is a path, never a full URL (§6.4).
 */
function legacyRegistryHub(path: string): string | undefined {
  const segment = LEGACY_REGISTRY_HUB.exec(path)?.[1];
  const encoded = segment === undefined ? null : reencodeSegment(segment);
  return encoded === null ? undefined : `/admin/registry/${encoded}`;
}

/**
 * RFC 0046 §15 Q10: a path no route matches, from the section tree, back to
 * the page it was before. Inert for any path that is a route.
 */
function reverseRedirect(to: RouteLocationNormalized): string | undefined {
  if (to.name !== NOT_FOUND && to.matched.length > 0) return undefined;
  const direct = REVERSE_REDIRECTS[to.path];
  if (direct) return direct;
  const hub = REVERSE_REGISTRY_HUB.from.exec(to.path);
  const name = hub?.[1] === undefined ? null : reencodeSegment(hub[1]);
  return name === null ? undefined : REVERSE_REGISTRY_HUB.to(name);
}

/**
 * The catalog redirects, which need more than a table lookup.
 *
 * A package had two addresses — `/packages/detail?registry=&name=` and
 * `/explore/packages/:registry/:name` — and only one of them survived a
 * copy-paste. Both now resolve to the canonical path form, so old bookmarks and
 * anything in `docs/` keep working while a package gains a single identity.
 */
function handleCatalogPath(to: RouteLocationNormalized): RouteLocationRaw | null {
  if (to.path === "/explore") return { path: "/packages", query: to.query, hash: to.hash };

  const explore = /^\/explore\/packages\/([^/]+)\/(.+)$/.exec(to.path);
  if (explore) {
    return { path: `/packages/${explore[1]}/${explore[2]}`, query: to.query, hash: to.hash };
  }

  if (to.path === "/packages/detail" || to.path === "/admin/packages/detail") {
    const registry = String(to.query.registry ?? "");
    const name = String(to.query.name ?? "");
    // Without both we cannot name a package; the catalog is the honest landing.
    if (!registry || !name) return { path: "/packages" };
    const { registry: _r, name: _n, ...rest } = to.query;
    return {
      path: packagePath(registry, name),
      query: rest,
      hash: to.hash,
    };
  }
  return null;
}

export const router = createRouter({
  history: createWebHistory(),
  /**
   * Returning to a list returns to the place in it.
   *
   * Without this the router leaves the scroll offset wherever the browser put
   * it, which for an SPA is "wherever the previous page ended" — so pressing
   * Back from a package landed at the top of the catalog, and the row the reader
   * had opened was somewhere below the fold. `savedPosition` is populated only
   * on a *pop* (Back/Forward), which is exactly when the reader is returning
   * rather than arriving.
   *
   * `{ top: 0 }` for everything else: a fresh destination starts at its own
   * beginning, and this is also what makes a route change behave like a page
   * load for anyone who expects one.
   *
   * **Except when nothing but the query changed.** A page that keeps its reading
   * position in the URL — the catalog's search and page, the detail page's
   * selected version and version filter — issues a navigation per keystroke and
   * per row click, and every one of them was landing here and slamming the
   * viewport to the top. On the detail page that meant typing blind into a
   * filter that had just scrolled off the bottom of a page which opens with a
   * 104px headline. The reader has not gone anywhere: `to.path === from.path`
   * is precisely the case where the browser's own scroll offset is the right
   * answer, and `false` is how vue-router says "leave it alone".
   */
  scrollBehavior(to, from, savedPosition) {
    if (savedPosition) return savedPosition;
    // RFC 0050 §6.6: an anchor target (`/admin/access/authorization#simulate`).
    // A hash naming nothing on the new page opens it at the top, not at the
    // previous page's offset (vue-router only warns and does not scroll).
    if (to.hash && to.path !== from.path) {
      // `to.hash` is already decoded by vue-router; decoding again breaks a `%`.
      const el = document.getElementById(to.hash.slice(1));
      return el ? { el, top: 64 } : { top: 0 };
    }
    if (to.path === from.path) return false;
    return { top: 0 };
  },
  routes: [
    { path: "/", component: () => import("@/pages/HomePage.vue") },
    { path: "/login", component: () => import("@/pages/LoginPage.vue") },
    // One catalog and one canonical package URL (RFC 0003 §4.2). `/explore` and
    // both former detail URLs redirect here — see `handleCatalogPath`.
    { path: "/packages", component: () => import("@/pages/PackageCatalog.vue") },
    {
      path: "/packages/:registry/:name",
      component: () => import("@/pages/PackageDetailPage.vue"),
    },
    { path: "/setup", component: () => import("@/pages/SetupGuide.vue") },
    // RFC 0015-bis §4.5: open to anyone who may see the organisation; the
    // server answers an unknown and a hidden one with the same 404.
    { path: "/orgs/:slug", component: () => import("@/pages/OrgPage.vue") },

    // ── Account hub ────────────────────────────────────────────────────────
    // Four former top-level routes, reachable only from a dropdown, gathered
    // behind one heading. Tabs are routed, so each still deep-links — and
    // tokens only render on the route the user deliberately opened.
    {
      path: "/me",
      component: () => import("@/layouts/AccountLayout.vue"),
      meta: { requiresAuth: true },
      children: [
        { path: "profile", component: () => import("@/pages/MyProfile.vue") },
        {
          path: "tokens",
          component: () => import("@/pages/TokensPage.vue"),
          meta: { requiresOidcAuth: true },
        },
        { path: "orgs", component: () => import("@/pages/MyOrgs.vue") },
        { path: "cli", component: () => import("@/pages/CliDownload.vue") },
      ],
    },

    // ── Diagnostics hub ────────────────────────────────────────────────────
    {
      path: "/tools",
      component: () => import("@/layouts/ToolsLayout.vue"),
      children: [
        { path: "access-check", component: () => import("@/pages/AccessCheck.vue") },
        { path: "url-mapper", component: () => import("@/pages/PathMapper.vue") },
      ],
    },

    // ── The security space (RFC 0050 §6.6): its own sidebar, outside /admin ──
    {
      path: "/security",
      component: () => import("@/layouts/SecurityLayout.vue"),
      meta: { securityArea: true },
      children: [
        ...SECURITY_ROUTES,
        // The two groups' keys are paths a link may name: each lands on its
        // first page, as an admin section root does.
        { path: "triage", redirect: "/security/holds" },
        { path: "follow-up", redirect: "/security/trends" },
        {
          // One registry's coverage; the list's verb.
          path: "coverage/:registry",
          component: () => import("@/pages/security/SecurityCoverageRegistry.vue"),
          meta: { verb: "quarantine:read" },
        },
      ],
    },
    {
      path: "/admin",
      component: () => import("@/layouts/AdminLayout.vue"),
      meta: { adminArea: true },
      children: [
        /**
         * Real redirect routes for the section roots, not just `SECTION_INDEXES`.
         *
         * That table is consumed by a `beforeEach` guard, which runs on
         * *navigation*. `RouterLink` resolves its `href` statically, so a link
         * to `/admin/packages` — which had no route — logged
         * `[VUE_ROUTER_R0004] No match found` on every render and produced a
         * wrong `href`: clicking worked because the guard caught it, but
         * middle-click, open-in-new-tab and copy-link-address did not.
         *
         * Generated from the same table so the two can never disagree; the
         * guard stays as the fallback for typed URLs and old bookmarks.
         */
        { path: "", redirect: SECTION_INDEXES["/admin"] },
        ...Object.entries(SECTION_INDEXES)
          .filter(([from]) => from.startsWith("/admin/"))
          .map(([from, to]) => ({ path: from.slice("/admin/".length), redirect: to })),

        { path: "dashboard", component: () => import("@/pages/AdminDashboard.vue") },

        // ── Registries (RFC 0046 M3): what is wrong with a registry ──────────
        // RFC 0044 phase 5: every registry, and one registry's config and health.
        { path: "registries", component: () => import("@/pages/AdminRegistries.vue") },
        {
          // Singular: a registry named `upstream` must not be shadowed by a page.
          path: "registry/:name",
          component: () => import("@/pages/AdminRegistry.vue"),
          // GET /admin/registries/{name} asks system:read.
          meta: { verb: "system:read" },
        },
        { path: "registries/upstream", component: () => import("@/pages/AdminUpstream.vue") },
        { path: "registries/warming", component: () => import("@/pages/AdminWarming.vue") },
        { path: "registries/imports", component: () => import("@/pages/AdminImports.vue") },
        { path: "registries/air-gap", component: () => import("@/pages/AdminAirGap.vue") },

        // ── Packages ─────────────────────────────────────────────────────────
        { path: "packages/all", component: () => import("@/pages/AdminPackages.vue") },
        { path: "packages/bulk", component: () => import("@/pages/AdminBulk.vue") },
        { path: "packages/sbom", component: () => import("@/pages/AdminSbom.vue") },

        // ── Access: who may, and who may not ─────────────────────────────────
        {
          path: "access/authorization",
          component: () => import("@/pages/AdminAuthorization.vue"),
        },
        {
          path: "access/organisations",
          component: () => import("@/pages/AdminOrganisations.vue"),
        },
        { path: "access/beta-channel", component: () => import("@/pages/AdminBetaChannel.vue") },

        // ── Instance security (RFC 0050 §4.2): this server's own exposure ─────
        {
          path: "instance-security",
          component: () => import("@/pages/AdminInstanceSecurity.vue"),
        },
        { path: "instance-security/blocks", component: () => import("@/pages/AdminBlocks.vue") },

        // ── System: the instance itself ──────────────────────────────────────
        {
          path: "system/configuration",
          component: () => import("@/pages/AdminConfigReload.vue"),
        },
        { path: "system/banner", component: () => import("@/pages/AdminBanner.vue") },
        { path: "system/health", component: () => import("@/pages/AdminHealth.vue") },
        { path: "system/audit-log", component: () => import("@/pages/AuditLog.vue") },
        {
          path: "system/notifications",
          component: () => import("@/pages/AdminNotificationSubscriptions.vue"),
        },
        {
          path: "system/inbound-events",
          component: () => import("@/pages/AdminInboundEvents.vue"),
        },
      ],
    },
    // Last: the guard's legacy redirects run before a path lands here.
    {
      path: "/:pathMatch(.*)*",
      name: NOT_FOUND,
      component: () => import("@/pages/NotFoundPage.vue"),
    },
  ],
});

router.beforeEach(async (to) => {
  const auth = useAuth();

  const oidcResult = handleOidcCallback(to);
  if (oidcResult !== null) return oidcResult;

  const oidcError = handleOidcError(to);
  if (oidcError !== null) return oidcError;

  const legacy = handleLegacyPath(to);
  if (legacy !== null) return legacy;

  const catalog = handleCatalogPath(to);
  if (catalog !== null) return catalog;

  await waitForIdentity(auth.identityReady);

  const anonResult = checkAnonymousAccess(to, auth);
  if (anonResult !== null) return anonResult;

  return checkMetaGuards(to, auth);
});

/** Generate and store a fresh OIDC state value, then return it. */
export function generateOidcState(redirect?: string): string {
  const state = crypto.randomUUID();
  sessionStorage.setItem(OIDC_STATE_KEY, state);
  if (redirect) sessionStorage.setItem(OIDC_REDIRECT_KEY, safeRedirect(redirect));
  else sessionStorage.removeItem(OIDC_REDIRECT_KEY);
  return state;
}
