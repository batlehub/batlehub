import { describe, it, expect, vi, afterEach } from "vitest";
import { withSetup } from "@/test/withSetup";
import { useBanner, type GlobalBanner } from "./useBanner";
import { client } from "@/client/client.gen";

// The SDK builds a `Request`, which needs an absolute URL.
client.setConfig({ baseUrl: "http://localhost" });

describe("useBanner", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("fetches the banner on mount", async () => {
    const banner: GlobalBanner = { message: "hi", level: "info", set_at: "now", set_by: "admin" };
    const fetchMock = vi.fn().mockResolvedValue(
      new Response(JSON.stringify(banner), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    vi.stubGlobal("fetch", fetchMock);

    const [state] = withSetup(() => useBanner());
    await vi.waitFor(() => expect(state.banner.value).toEqual(banner));

    expect((fetchMock.mock.calls[0][0] as Request).url).toMatch(/\/api\/v1\/banner$/);
  });

  it("ignores network errors and leaves the banner null", async () => {
    const fetchMock = vi.fn().mockRejectedValue(new Error("network down"));
    vi.stubGlobal("fetch", fetchMock);

    const [state] = withSetup(() => useBanner());
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalled());

    expect(state.banner.value).toBeNull();
  });

  it("keeps the banner already shown when a poll answers non-2xx", async () => {
    vi.useFakeTimers();
    const banner: GlobalBanner = { message: "hi", level: "info", set_at: "now", set_by: "admin" };
    const json = { "Content-Type": "application/json" };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(new Response(JSON.stringify(banner), { status: 200, headers: json }))
      .mockResolvedValueOnce(new Response("boom", { status: 500 }));
    vi.stubGlobal("fetch", fetchMock);

    const [state, app] = withSetup(() => useBanner());
    await vi.advanceTimersByTimeAsync(0);
    expect(state.banner.value).toEqual(banner);

    await vi.advanceTimersByTimeAsync(30_000);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(state.banner.value).toEqual(banner);
    app.unmount();
  });

  it("polls every 30s and stops after unmount", async () => {
    vi.useFakeTimers();
    const fetchMock = vi
      .fn()
      .mockResolvedValue(
        new Response("null", { status: 200, headers: { "Content-Type": "application/json" } }),
      );
    vi.stubGlobal("fetch", fetchMock);

    const [, app] = withSetup(() => useBanner());
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(30_000);
    expect(fetchMock).toHaveBeenCalledTimes(2);

    app.unmount();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });
});
