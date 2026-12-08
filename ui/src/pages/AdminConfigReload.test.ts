import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { mount, flushPromises, type VueWrapper } from "@vue/test-utils";

/**
 * The config endpoints the page reads through the generated client, funnelled
 * into one mock keyed by path so a test can route and inspect them by URL.
 */
const { apiMock } = vi.hoisted(() => ({ apiMock: vi.fn() }));

const sdk = vi.hoisted(() => ({
  applyPendingReloadMock: vi.fn(),
  discardPendingReloadMock: vi.fn(),
  reloadConfigMock: vi.fn(),
  listConfigChangesMock: vi.fn(),
}));
vi.mock("@/client/sdk.gen", () => ({
  applyPendingReload: sdk.applyPendingReloadMock,
  discardPendingReload: sdk.discardPendingReloadMock,
  reloadConfig: sdk.reloadConfigMock,
  listConfigChanges: sdk.listConfigChangesMock,
  getConfigWarnings: () => apiMock("/admin/config/warnings"),
  getConfigContent: () => apiMock("/admin/config/content"),
  getPendingReload: () => apiMock("/admin/config/pending"),
  validateConfigContent: (opts: unknown) => apiMock("/admin/config/validate", opts),
  loadConfigFromContent: (opts: unknown) => apiMock("/admin/config/from-content", opts),
}));

/**
 * The page reads `?registry=` and registers a leave guard; both are driven
 * from here rather than through a real router.
 */
const nav = vi.hoisted(() => ({
  query: {} as Record<string, string>,
  leaveGuards: [] as (() => boolean | Promise<boolean>)[],
}));
vi.mock("vue-router", async (importOriginal) => ({
  ...(await importOriginal<typeof import("vue-router")>()),
  useRoute: () => ({ query: nav.query }),
  onBeforeRouteLeave: (guard: () => boolean | Promise<boolean>) => nav.leaveGuards.push(guard),
}));

import AdminConfigReload from "./AdminConfigReload.vue";
import { DestructiveConfirm } from "@/components/ui/destructive-confirm";

const soon = () => new Date(Date.now() + 5 * 60_000).toISOString();
const past = () => new Date(Date.now() - 60_000).toISOString();

const pending = (over: Record<string, unknown> = {}) => ({
  id: "11111111-1111-1111-1111-111111111111",
  created_at: new Date().toISOString(),
  expires_at: soon(),
  source: "file_watcher",
  diff: {
    added_registries: [],
    removed_registries: [],
    changed_registries: [],
    access_config_changed: false,
    limits_changed: false,
  },
  warnings: [],
  ...over,
});

const warning = (over: Record<string, unknown> = {}) => ({
  code: "registry_no_upstreams",
  message: "Registry 'legacy' has no upstreams configured.",
  path: "registries.legacy.upstreams",
  ...over,
});

/** One endpoint reply: what it answered, and how. */
type Reply = { status?: number; json?: unknown };

/**
 * Route every endpoint this page calls. `pendingBody` is the one most tests are
 * about; `over` replaces any other endpoint's reply by URL fragment, so a test
 * that cares about the editor does not have to restate the rest of the page.
 */
/** The generated client's result: `data` on 2xx, the parsed body as `error` otherwise. */
const sdkResult = (json: unknown, status: number) =>
  status < 400
    ? { data: json, response: { ok: true, status } }
    : { error: json ?? {}, response: { ok: false, status } };

function routes(pendingBody: unknown | null, over: Record<string, Reply> = {}) {
  const replies: Record<string, Reply> = {
    "/config/pending":
      pendingBody === null ? { status: 404, json: null } : { status: 200, json: pendingBody },
    "/config/warnings": { json: { warnings: [] } },
    "/config/content": { json: { content: "[server]\nport = 8080\n", is_readonly: false } },
    "/config/validate": { json: { warnings: [] } },
    "/config/from-content": { json: { warnings: [], pending_created: true } },
    ...over,
  };

  apiMock.mockImplementation((url: string) => {
    const key = Object.keys(replies).find((k) => url.includes(k));
    const reply = key ? replies[key] : { json: {} };
    return Promise.resolve(sdkResult(reply.json, reply.status ?? 200));
  });
}

