import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createMemoryHistory, createRouter } from "vue-router";

const { getOrgMock, listRegistriesMock, auth } = vi.hoisted(() => ({
  getOrgMock: vi.fn(),
  listRegistriesMock: vi.fn(),
  auth: { admin: false } as {
    admin: boolean;
    token?: import("vue").Ref<string>;
    identity?: import("vue").Ref<unknown>;
  },
}));

vi.mock("@/client/sdk.gen", () => ({
  getOrg: getOrgMock,
  listRegistries: listRegistriesMock,
}));

vi.mock("@/composables/useAuth", async () => {
  const { ref, computed } = await import("vue");
  auth.token = ref("t");
  auth.identity = ref<unknown>(null);
  return {
    useAuth: () => ({
      token: auth.token,
      identity: auth.identity,
      isAdmin: computed(() => auth.admin),
    }),
  };
});

import OrgPage from "./OrgPage.vue";

const ORG = {
  slug: "acme",
  name: "ACME",
  description: "Internal platform libraries.",
  created_at: "2026-12-04T00:00:00Z",
  migrated: false,
  namespaces: [
    { registry: "npm-local", prefix: "@acme" },
    { registry: "maven-local", prefix: "fr.acme" },
  ],
  package_count: 3,
  member_counts: { owners: 2, maintainers: 2, members: 0 },
};

const ALICE = { user_id: "oidc:alice", role: "user", groups: ["acme-dev"] };

/** A promise the test settles by hand, to order the answers. */
function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
});

let router: ReturnType<typeof createRouter>;

async function mountPage(query = "") {
  // A test that mounts twice would otherwise leave the first page watching the caller.
  active?.unmount();
  router = createRouter({
    history: createMemoryHistory(),
    routes: [
      { path: "/orgs/:slug", component: OrgPage },
      { path: "/:p(.*)*", component: { template: "<div />" } },
    ],
  });
  await router.push(`/orgs/acme${query}`);
  const wrapper = mount(OrgPage, {
    global: {
      plugins: [router],
      stubs: {
        OrgPackagesTab: { template: "<div data-testid='packages-tab' />" },
        OrgMembersTab: { template: "<div data-testid='members-tab' />" },
        OrgNamespacesTab: true,
        OrgSettingsTab: {
          props: ["org"],
          template: "<div data-testid='settings-tab'>{{ org.name }}</div>",
        },
        OrgAttachDialog: true,
      },
    },
  });
  active = wrapper;
  await flushPromises();
  return wrapper;
}

const tabs = (w: ReturnType<typeof mount>) =>
  w.findAll('[role="tab"]').map((t) => t.text().replace(/\s+/g, " "));

