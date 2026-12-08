import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { editMock, applyMock, deleteMock, push } = vi.hoisted(() => ({
  editMock: vi.fn(),
  applyMock: vi.fn(),
  deleteMock: vi.fn(),
  push: vi.fn(),
}));

vi.mock("@/client/sdk.gen", () => ({
  editOrg: editMock,
  applyOrgVisibility: applyMock,
  deleteOrg: deleteMock,
}));
vi.mock("vue-router", () => ({ useRouter: () => ({ push }) }));

import OrgSettingsTab from "./OrgSettingsTab.vue";

const ORG = {
  slug: "acme",
  name: "ACME",
  description: "Internal platform libraries.",
  created_at: "2026-12-04T00:00:00Z",
  migrated: false,
  default_visibility: "internal" as const,
  namespaces: [{ registry: "npm-local", prefix: "@acme" }],
};

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
  document.body.innerHTML = "";
});

async function mountTab(org: object = ORG) {
  const wrapper = mount(OrgSettingsTab, { props: { org: org as never }, attachTo: document.body });
  active = wrapper;
  await flushPromises();
  return wrapper;
}

const button = (root: ParentNode, label: string) =>
  [...root.querySelectorAll("button")].find((b) => b.textContent?.trim() === label);
const dialog = () => document.querySelector('[role="dialog"]') as HTMLElement;

describe("OrgSettingsTab (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    editMock.mockReset().mockResolvedValue({ data: ORG });
    applyMock.mockReset().mockResolvedValue({ data: { count: 3 } });
    deleteMock.mockReset().mockResolvedValue({ data: undefined });
    push.mockReset();
  });

  it("offers the four visibilities, Organisation for `team`, with the current one checked", async () => {
    const wrapper = await mountTab();
    const labels = wrapper.findAll("fieldset label").map((l) => l.text());
    expect(labels).toEqual([
      "Public",
      "Internal",
      "Organisation",
      "Private",
      "Not set — the registry's default applies",
    ]);
    const checked = wrapper
      .findAll<HTMLInputElement>('input[type="radio"]')
      .filter((r) => r.element.checked);
    expect(checked.map((r) => r.element.value)).toEqual(["internal"]);
  });

  it("saves name, description and default visibility", async () => {
    const wrapper = await mountTab();
    await wrapper.get("#org-settings-name").setValue("Acme Corp");
    await wrapper.get('input[value="team"]').setValue(true);
    await wrapper.get("form").trigger("submit");
    await flushPromises();
    expect(editMock).toHaveBeenCalledWith({
      path: { slug: "acme" },
      body: { name: "Acme Corp", default_visibility: "team" },
    });
    expect(wrapper.text()).toContain("Saved.");
    expect(wrapper.emitted("changed")).toHaveLength(1);
  });

  it("sends only the fields that changed, so an unchanged default meets no floor", async () => {
    const wrapper = await mountTab();
    await wrapper.get("#org-settings-description").setValue("Shared libraries.");
    await wrapper.get("form").trigger("submit");
    await flushPromises();
    expect(editMock).toHaveBeenCalledWith({
      path: { slug: "acme" },
      body: { description: "Shared libraries." },
    });
  });

  it("announces a default wider than the operator allows", async () => {
    const msg = '"public" is wider than the operator allows here (internal).';
    editMock.mockResolvedValue({ error: { message: msg } });
    const wrapper = await mountTab();
    await wrapper.get('input[value="public"]').setValue(true);
    await wrapper.get("form").trigger("submit");
    await flushPromises();
    expect(wrapper.get('[role="alert"]').text()).toBe(msg);
  });

  it("applies the default to existing packages after confirmation", async () => {
    const wrapper = await mountTab();
    button(wrapper.element, "Apply to existing packages")!.click();
    await flushPromises();
    button(dialog(), "Apply to existing packages")!.click();
    await flushPromises();
    expect(applyMock).toHaveBeenCalledWith({ path: { slug: "acme" } });
    expect(wrapper.text()).toContain("3 packages updated.");
  });

  it("shows an unset default as Not set, checked, and keeps it unset on save", async () => {
    const wrapper = await mountTab({ ...ORG, default_visibility: null });
    const checked = wrapper.findAll("fieldset label").filter((l) => l.get("input").element.checked);
    expect(checked.map((l) => l.text())).toEqual(["Not set — the registry's default applies"]);
    await wrapper.get("form").trigger("submit");
    await flushPromises();
    expect(editMock.mock.calls[0]![0].body).not.toHaveProperty("default_visibility");
  });

  it("clears a saved default through Not set", async () => {
    const wrapper = await mountTab();
    const notSet = wrapper.findAll("fieldset label").find((l) => l.text().startsWith("Not set"))!;
    await notSet.get("input").setValue(true);
    await wrapper.get("form").trigger("submit");
    await flushPromises();
    expect(editMock.mock.calls[0]![0].body.default_visibility).toBeNull();
  });

  it("disables Apply while no default is saved", async () => {
    const wrapper = await mountTab({ ...ORG, default_visibility: null });
    expect(button(wrapper.element, "Apply to existing packages")!.disabled).toBe(true);
  });

  it("disables Delete with the reason while a namespace is attached", async () => {
    const wrapper = await mountTab();
    expect(button(wrapper.element, "Delete organisation")!.disabled).toBe(true);
    expect(wrapper.text()).toContain("Detach every namespace first");
  });

  it("deletes once the slug is typed, then goes to My organisations", async () => {
    const wrapper = await mountTab({ ...ORG, namespaces: [] });
    button(wrapper.element, "Delete organisation")!.click();
    await flushPromises();
    const input = dialog().querySelector("input") as HTMLInputElement;
    input.value = "acme";
    input.dispatchEvent(new Event("input"));
    await flushPromises();
    button(dialog(), "Delete organisation")!.click();
    await flushPromises();
    expect(deleteMock).toHaveBeenCalledWith({ path: { slug: "acme" } });
    expect(push).toHaveBeenCalledWith("/me/orgs");
  });
});

