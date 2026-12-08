import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { listMock, setVisibilityMock } = vi.hoisted(() => ({
  listMock: vi.fn(),
  setVisibilityMock: vi.fn(),
}));

vi.mock("@/client/sdk.gen", () => ({
  listOrgPackages: listMock,
  setPackageVisibility: setVisibilityMock,
}));
vi.mock("@/composables/useAuth", async () => {
  const { ref } = await import("vue");
  return { useAuth: () => ({ token: ref("t") }) };
});

import OrgPackagesTab from "./OrgPackagesTab.vue";
import { Select } from "@/components/ui/select";

const ORG = {
  slug: "acme",
  name: "ACME",
  description: "",
  created_at: "2026-12-04T00:00:00Z",
  migrated: false,
  namespaces: [
    { registry: "npm-local", prefix: "@acme" },
    { registry: "maven-local", prefix: "fr.acme" },
  ],
};
const NOW = new Date().toISOString();
const PAGE = {
  items: [
    { registry: "npm-local", name: "@acme/ui", latest: "1.0.1", visibility: "team", updated: NOW },
    {
      registry: "npm-local",
      name: "@acme/cli",
      latest: "0.4.0",
      visibility: "internal",
      updated: NOW,
    },
  ],
  total: 2,
  page: 0,
  per_page: 50,
};

const RouterLink = { props: ["to"], template: "<a :href='to'><slot /></a>" };

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
});

async function mountTab(
  props: Partial<{ canUpload: boolean; canManage: boolean; org: object }> = {},
) {
  const wrapper = mount(OrgPackagesTab, {
    props: {
      org: ORG as never,
      registries: [],
      canUpload: false,
      canManage: false,
      ...props,
    } as never,
    global: {
      stubs: { RouterLink, NamespaceUpload: { template: "<div data-testid='upload' />" } },
    },
  });
  active = wrapper;
  await flushPromises();
  return wrapper;
}

describe("OrgPackagesTab (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    listMock.mockReset().mockResolvedValue({ data: structuredClone(PAGE) });
    setVisibilityMock.mockReset().mockResolvedValue({ data: undefined });
  });

  it("lets an owner set a package's visibility in its row, a reader only read it", async () => {
    const reader = await mountTab();
    expect(reader.findAllComponents(Select)).toHaveLength(1);
    reader.unmount();

    const owner = await mountTab({ canManage: true });
    const rowSelects = owner.findAllComponents(Select).slice(1);
    expect(rowSelects).toHaveLength(2);
    expect(rowSelects[0]!.props("modelValue")).toBe("team");
    expect(rowSelects[0]!.props("ariaLabel")).toBe("Package visibility: @acme/ui");
    rowSelects[0]!.vm.$emit("update:modelValue", "private");
    await flushPromises();
    expect(setVisibilityMock).toHaveBeenCalledWith({
      path: { registry: "npm-local", name: "@acme/ui" },
      body: { visibility: "private" },
    });
    expect(owner.findAllComponents(Select)[1]!.props("modelValue")).toBe("private");

    setVisibilityMock.mockResolvedValue({ error: { message: "wider than the operator allows" } });
    owner.findAllComponents(Select)[2]!.vm.$emit("update:modelValue", "public");
    await flushPromises();
    expect(owner.get('tbody [role="alert"]').text()).toContain("wider than the operator allows");
    expect(owner.findAllComponents(Select)[2]!.props("modelValue")).toBe("internal");
  });

  it("lists one table across registries, `team` shown as Organisation", async () => {
    const wrapper = await mountTab();
    const rows = wrapper.findAll("tbody tr");
    expect(rows).toHaveLength(2);
    expect(rows[0]!.text()).toContain("@acme/ui");
    expect(rows[0]!.text()).toContain("Organisation");
    expect(rows[1]!.text()).toContain("Internal");
    expect(rows[0]!.get("a").attributes("href")).toBe("/packages/npm-local/%40acme%2Fui");
  });

  it("filters by registry through the API", async () => {
    const wrapper = await mountTab();
    const select = wrapper.findComponent(Select);
    expect((select.props("options") as { value: string }[]).map((o) => o.value)).toEqual([
      "",
      "npm-local",
      "maven-local",
    ]);
    select.vm.$emit("update:modelValue", "maven-local");
    await flushPromises();
    expect(listMock).toHaveBeenLastCalledWith({
      path: { slug: "acme" },
      query: { registry: "maven-local", page: 0, per_page: 50 },
    });
  });

  it("shows Upload to maintainers and owners only", async () => {
    const reader = await mountTab();
    expect(reader.findAll("button").some((b) => b.text() === "Upload")).toBe(false);
    reader.unmount();

    const writer = await mountTab({ canUpload: true });
    const upload = writer.findAll("button").find((b) => b.text() === "Upload")!;
    expect(upload.attributes("aria-expanded")).toBe("false");
    await upload.trigger("click");
    expect(writer.find('[data-testid="upload"]').exists()).toBe(true);
  });

  it("says nothing is published yet when the list is empty", async () => {
    listMock.mockResolvedValue({ data: { ...PAGE, items: [], total: 0 } });
    const wrapper = await mountTab();
    expect(wrapper.text()).toContain(
      "Nothing is published under this organisation's namespaces yet.",
    );
  });

  it("shows the API's message when the list fails", async () => {
    listMock.mockResolvedValue({ error: { message: "upstream gone" } });
    const wrapper = await mountTab();
    expect(wrapper.get('[role="alert"]').text()).toContain("upstream gone");
  });

  it("draws the empty organisation, with Attach for an owner only", async () => {
    const member = await mountTab({ org: { ...ORG, namespaces: [] } });
    expect(member.text()).toContain("No namespace yet.");
    expect(member.findAll("button").some((b) => b.text() === "Attach a namespace")).toBe(false);
    member.unmount();

    const owner = await mountTab({ org: { ...ORG, namespaces: [] }, canManage: true });
    await owner
      .findAll("button")
      .find((b) => b.text() === "Attach a namespace")!
      .trigger("click");
    expect(owner.emitted("attach")).toHaveLength(1);
  });
});
