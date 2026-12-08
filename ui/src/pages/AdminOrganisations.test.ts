import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { listMock, handoverMock } = vi.hoisted(() => ({
  listMock: vi.fn(),
  handoverMock: vi.fn(),
}));

vi.mock("@/client/sdk.gen", () => ({
  adminListOrgs: listMock,
  handoverOrg: handoverMock,
  createOrg: vi.fn(),
}));
vi.mock("vue-router", () => ({ useRouter: () => ({ push: vi.fn() }) }));
vi.mock("@/composables/useAuth", async () => {
  const { ref } = await import("vue");
  return { useAuth: () => ({ token: ref("t") }) };
});

import AdminOrganisations from "./AdminOrganisations.vue";

const RouterLink = { props: ["to"], template: "<a :href='to'><slot /></a>" };
const ORGS = [
  {
    slug: "acme-dev",
    name: "acme-dev",
    description: "",
    created_at: "2026-12-01T00:00:00Z",
    migrated: true,
    owners: 0,
    package_count: 3,
    owner_rows_left: 5,
    namespaces: [
      {
        registry: "npm-local",
        prefix: "@acme",
        operator: { visibility_floor: "public", sealed: true, org_grants_off: false, rules: [] },
      },
    ],
  },
  {
    slug: "platform",
    name: "Platform",
    description: "",
    created_at: "2026-12-04T00:00:00Z",
    migrated: false,
    owners: 2,
    package_count: 12,
    owner_rows_left: 0,
    namespaces: [],
  },
];

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
  document.body.innerHTML = "";
});

async function mountPage() {
  const wrapper = mount(AdminOrganisations, {
    attachTo: document.body,
    global: { stubs: { RouterLink } },
  });
  active = wrapper;
  await flushPromises();
  return wrapper;
}

const button = (root: ParentNode, label: string) =>
  [...root.querySelectorAll("button")].find((b) => b.textContent?.trim() === label);

describe("AdminOrganisations (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    listMock.mockReset().mockResolvedValue({ data: ORGS });
    handoverMock.mockReset().mockResolvedValue({ data: { count: 5 } });
  });

  it("turns ownerless organisations into a worklist", async () => {
    const wrapper = await mountPage();
    expect(wrapper.get('[data-testid="ownerless-banner"]').text()).toBe(
      "1 organisation has no owner — migrated from a namespace claim.",
    );
    const [migrated, created] = wrapper.findAll("tbody tr");
    expect(migrated!.text()).toContain("—");
    expect(migrated!.text()).toContain("npm-local/@acme");
    expect(migrated!.text()).toContain("migrated");
    expect(migrated!.findAll("a").map((a) => a.attributes("href"))).toContain(
      "/orgs/acme-dev?tab=members",
    );
    expect(created!.text()).not.toContain("Add owner");
    expect(created!.text()).not.toContain("Hand to the org");
  });

  it("shows packages, the operator's marker and the owner rows left (§4.5, §13)", async () => {
    const wrapper = await mountPage();
    expect(wrapper.findAll("thead th").map((h) => h.text())).toContain("Packages");
    const [migrated, created] = wrapper.findAll("tbody tr");
    const cells = (r: typeof migrated) => r!.findAll("td").map((c) => c.text().trim());
    expect(cells(migrated)).toContain("3");
    expect(cells(created)).toContain("12");
    expect(migrated!.text()).toContain("⚠ sealed by operator");
    expect(migrated!.text()).toContain("5 packages keep their owners");
    expect(created!.text()).not.toContain("keep their owners");
  });

  it("offers the hand-over only while owner rows are left", async () => {
    listMock.mockResolvedValue({ data: [{ ...ORGS[0], owner_rows_left: 0 }] });
    const wrapper = await mountPage();
    expect(button(wrapper.element, "Hand to the org")).toBeUndefined();
  });

  it("has no banner when every organisation has an owner", async () => {
    listMock.mockResolvedValue({ data: [ORGS[1]] });
    const wrapper = await mountPage();
    expect(wrapper.find('[data-testid="ownerless-banner"]').exists()).toBe(false);
  });

  it("hands a migrated organisation's packages over after confirmation", async () => {
    const wrapper = await mountPage();
    button(wrapper.element, "Hand to the org")!.click();
    await flushPromises();
    const dialog = document.querySelector('[role="dialog"]') as HTMLElement;
    expect(dialog.textContent).toContain("Hand the packages to acme-dev");
    button(dialog, "Hand to the org")!.click();
    await flushPromises();
    expect(handoverMock).toHaveBeenCalledWith({ path: { slug: "acme-dev" } });
    expect(wrapper.text()).toContain("5 packages handed to acme-dev.");
    expect(listMock).toHaveBeenCalledTimes(2);
  });

  it("keeps a refused hand-over in the dialog", async () => {
    handoverMock.mockResolvedValue({ error: { message: "administrators only" } });
    const wrapper = await mountPage();
    button(wrapper.element, "Hand to the org")!.click();
    await flushPromises();
    const dialog = document.querySelector('[role="dialog"]') as HTMLElement;
    button(dialog, "Hand to the org")!.click();
    await flushPromises();
    expect(dialog.querySelector('[role="alert"]')!.textContent).toBe("administrators only");
  });

  it("shows the API's message when the list is refused", async () => {
    listMock.mockResolvedValue({ error: { message: "administrators only" } });
    const wrapper = await mountPage();
    expect(wrapper.get('[role="alert"]').text()).toContain("administrators only");
  });

  it("opens the create dialog", async () => {
    const wrapper = await mountPage();
    button(wrapper.element, "Create")!.click();
    await flushPromises();
    expect(document.querySelector('[role="dialog"]')!.textContent).toContain(
      "Create an organisation",
    );
  });
});
