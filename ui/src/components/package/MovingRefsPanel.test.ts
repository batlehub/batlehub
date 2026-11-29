import { describe, it, expect, vi, beforeEach } from "vitest";
import { mount, flushPromises } from "@vue/test-utils";

const { exploreForgeRefs } = vi.hoisted(() => ({ exploreForgeRefs: vi.fn() }));
vi.mock("@/client/sdk.gen", () => ({ exploreForgeRefs }));

import MovingRefsPanel from "./MovingRefsPanel.vue";

function ok(body: unknown) {
  return { data: body, response: { ok: true, status: 200 } };
}

function panel() {
  return mount(MovingRefsPanel, { props: { registry: "gh", name: "cli/cli" } });
}

describe("MovingRefsPanel", () => {
  beforeEach(() => exploreForgeRefs.mockReset());

  it("lists what the instance resolved, with short SHAs and what moved", async () => {
    exploreForgeRefs.mockResolvedValue(
      ok({
        registry: "gh",
        package: "cli/cli",
        remembered: true,
        refs: [
          {
            git_ref: "main",
            ref_kind: "branch",
            sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            resolved_at: "2026-09-04T10:00:00Z",
            previous_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
          },
          {
            git_ref: "v2.60.0",
            ref_kind: "tag",
            sha: "cccccccccccccccccccccccccccccccccccccccc",
            resolved_at: "2026-09-03T10:00:00Z",
          },
        ],
      }),
    );
    const w = panel();
    await flushPromises();
    expect(exploreForgeRefs).toHaveBeenCalledWith({ path: { registry: "gh", name: "cli/cli" } });
    const rows = w.find('[data-testid="moving-refs-rows"]');
    expect(rows.exists()).toBe(true);
    expect(rows.text()).toContain("main");
    expect(rows.text()).toContain("aaaaaaa");
    expect(rows.text()).not.toContain("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    expect(rows.text()).toContain("bbbbbbb");
    expect(rows.text()).toContain("v2.60.0");
  });

  it("renders nothing on a registry that is not a forge", async () => {
    exploreForgeRefs.mockResolvedValue({ error: {}, response: { ok: false, status: 404 } });
    const w = panel();
    await flushPromises();
    expect(w.find('[data-testid="moving-refs-panel"]').exists()).toBe(false);
  });

  it("says when this deployment remembers nothing rather than showing an empty list", async () => {
    exploreForgeRefs.mockResolvedValue(
      ok({ registry: "gh", package: "cli/cli", remembered: false, refs: [] }),
    );
    const w = panel();
    await flushPromises();
    expect(w.find('[data-testid="moving-refs-none"]').exists()).toBe(true);
  });

  it("renders nothing when the request never reached the server", async () => {
    exploreForgeRefs.mockResolvedValue({ error: new TypeError("Failed to fetch") });
    const w = panel();
    await flushPromises();
    expect(w.find('[data-testid="moving-refs-panel"]').exists()).toBe(false);
  });
});