/**
 * Every wrapper this file mounts, so teardown can unmount them.
 *
 * The page installs a 5 s `setInterval(fetchPending)` and `useBanner` a 30 s
 * one, both cleared only in `onUnmounted`. Mounting ~30 times without
 * unmounting left ~60 live intervals firing into *later* tests' mocks, which
 * makes `apiMock`'s call count depend on how long the suite ran rather
 * than on what the test did.
 */
const mounted: VueWrapper[] = [];

async function mountPage() {
  const wrapper = mount(AdminConfigReload, {
    global: { stubs: { RouterLink: true } },
  });
  mounted.push(wrapper);
  await flushPromises();
  await flushPromises();
  return wrapper;
}

type Page = VueWrapper;

const button = (w: Page, label: string | RegExp) =>
  w
    .findAll("button")
    .find((b) => (typeof label === "string" ? b.text().trim() === label : label.test(b.text())));

const applyButton = (w: Page) => button(w, "Apply");

/** The dialogs live behind a teleport, so they are reached as components. */
const dialogFor = (w: Page, action: string) =>
  w.findAllComponents(DestructiveConfirm).find((d) => d.props("action") === action)!;

/**
 * Click the dialog's real confirm button rather than emitting `confirm` on the
 * component: emitting calls the parent handler directly, so `canConfirm` — the
 * thing that gates `:disabled` on this very button — never runs, and every
 * assertion about the gate checks only that a prop was passed.
 *
 * By label, not by position: the dialog renders Cancel, the action, then a
 * trailing "Close", so `.at(-1)` silently clicks a button that does nothing.
 */
function confirmButton(action: string): HTMLButtonElement {
  const buttons = [...document.querySelectorAll<HTMLButtonElement>('[role="dialog"] button')];
  const button = buttons.find((b) => b.textContent?.trim().replace(/…$/, "") === action);
  expect(button, `no "${action}" button in the open dialog`).toBeTruthy();
  return button!;
}

/** Satisfy the type-to-confirm gate the way an operator does. */
async function typeConfirmName(name: string) {
  const input = document.querySelector<HTMLInputElement>("#destructive-confirm-name")!;
  input.value = name;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  await flushPromises();
}

async function confirmDialog(w: Page, action: string) {
  const dialog = dialogFor(w, action);
  expect(dialog.props("open")).toBe(true);
  let button = confirmButton(action);

  const confirmName = dialog.props("confirmName") as string;
  if (!dialog.props("reversible") && confirmName) {
    // The gate itself, asserted rather than assumed.
    expect(button.disabled, "an irreversible action was confirmable without typing its name").toBe(
      true,
    );
    await typeConfirmName(confirmName);
    button = confirmButton(action);
  }

  expect(button.disabled, "the dialog's own gate refused the confirmation").toBe(false);
  button.click();
  await flushPromises();
}

/** `useBanner` polls raw `fetch`; this is what it finds. */
function stubBanner(body: unknown) {
  vi.stubGlobal(
    "fetch",
    vi.fn(() => Promise.resolve(new Response(JSON.stringify(body), { status: 200 }))),
  );
}

/**
 * The page's question: "what is about to change, and do I accept it".
 *
 * §4.3's two assertions: a diff carrying only `access_config_changed` still
 * renders a decision surface, and an expired pending disables Apply.
 */
