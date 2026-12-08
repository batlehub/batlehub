import { describe, it, expect, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";

const { scannersMock } = vi.hoisted(() => ({ scannersMock: vi.fn() }));
vi.mock("@/client/sdk.gen", () => ({ securityScanners: scannersMock }));
vi.mock("vue-router", () => ({ RouterLink: { props: ["to"], template: "<a><slot/></a>" } }));

import ScannerHealthBlock from "./ScannerHealthBlock.vue";
import { formatRelative } from "@/lib/format";
import { useAuth } from "@/composables/useAuth";

const NOW = new Date().toISOString();
const queue = { queued: 0, deferred: 0, deferred_over_day: 0, failed: 1 };

async function mountWith(body: object) {
  scannersMock.mockResolvedValue({ data: body });
  const w = mount(ScannerHealthBlock);
  await flushPromises();
  return w;
}

describe("ScannerHealthBlock (RFC 0050 §4.5)", () => {
  it("lists live workers and what they cover, the queue, each scanner", async () => {
    const w = await mountWith({
      computed_at: NOW,
      workers: [{ worker_id: "worker-7f2c", last_seen: NOW, registries: [], live: true }],
      queue,
      scanners: [
        {
          name: "osv",
          state: "ok",
          last_ok_at: NOW,
          last_error_at: NOW,
          last_error_class: "http_503",
        },
        { name: "yara", state: "never_ran" },
      ],
    });
    expect(w.get('[data-testid="workers"]').text()).toContain("worker-7f2c");
    expect(w.get('[data-testid="workers"]').text()).toContain("covers every registry");
    expect(w.get('[data-testid="queue"]').text()).toContain("1 failed");
    const rows = w.findAll('[data-testid="scanner-rows"] tbody tr');
    expect(rows[0]!.text()).toContain("http_503");
    expect(rows[1]!.text()).toContain("never ran");
    expect(rows[1]!.get("[data-state]").attributes("data-state")).toBe("attention");
  });

  it("dates the outage from the worker seen last, whatever the list order", async () => {
    const recent = new Date(Date.now() - 2 * 3600_000).toISOString();
    const old = new Date(Date.now() - 5 * 86400_000).toISOString();
    const w = await mountWith({
      computed_at: NOW,
      workers: [
        { worker_id: "w-recent", last_seen: recent, registries: [], live: false },
        { worker_id: "w-old", last_seen: old, registries: [], live: false },
      ],
      queue,
      scanners: [],
    });
    const text = w.get('[data-testid="workers"]').text();
    expect(text).toContain(formatRelative(recent));
    expect(text).not.toContain(formatRelative(old));
  });

  it("says no worker runs, and that new versions stay held", async () => {
    const w = await mountWith({ computed_at: NOW, workers: [], queue, scanners: [] });
    expect(w.get('[data-testid="workers"]').text()).toContain("new versions stay held");
    expect(w.get('[data-testid="no-scanner"]').text()).toContain("No scanner is configured");
  });
});

describe("ScannerHealthBlock on a token refresh", () => {
  it("keeps what it shows on screen while a token refresh reloads it", async () => {
    scannersMock.mockReset();
    const w = await mountWith({ computed_at: NOW, workers: [], queue, scanners: [] });
    scannersMock.mockReturnValue(new Promise(() => {}));
    const calls = scannersMock.mock.calls.length;
    useAuth().token.value = "refreshed";
    await flushPromises();
    expect(scannersMock.mock.calls.length).toBeGreaterThan(calls);
    expect(w.text()).not.toContain("Loading…");
    expect(w.find('[data-testid="workers"]').exists()).toBe(true);
    useAuth().token.value = "";
  });
});