describe("OrgPage (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    auth.admin = false;
    auth.token!.value = "t";
    auth.identity!.value = ALICE;
    listRegistriesMock.mockReset().mockResolvedValue({ data: [] });
    getOrgMock.mockReset();
  });

  it("shows the loading state until the organisation answers", async () => {
    getOrgMock.mockReturnValue(new Promise(() => {}));
    const wrapper = await mountPage();
    expect(wrapper.get('[role="status"]').text()).toContain("Loading the organisation");
  });

  it("draws the owner's header and every tab with its count", async () => {
    getOrgMock.mockResolvedValue({ data: { ...ORG, role: "owner" }, response: { status: 200 } });
    const wrapper = await mountPage();
    expect(getOrgMock).toHaveBeenCalledWith({ path: { slug: "acme" } });
    expect(wrapper.get("h1").text()).toBe("ACME");
    expect(wrapper.text()).toContain("Internal platform libraries.");
    expect(tabs(wrapper)).toEqual(["Packages 3", "Members 4", "Namespaces 2", "Settings"]);
    expect(wrapper.find('[data-testid="packages-tab"]').exists()).toBe(true);
  });

  it("hides Settings from a maintainer, and Members and Settings from an outsider", async () => {
    getOrgMock.mockResolvedValue({
      data: { ...ORG, role: "maintainer" },
      response: { status: 200 },
    });
    expect(tabs(await mountPage())).toEqual(["Packages 3", "Members 4", "Namespaces 2"]);

    getOrgMock.mockResolvedValue({
      data: { ...ORG, role: null, member_counts: null },
      response: { status: 200 },
    });
    expect(tabs(await mountPage())).toEqual(["Packages 3", "Namespaces 2"]);
  });

  it("gives an admin the owner's tabs", async () => {
    auth.admin = true;
    getOrgMock.mockResolvedValue({ data: { ...ORG, role: null }, response: { status: 200 } });
    expect(tabs(await mountPage())).toContain("Settings");
  });

  it("falls back to Packages when ?tab= asks for a tab the caller cannot have", async () => {
    getOrgMock.mockResolvedValue({ data: { ...ORG, role: "member" }, response: { status: 200 } });
    const wrapper = await mountPage("?tab=settings");
    expect(wrapper.find('[data-testid="settings-tab"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="packages-tab"]').exists()).toBe(true);
  });

  it("opens the tab ?tab= names", async () => {
    getOrgMock.mockResolvedValue({ data: { ...ORG, role: "owner" }, response: { status: 200 } });
    const wrapper = await mountPage("?tab=members");
    expect(wrapper.find('[data-testid="members-tab"]').exists()).toBe(true);
  });

  it("answers an unknown or hidden organisation with one page that discloses nothing", async () => {
    getOrgMock.mockResolvedValue({
      error: { message: "organisation not found" },
      response: { status: 404 },
    });
    const wrapper = await mountPage();
    const page = wrapper.get('[data-testid="org-not-found"]');
    expect(page.text()).toContain("Organisation not found");
    expect(page.text()).toContain(
      "There is no organisation at this address, or you cannot see it.",
    );
    expect(wrapper.find('[role="tab"]').exists()).toBe(false);
  });

  it("shows any other failure with the API's own message and a retry", async () => {
    getOrgMock.mockResolvedValueOnce({
      error: { message: "database unavailable" },
      response: { status: 503 },
    });
    const wrapper = await mountPage();
    const alert = wrapper.get('[role="alert"]');
    expect(alert.text()).toContain("database unavailable");

    getOrgMock.mockResolvedValueOnce({
      data: { ...ORG, role: "owner" },
      response: { status: 200 },
    });
    await wrapper
      .findAll("button")
      .find((b) => b.text() === "Try again")!
      .trigger("click");
    await flushPromises();
    expect(wrapper.get("h1").text()).toBe("ACME");
  });

  it("reports a network failure rather than throwing", async () => {
    getOrgMock.mockRejectedValue(new Error("boom"));
    const wrapper = await mountPage();
    expect(wrapper.get('[role="alert"]').text()).toContain("boom");
  });

  it("keeps the page and its open tab across a silent token refresh", async () => {
    getOrgMock.mockResolvedValue({ data: { ...ORG, role: "owner" }, response: { status: 200 } });
    const wrapper = await mountPage("?tab=settings");
    const settings = wrapper.get('[data-testid="settings-tab"]').element;
    // The refresh: a new token, then `/me` answering again for the same person.
    auth.token!.value = "t2";
    auth.identity!.value = { ...ALICE, groups: [...ALICE.groups] };
    await flushPromises();
    expect(getOrgMock).toHaveBeenCalledTimes(1);
    expect(wrapper.get('[data-testid="settings-tab"]').element).toBe(settings);
  });

  it("reloads in place, without the loading state, when the caller changes", async () => {
    getOrgMock.mockResolvedValue({ data: { ...ORG, role: "owner" }, response: { status: 200 } });
    const wrapper = await mountPage("?tab=settings");
    const later = deferred<unknown>();
    getOrgMock.mockReturnValueOnce(later.promise);
    auth.identity!.value = { ...ALICE, groups: ["acme-dev", "ops"] };
    await flushPromises();
    expect(getOrgMock).toHaveBeenCalledTimes(2);
    expect(wrapper.find('[data-testid="settings-tab"]').exists()).toBe(true);
    later.resolve({ data: { ...ORG, name: "Acme", role: "owner" }, response: { status: 200 } });
    await flushPromises();
    expect(wrapper.get('[data-testid="settings-tab"]').text()).toBe("Acme");
  });

  it("drops an answer for a slug the reader has already left", async () => {
    const slow = deferred<unknown>();
    getOrgMock.mockReturnValueOnce(slow.promise);
    getOrgMock.mockResolvedValue({
      data: { ...ORG, slug: "beta", name: "BETA", role: "owner" },
      response: { status: 200 },
    });
    const wrapper = await mountPage("?tab=settings");
    await router.push("/orgs/beta?tab=settings");
    await flushPromises();
    expect(wrapper.get("h1").text()).toBe("BETA");
    slow.resolve({ data: { ...ORG, role: "owner" }, response: { status: 200 } });
    await flushPromises();
    expect(wrapper.get("h1").text()).toBe("BETA");
  });
});