describe("AdminConfigReload", () => {
  beforeEach(() => {
    apiMock.mockReset();
    nav.query = {};
    nav.leaveGuards.length = 0;
    stubBanner(null);
    sdk.applyPendingReloadMock
      .mockReset()
      .mockResolvedValue({ data: { diff: { added_registries: ["npm"], removed_registries: [] } } });
    sdk.discardPendingReloadMock.mockReset().mockResolvedValue({ data: {} });
    sdk.reloadConfigMock
      .mockReset()
      .mockResolvedValue({ data: { diff: { added_registries: [], removed_registries: ["old"] } } });
    sdk.listConfigChangesMock.mockReset().mockResolvedValue({ data: { items: [] } });
  });

  // Unmount *before* clearing the body: a teleported dialog whose nodes have
  // already been removed makes Vue walk a detached fragment and throw.
  afterEach(() => {
    for (const wrapper of mounted.splice(0)) wrapper.unmount();
    document.body.innerHTML = "";
    vi.unstubAllGlobals();
  });

  /**
   * A change to RBAC alone used to render *nothing at all* — an empty badge row
   * that invites a blind apply, on the operator's decision surface.
   */
  it("renders a decision surface for an access-config-only change", async () => {
    routes(pending({ diff: { ...pending().diff, access_config_changed: true } }));
    const wrapper = await mountPage();

    expect(wrapper.text()).toMatch(/access control changed/i);
    expect(applyButton(wrapper)).toBeDefined();
  });

  it("disables Apply once the pending reload has expired", async () => {
    routes(pending({ expires_at: past() }));
    const wrapper = await mountPage();

    expect(applyButton(wrapper)?.attributes("disabled")).toBeDefined();
  });

  it("leaves Apply available while the pending reload is live", async () => {
    routes(pending());
    const wrapper = await mountPage();

    // `?.` makes a missing button satisfy `toBeUndefined()`, so the button has
    // to be shown to exist before its enabled-ness means anything.
    const apply = applyButton(wrapper);
    expect(apply, "Apply is not rendered at all").toBeDefined();
    expect(apply!.attributes("disabled")).toBeUndefined();
  });

  /**
   * A4: the snapshot carries the *candidate's* warnings.
   *
   * `PendingReload` has held them since it was written and the snapshot dropped
   * them, so the one surface that exists to review a change before applying it
   * could not show what the change would warn about. The page worked around it
   * by remembering the `validate` call — which is lost on any page reload, and
   * never existed for a file-watcher reload nobody staged by hand.
   */
  it("shows what the candidate config would warn about", async () => {
    routes(pending({ warnings: [warning()] }));
    const wrapper = await mountPage();

    expect(wrapper.text()).toContain("registries.legacy.upstreams");
    expect(wrapper.text()).toContain("no upstreams configured");
  });

  it("polls without flashing Loading, and not from a hidden tab", async () => {
    vi.useFakeTimers();
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
    try {
      routes(null);
      const wrapper = await mountPage();
      const polls = () =>
        apiMock.mock.calls.filter(([url]) => String(url).includes("/config/pending")).length;
      const before = polls();
      apiMock.mockImplementation((url: string) =>
        String(url).includes("/config/pending")
          ? new Promise(() => {})
          : Promise.resolve(sdkResult({}, 200)),
      );

      await vi.advanceTimersByTimeAsync(5_000);
      expect(polls()).toBe(before + 1);
      expect(wrapper.text()).not.toContain("Loading…");
      expect(wrapper.text()).toMatch(/no pending reload/i);

      hidden.mockReturnValue(true);
      await vi.advanceTimersByTimeAsync(15_000);
      expect(polls()).toBe(before + 1);
    } finally {
      hidden.mockRestore();
      vi.useRealTimers();
    }
  });

  it("says there is nothing staged rather than rendering an empty decision", async () => {
    routes(null);
    const wrapper = await mountPage();
    expect(wrapper.text()).toMatch(/no pending reload/i);
    expect(applyButton(wrapper)).toBeUndefined();
  });

  it("names every part of the diff it is asking the operator to accept", async () => {
    routes(
      pending({
        diff: {
          added_registries: ["npm"],
          removed_registries: ["legacy"],
          changed_registries: [{ name: "pypi", fields: ["upstreams", "mode"] }],
          access_config_changed: true,
          limits_changed: true,
        },
      }),
    );
    const wrapper = await mountPage();
    const text = wrapper.text();

    expect(text).toContain("+npm");
    expect(text).toContain("-legacy");
    // A changed registry used to render as a bare `~pypi`, saying nothing about what changed.
    expect(text).toContain("~pypi (upstreams, mode)");
    expect(text).toMatch(/access control changed/i);
    expect(text).toMatch(/limits changed/i);
  });

  /** RFC 0037 §6.5: a restart-only change used to stage with an empty diff. */
  it("lists what applies, what applies partly, and what needs a restart", async () => {
    routes(
      pending({
        diff: {
          added_registries: [],
          removed_registries: [],
          changed_registries: [],
          access_config_changed: false,
          limits_changed: false,
          applied: ["search.readmes"],
          partially_applied: ["registries[npm].upstreams"],
          restart_required: ["database.url"],
        },
      }),
    );
    const wrapper = await mountPage();
    const text = wrapper.text();

    expect(text).toMatch(/Applied everywhere\s*search\.readmes/);
    expect(text).toContain("registries[npm].upstreams");
    expect(text).toMatch(/Needs a restart\s*database\.url/);
    // A restart-only change is still a change to confirm.
    await applyButton(wrapper)!.trigger("click");
    expect(dialogFor(wrapper, "Apply").props("count")).toBe(3);
  });

  // ── Applying, discarding, forcing ───────────────────────────────────────────

  /**
   * PRODUCT.md principle 2: applying a staged config changes a running instance
   * other people depend on. The page's own copy used to admit there was "no
   * confirmation step"; now the count in the dialog is computed from the diff.
   */
  it("counts the staged changes in the apply confirmation, then applies them", async () => {
    routes(
      pending({
        diff: {
          added_registries: ["npm"],
          removed_registries: ["legacy"],
          changed_registries: [{ name: "pypi", fields: [] }],
          access_config_changed: true,
          limits_changed: false,
        },
      }),
    );
    const wrapper = await mountPage();

    await applyButton(wrapper)!.trigger("click");
    expect(dialogFor(wrapper, "Apply").props("count")).toBe(4);

    await confirmDialog(wrapper, "Apply");

    // The change on screen, by id: another admin's staged since is a 409.
    expect(sdk.applyPendingReloadMock).toHaveBeenCalledWith({
      body: { pending_id: "11111111-1111-1111-1111-111111111111" },
    });
    expect(wrapper.text()).toContain("Applied: +1 -0 registries");
    // The pending is gone, so the page must not still offer to apply it.
    expect(applyButton(wrapper)).toBeUndefined();
  });

  it("reports an apply failure instead of claiming the config changed", async () => {
    routes(pending());
    sdk.applyPendingReloadMock.mockResolvedValue({ error: { message: "validation failed" } });
    const wrapper = await mountPage();

    await applyButton(wrapper)!.trigger("click");
    await confirmDialog(wrapper, "Apply");

    expect(wrapper.text()).toContain("validation failed");
    expect(wrapper.text()).not.toContain("Applied:");
  });

  it("discards a pending reload without a confirmation, since nothing is lost", async () => {
    routes(pending());
    const wrapper = await mountPage();

    await button(wrapper, "Discard")!.trigger("click");
    await flushPromises();

    expect(sdk.discardPendingReloadMock).toHaveBeenCalled();
    expect(wrapper.text()).toMatch(/no pending reload/i);
  });

  it("reports a failed discard", async () => {
    routes(pending());
    sdk.discardPendingReloadMock.mockResolvedValue({ error: { message: "already gone" } });
    const wrapper = await mountPage();

    await button(wrapper, "Discard")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).toContain("already gone");
  });

  /**
   * Force reload applies whatever is on disk *unseen*. That is the one action
   * here the operator cannot review first, so it is the one that must not be
   * reversible-by-default friction.
   */
  it("makes force-reload type-to-confirm, then reloads", async () => {
    routes(null);
    const wrapper = await mountPage();

    await button(wrapper, "Reload now")!.trigger("click");
    const dialog = dialogFor(wrapper, "Force reload now");
    expect(dialog.props("reversible")).toBeFalsy();
    expect(dialog.props("confirmName")).toBe("reload");

    await confirmDialog(wrapper, "Force reload now");

    expect(sdk.reloadConfigMock).toHaveBeenCalled();
    expect(wrapper.text()).toContain("Reloaded: +0 -1 registries");
  });

  it("reports a failed force reload", async () => {
    routes(null);
    sdk.reloadConfigMock.mockResolvedValue({ error: { message: "config.toml is malformed" } });
    const wrapper = await mountPage();

    await button(wrapper, "Reload now")!.trigger("click");
    await confirmDialog(wrapper, "Force reload now");

    expect(wrapper.text()).toContain("config.toml is malformed");
  });

  // ── The editor ──────────────────────────────────────────────────────────────

  it("stages nothing until the content has been validated", async () => {
    routes(null);
    const wrapper = await mountPage();

    expect(button(wrapper, "Create pending reload")?.attributes("disabled")).toBeDefined();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).toContain('Config is valid. Click "Create pending reload"');
    const create = button(wrapper, "Create pending reload");
    expect(create, "Create pending reload is not rendered at all").toBeDefined();
    expect(create!.attributes("disabled")).toBeUndefined();
  });

  it("re-arms validation when the content is edited again", async () => {
    routes(null);
    const wrapper = await mountPage();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();
    await wrapper.get("textarea").setValue("[server]\nport = 9090\n");

    expect(button(wrapper, "Create pending reload")?.attributes("disabled")).toBeDefined();
  });

  it("shows what a valid candidate would warn about before it is staged", async () => {
    routes(null, { "/config/validate": { json: { warnings: [warning()] } } });
    const wrapper = await mountPage();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).toContain("registries.legacy.upstreams");
    expect(wrapper.text()).toContain("no upstreams configured");
  });

  it("shows a new warning that lands on an index the config in force already warns on", async () => {
    const old = warning({ code: "auth.plain-static-token", path: "auth[0].tokens[0]" });
    routes(null, {
      "/config/warnings": { json: { warnings: [old] } },
      // Same code, same positional path, one more of them: the second is new.
      "/config/validate": {
        json: { warnings: [old, warning({ ...old, path: "auth[0].tokens[1]" })] },
      },
    });
    const wrapper = await mountPage();
    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();
    expect(wrapper.text()).toContain("auth[0].tokens[1]");
    expect(wrapper.text().split("auth[0].tokens[0]").length - 1).toBe(2);
  });

  it("validates against a dismissed warning too, rather than hiding it twice", async () => {
    routes(null, {
      "/config/warnings": { json: { warnings: [warning()] } },
      "/config/validate": { json: { warnings: [warning()] } },
    });
    const wrapper = await mountPage();
    await button(wrapper, "Dismiss")!.trigger("click");
    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();
    expect(wrapper.text()).toContain("no upstreams configured");
  });

  it("surfaces the parser's complaint when validation fails", async () => {
    routes(null, {
      "/config/validate": { status: 400, json: { error: "expected `=` at line 3" } },
    });
    const wrapper = await mountPage();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).toContain("expected `=` at line 3");
    expect(wrapper.text()).not.toContain("Config is valid");
  });

  it("creates the pending reload and points at the review below", async () => {
    routes(null);
    const wrapper = await mountPage();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();
    await button(wrapper, "Create pending reload")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).toContain("Pending reload created.");
  });

  /**
   * The server deduped: these exact bytes are already loaded, so nothing was
   * staged. A green "created" here sends the admin to an Apply button that
   * answers "no pending reload".
   */
  it("says nothing was staged when the content is identical to the running config", async () => {
    routes(null, { "/config/from-content": { json: { warnings: [], pending_created: false } } });
    const wrapper = await mountPage();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();
    await button(wrapper, "Create pending reload")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).toContain("Nothing to stage");
    expect(wrapper.text()).not.toContain("Pending reload created.");
  });

  it("surfaces a failure to stage the content", async () => {
    routes(null, { "/config/from-content": { status: 500, json: { error: "disk full" } } });
    const wrapper = await mountPage();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();
    await button(wrapper, "Create pending reload")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).toContain("disk full");
  });

  it("stages against the file it loaded, so a newer file is never overwritten", async () => {
    routes(null, {
      "/config/content": {
        json: { content: "[server]\nport = 8080\n", is_readonly: false, content_hash: "abc123" },
      },
    });
    const wrapper = await mountPage();

    await button(wrapper, "Validate")!.trigger("click");
    await flushPromises();
    await button(wrapper, "Create pending reload")!.trigger("click");
    await flushPromises();

    const call = apiMock.mock.calls.find(([url]) => String(url).includes("/from-content"));
    expect(call?.[1]?.body).toMatchObject({ base_hash: "abc123" });
  });

  it("says why the config could not be read instead of showing an empty editor", async () => {
    routes(null, { "/config/content": { status: 500, json: {} } });
    const wrapper = await mountPage();

    expect(wrapper.text()).toContain("HTTP 500");
  });

  /**
   * RFC 0003 §6.4: a read-only config is a different screen, not this one with
   * the buttons greyed out.
   */
  it("swaps the editor for the read-only view when the config cannot be written", async () => {
    routes(null, {
      "/config/content": { json: { content: "[server]\nport = 8080\n", is_readonly: true } },
    });
    const wrapper = await mountPage();

    expect(wrapper.find("textarea").exists()).toBe(false);
    expect(button(wrapper, "Validate")).toBeUndefined();
    expect(wrapper.text()).toContain("read-only");
  });

  /** Hot reload off is what the *server* says — `is_readonly` on the content. */
  it("says hot reload is off, and withdraws every control that depends on it", async () => {
    routes(null, {
      "/config/content": { json: { content: "[server]\nport = 8080\n", is_readonly: true } },
      "/config/pending": { status: 503, json: {} },
    });
    const wrapper = await mountPage();

    expect(wrapper.text()).toContain("Hot reload is disabled on this instance");
    expect(wrapper.text()).toContain("BATLEHUB_DISABLE_HOT_RELOAD=1");
    expect(button(wrapper, "Reload now")).toBeUndefined();
    expect(button(wrapper, "Validate")).toBeUndefined();
  });

  /**
   * The P0 of the 2026-10-24 critique: `hotReloadEnabled = status !== 503`, so
   * any 503 — an ingress or database outage — announced the env flag and hid
   * the reload controls. A 503 on a writable instance is a failure, said as one.
   */
  it("never reads an outage's 503 as hot reload being disabled", async () => {
    routes(null, { "/config/pending": { status: 503, json: { error: "upstream unavailable" } } });
    const wrapper = await mountPage();

    expect(wrapper.text()).not.toContain("BATLEHUB_DISABLE_HOT_RELOAD=1");
    expect(wrapper.text()).toContain("The pending reload could not be checked.");
    expect(wrapper.text()).toContain("upstream unavailable");
    expect(button(wrapper, "Try again")).toBeDefined();
    expect(button(wrapper, "Reload now")?.attributes("disabled")).toBeUndefined();
  });

  it("keeps the reload controls visible but disabled while the config cannot be read", async () => {
    routes(null, { "/config/content": { status: 503, json: { error: "database unavailable" } } });
    const wrapper = await mountPage();

    expect(wrapper.text()).toContain("The configuration could not be loaded.");
    expect(wrapper.text()).toContain("database unavailable");
    expect(wrapper.text()).not.toContain("BATLEHUB_DISABLE_HOT_RELOAD=1");
    expect(wrapper.find("textarea").exists()).toBe(false);
    expect(button(wrapper, "Reload now")?.attributes("disabled")).toBeDefined();
  });

  it("retries the reads it could not make", async () => {
    routes(null, { "/config/content": { status: 500, json: {} } });
    const wrapper = await mountPage();
    routes(null);
    await button(wrapper, "Try again")!.trigger("click");
    await flushPromises();

    expect(wrapper.text()).not.toContain("The configuration could not be loaded.");
    expect(wrapper.find("textarea").exists()).toBe(true);
  });

  /** The editor folds away while a reload is staged: the diff is the decision. */
  it("folds the editor behind one control while a reload is staged", async () => {
    routes(pending());
    const wrapper = await mountPage();

    expect(wrapper.find("textarea").exists()).toBe(false);
    await button(wrapper, "Edit config")!.trigger("click");
    expect(wrapper.find("textarea").exists()).toBe(true);
  });

  // ── Warnings about the config in force ──────────────────────────────────────

  it("lists the warnings the running config raises, and lets them be dismissed", async () => {
    routes(null, { "/config/warnings": { json: { warnings: [warning()] } } });
    const wrapper = await mountPage();

    expect(wrapper.text()).toContain("Configuration warnings (1)");

    await button(wrapper, "Dismiss")!.trigger("click");
    expect(wrapper.text()).not.toContain("Configuration warnings");
  });

  /**
   * The pruning filter, which had no coverage despite a test for this panel.
   *
   * `fetchWarnings` rebuilds `dismissedCodes` by intersecting it with the fresh
   * server list, so a warning that goes away and comes back is worth showing
   * again. Invert that predicate and you either resurrect every dismissal on
   * the next reload or suppress a warning that has genuinely returned — and the
   * dismissal test above, which ends at the click, passes either way.
   */
  it("keeps a dismissal while the warning is still raised", async () => {
    routes(null, { "/config/warnings": { json: { warnings: [warning()] } } });
    const wrapper = await mountPage();

    await button(wrapper, "Dismiss")!.trigger("click");
    expect(wrapper.text()).not.toContain("Configuration warnings");

    // Re-read with the same warning still raised: the dismissal must survive,
    // or every reload resurrects everything the operator has already read.
    await button(wrapper, "Reload now")!.trigger("click");
    await confirmDialog(wrapper, "Force reload now");
    expect(wrapper.text()).not.toContain("Configuration warnings");
  });

  it("shows a dismissed warning again once it has gone and come back", async () => {
    routes(null, { "/config/warnings": { json: { warnings: [warning()] } } });
    const wrapper = await mountPage();

    await button(wrapper, "Dismiss")!.trigger("click");
    expect(wrapper.text()).not.toContain("Configuration warnings");

    // It clears — the dismissal has nothing left to apply to.
    routes(null, { "/config/warnings": { json: { warnings: [] } } });
    await button(wrapper, "Reload now")!.trigger("click");
    await confirmDialog(wrapper, "Force reload now");
    expect(wrapper.text()).not.toContain("Configuration warnings");

    // And it comes back, so it must be visible rather than still dismissed.
    routes(null, { "/config/warnings": { json: { warnings: [warning()] } } });
    await button(wrapper, "Reload now")!.trigger("click");
    await confirmDialog(wrapper, "Force reload now");
    expect(wrapper.text()).toContain("Configuration warnings (1)");
  });

  // ── RFC 0046 §6.3 / M5: the `?registry=` caret ──────────────────────────────

  describe("?registry= jump", () => {
    const CONTENT = '[server]\nport = 8080\n\n[[registries]]\nname = "npm"\ntype = "npm"\n';
    const editor = (w: Page) => w.get("textarea").element as HTMLTextAreaElement;
    const notice = (w: Page) => w.find('[data-testid="jump-notice"]');

    it("puts the caret on the registry's name line", async () => {
      nav.query = { registry: "npm" };
      routes(null, { "/config/content": { json: { content: CONTENT, is_readonly: false } } });
      const w = await mountPage();
      await flushPromises();
      expect(editor(w).selectionStart).toBe(CONTENT.indexOf('name = "npm"') + 12);
      expect(notice(w).attributes("role")).toBe("status");
      expect(notice(w).text()).toBe("Jumped to registry “npm”.");
    });

    /** Read on mount, the name would meet an empty editor and be dropped. */
    it("holds the name until content that loads late has settled", async () => {
      nav.query = { registry: "npm" };
      let release!: () => void;
      routes(null);
      const base = apiMock.getMockImplementation()!;
      apiMock.mockImplementation((url: string) =>
        url.includes("/config/content")
          ? new Promise((resolve) => {
              release = () => resolve(sdkResult({ content: CONTENT, is_readonly: false }, 200));
            })
          : base(url),
      );
      const w = await mountPage();
      expect(w.find("textarea").exists()).toBe(false);
      release();
      await flushPromises();
      await flushPromises();
      expect(editor(w).selectionStart).toBe(CONTENT.indexOf('name = "npm"') + 12);
    });

    it("says the registry is in another layer when the first file does not define it", async () => {
      nav.query = { registry: "pypi" };
      routes(null, { "/config/content": { json: { content: CONTENT, is_readonly: false } } });
      const w = await mountPage();
      await flushPromises();
      expect(notice(w).text()).toContain("defined in another config layer");
      expect(notice(w).get("a").attributes("href")).toMatch(
        /guide\/configuration#layered-config-files$/,
      );
    });

    /** T5: a name is matched against the text, never turned into a path. */
    it("preselects nothing for a traversal-shaped name", async () => {
      nav.query = { registry: "../x" };
      routes(null, { "/config/content": { json: { content: CONTENT, is_readonly: false } } });
      const w = await mountPage();
      await flushPromises();
      expect(document.activeElement).not.toBe(editor(w));
      expect(notice(w).text()).toContain("defined in another config layer");
      // Neither a path nor a request body carries the name.
      expect(JSON.stringify(apiMock.mock.calls)).not.toContain("..");
    });

    it("sets no caret while a reload is staged, and says why", async () => {
      nav.query = { registry: "npm" };
      routes(pending(), { "/config/content": { json: { content: CONTENT, is_readonly: false } } });
      const w = await mountPage();
      await flushPromises();
      expect(w.find("textarea").exists()).toBe(false);
      expect(notice(w).text()).toContain("A reload is staged");
    });
  });

  // ── RFC 0046 §15 question 9: an unsaved edit is not lost on navigation ──────

  describe("unsaved edit", () => {
    const leave = () => {
      const guard = nav.leaveGuards.at(-1);
      expect(guard, "the page registered no leave guard").toBeTruthy();
      return guard!();
    };
    const unloadPrevented = () => {
      const event = new Event("beforeunload", { cancelable: true });
      window.dispatchEvent(event);
      return event.defaultPrevented;
    };
    const edit = async (w: Page, text: string) => {
      await w.get("textarea").setValue(text);
      await flushPromises();
    };
    const leaveDialog = (w: Page) => dialogFor(w, "Discard");

    it("lets the page go freely before anything is edited", async () => {
      routes(null);
      await mountPage();
      expect(await leave()).toBe(true);
      expect(unloadPrevented()).toBe(false);
    });

    it("asks before leaving an edited editor, and stays on cancel", async () => {
      routes(null);
      const w = await mountPage();
      await edit(w, "[server]\nport = 9090\n");

      const decision = leave();
      await flushPromises();
      expect(leaveDialog(w).props("open")).toBe(true);
      leaveDialog(w).vm.$emit("update:open", false);
      expect(await decision).toBe(false);
    });

    it("leaves once the discard is confirmed", async () => {
      routes(null);
      const w = await mountPage();
      await edit(w, "[server]\nport = 9090\n");

      const decision = leave();
      await flushPromises();
      confirmButton("Discard").click();
      expect(await decision).toBe(true);
    });

    const contentReads = () =>
      apiMock.mock.calls.filter(([url]) => String(url).endsWith("/admin/config/content")).length;
    const rereadDialog = (w: Page) =>
      w
        .findAllComponents(DestructiveConfirm)
        .find((d) => String(d.props("consequence")).includes("re-reading the file"))!;

    it("re-reads the file at once when nothing is edited", async () => {
      routes(null);
      const w = await mountPage();
      const before = contentReads();
      await button(w, "Re-read from disk")!.trigger("click");
      await flushPromises();
      expect(contentReads()).toBe(before + 1);
      expect(rereadDialog(w).props("open")).toBe(false);
    });

    it("asks before re-reading the file over an edit, and keeps the edit on cancel", async () => {
      routes(null);
      const w = await mountPage();
      await edit(w, "[server]\nport = 9090\n");
      const before = contentReads();
      await button(w, "Re-read from disk")!.trigger("click");
      await flushPromises();
      expect(rereadDialog(w).props("open")).toBe(true);
      rereadDialog(w).vm.$emit("update:open", false);
      await flushPromises();
      expect(contentReads()).toBe(before);
      expect((w.get("textarea").element as HTMLTextAreaElement).value).toContain("9090");
    });

    it("is clean again once the edit is reverted", async () => {
      routes(null);
      const w = await mountPage();
      await edit(w, "[server]\nport = 9090\n");
      expect(unloadPrevented()).toBe(true);
      await edit(w, "[server]\nport = 8080\n");
      expect(await leave()).toBe(true);
      expect(unloadPrevented()).toBe(false);
    });

    it("is clean once the edit is staged as a pending reload", async () => {
      routes(null);
      const w = await mountPage();
      await edit(w, "[server]\nport = 9090\n");
      await button(w, "Validate")!.trigger("click");
      await flushPromises();
      await button(w, "Create pending reload")!.trigger("click");
      await flushPromises();
      expect(await leave()).toBe(true);
      expect(unloadPrevented()).toBe(false);
    });

    it("drops the tab-close prompt when the page goes away", async () => {
      routes(null);
      const w = await mountPage();
      await edit(w, "[server]\nport = 9090\n");
      expect(unloadPrevented()).toBe(true);
      w.unmount();
      mounted.splice(mounted.indexOf(w), 1);
      expect(unloadPrevented()).toBe(false);
    });
  });
});