describe("OrgSettingsTab, the operator's floor (RFC 0015-bis §4.2, §4.5)", () => {
  beforeEach(() => {
    editMock.mockReset().mockResolvedValue({ data: ORG });
  });

  const op = (visibility_floor: string, extra: object = {}) => ({
    visibility_floor,
    sealed: false,
    org_grants_off: false,
    rules: [],
    ...extra,
  });

  it("disables the options wider than the narrowest floor, naming it", async () => {
    const wrapper = await mountTab({
      ...ORG,
      namespaces: [
        { registry: "npm-local", prefix: "@acme", operator: op("public") },
        { registry: "maven-local", prefix: "fr.acme", operator: op("internal") },
      ],
    });
    const radios = wrapper.findAll<HTMLInputElement>("fieldset input[type=radio]");
    expect(radios.map((r) => r.element.disabled)).toEqual([true, false, false, false, false]);
    expect(wrapper.findAll("fieldset label")[0]!.text()).toContain(
      "disabled — the operator allows at most Internal here",
    );
  });

  it("lists what is set in config, one line per namespace", async () => {
    const wrapper = await mountTab({
      ...ORG,
      namespaces: [
        {
          registry: "npm-local",
          prefix: "@acme",
          operator: op("internal", { rules: ["release_age min_age_secs=0"] }),
        },
        {
          registry: "maven-local",
          prefix: "fr.acme",
          operator: op("public", { org_grants_off: true }),
        },
      ],
    });
    const block = wrapper.get('[data-testid="org-config"]');
    expect(block.text()).toContain("Set in config (read-only)");
    const lines = block.findAll("p").map((p) => p.text());
    expect(lines[0]).toContain("npm-local/@acme");
    expect(lines[0]).toContain("floor Internal · rules: release_age min_age_secs=0 · not sealed");
    expect(lines[1]).toContain("⚠ roles disabled by operator");
  });

  it("has neither when the server sent no operator facts", async () => {
    const wrapper = await mountTab();
    expect(wrapper.find('[data-testid="org-config"]').exists()).toBe(false);
    const radios = wrapper.findAll<HTMLInputElement>("fieldset input[type=radio]");
    expect(radios.every((r) => !r.element.disabled)).toBe(true);
  });
});
