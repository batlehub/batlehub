import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { myOrgsMock, createMock, push, verbs } = vi.hoisted(() => ({
  myOrgsMock: vi.fn(),
  createMock: vi.fn(),
  push: vi.fn(),
  verbs: { value: [] as string[] },
}));

vi.mock("@/client/sdk.gen", () => ({ myOrgs: myOrgsMock, createOrg: createMock }));
vi.mock("vue-router", () => ({ useRouter: () => ({ push }) }));
vi.mock("@/composables/useAuth", async () => {
  const { ref } = await import("vue");
  return {
    useAuth: () => ({ token: ref("t"), can: (v: string) => verbs.value.includes(v) }),
  };
});

import MyOrgs from "./MyOrgs.vue";

const RouterLink = { props: ["to"], template: "<a :href='to'><slot /></a>" };
const org = (slug: string, role: string, n: number, packages?: number) => ({
  package_count: packages,
  slug,
  name: slug,
  description: "",
  created_at: "2026-12-04T00:00:00Z",
  migrated: false,
  role,
  namespaces: Array.from({ length: n }, (_, i) => ({
    registry: "npm-local",
    prefix: `@${slug}${i}`,
  })),
});

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
  document.body.innerHTML = "";
});

async function mountPage() {
  const wrapper = mount(MyOrgs, { attachTo: document.body, global: { stubs: { RouterLink } } });
  active = wrapper;
  await flushPromises();
  return wrapper;
}

const button = (root: ParentNode, label: string) =>
  [...root.querySelectorAll("button")].find((b) => b.textContent?.trim() === label);
const dialog = () => document.querySelector('[role="dialog"]') as HTMLElement;

describe("MyOrgs (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    verbs.value = [];
    myOrgsMock.mockReset();
    createMock.mockReset();
    push.mockReset();
  });

  it("lists the caller's organisations with role and namespace count", async () => {
    myOrgsMock.mockResolvedValue({
      data: [org("acme", "owner", 2, 3), org("platform", "maintainer", 1, 12)],
    });
    const wrapper = await mountPage();
    expect(wrapper.get("h2").text()).toBe("My organisations");
    const rows = wrapper
      .findAll("tbody tr")
      .map((r) => r.findAll("td").map((c) => c.text().trim()));
    expect(rows).toEqual([
      ["acme", "Owner", "2", "3"],
      ["platform", "Maintainer", "1", "12"],
    ]);
    expect(wrapper.findAll("thead th").map((h) => h.text())).toContain("Packages");
    expect(wrapper.get("tbody a").attributes("href")).toBe("/orgs/acme");
  });

  it("says how to join when the caller belongs to none, without Create", async () => {
    myOrgsMock.mockResolvedValue({ data: [] });
    const wrapper = await mountPage();
    expect(wrapper.text()).toContain("You are not a member of any organisation yet.");
    expect(wrapper.text()).toContain(
      "An owner of an organisation can add you; ask your team lead.",
    );
    expect(button(wrapper.element, "Create an organisation")).toBeUndefined();
  });

  it("offers Create to a caller holding orgs:create, and opens the new page", async () => {
    verbs.value = ["orgs:create"];
    myOrgsMock.mockResolvedValue({ data: [] });
    createMock.mockResolvedValue({ data: org("acme", "owner", 0) });
    const wrapper = await mountPage();
    button(wrapper.element, "Create an organisation")!.click();
    await flushPromises();
    const slug = dialog().querySelector("#org-create-slug") as HTMLInputElement;
    slug.value = "acme";
    slug.dispatchEvent(new Event("input"));
    await flushPromises();
    button(dialog(), "Create")!.click();
    await flushPromises();
    expect(createMock).toHaveBeenCalledWith({
      body: { slug: "acme", name: null, description: "" },
    });
    expect(push).toHaveBeenCalledWith("/orgs/acme");
  });

  it("shows a refused creation in the dialog", async () => {
    verbs.value = ["orgs:create"];
    myOrgsMock.mockResolvedValue({ data: [] });
    createMock.mockResolvedValue({ error: { message: "slug acme was used before" } });
    const wrapper = await mountPage();
    button(wrapper.element, "Create an organisation")!.click();
    await flushPromises();
    const slug = dialog().querySelector("#org-create-slug") as HTMLInputElement;
    slug.value = "acme";
    slug.dispatchEvent(new Event("input"));
    await flushPromises();
    button(dialog(), "Create")!.click();
    await flushPromises();
    expect(dialog().querySelector('[role="alert"]')!.textContent).toBe("slug acme was used before");
    expect(push).not.toHaveBeenCalled();
  });
});
