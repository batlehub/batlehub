import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { detachMock, attachMock } = vi.hoisted(() => ({ detachMock: vi.fn(), attachMock: vi.fn() }));

vi.mock("@/client/sdk.gen", () => ({
  detachOrgNamespace: detachMock,
  attachOrgNamespace: attachMock,
}));

import OrgNamespacesTab from "./OrgNamespacesTab.vue";
import OrgAttachDialog from "./OrgAttachDialog.vue";

const ORG = {
  slug: "acme",
  name: "ACME",
  description: "",
  created_at: "2026-12-04T00:00:00Z",
  migrated: false,
  namespaces: [{ registry: "npm-local", prefix: "@acme" }],
};
const REGISTRIES = [
  { name: "npm-local", type: "npm", mode: "local" },
  { name: "maven-local", type: "maven", mode: "hybrid" },
  { name: "npmjs", type: "npm", mode: "proxy" },
] as never[];

const RouterLink = { props: ["to"], template: "<a :href='to'><slot /></a>" };

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
  document.body.innerHTML = "";
});

const dialog = () => document.querySelector('[role="dialog"]') as HTMLElement;
const button = (root: ParentNode, label: string) =>
  [...root.querySelectorAll("button")].find((b) => b.textContent?.trim() === label);

describe("OrgNamespacesTab (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    detachMock.mockReset().mockResolvedValue({ data: undefined });
    attachMock.mockReset().mockResolvedValue({ data: {} });
  });

  async function mountTab(canManage: boolean, namespaces = ORG.namespaces) {
    const wrapper = mount(OrgNamespacesTab, {
      props: { org: { ...ORG, namespaces }, registries: REGISTRIES, canManage },
      attachTo: document.body,
      global: { stubs: { RouterLink } },
    });
    active = wrapper;
    await flushPromises();
    return wrapper;
  }

  it("marks the operator's warnings in a Status column", async () => {
    const op = (sealed: boolean, org_grants_off: boolean) => ({
      visibility_floor: "public",
      sealed,
      org_grants_off,
      rules: [],
    });
    const wrapper = await mountTab(false, [
      { registry: "npm-local", prefix: "@acme", operator: op(false, false) },
      { registry: "maven-local", prefix: "fr.acme", operator: op(true, false) },
      { registry: "npm-local", prefix: "@acme-x", operator: op(false, true) },
    ] as never);
    expect(wrapper.findAll("thead th").map((h) => h.text())).toContain("Status");
    const rows = wrapper.findAll("tbody tr").map((r) => r.text());
    expect(rows[0]).toContain("ok");
    expect(rows[1]).toContain("⚠ sealed by operator");
    expect(rows[2]).toContain("⚠ roles disabled by operator");
  });

  it("has no Status column for a caller the server gave no facts", async () => {
    const wrapper = await mountTab(false);
    expect(wrapper.findAll("thead th").map((h) => h.text())).not.toContain("Status");
  });

  it("lists the namespaces with a link to the client's setup recipe", async () => {
    const wrapper = await mountTab(false);
    expect(wrapper.get("tbody tr").text()).toContain("@acme");
    expect(wrapper.get("tbody a").attributes("href")).toBe("/setup#npm");
    expect(button(wrapper.element, "Detach")).toBeUndefined();
    expect(button(wrapper.element, "Attach a namespace")).toBeUndefined();
  });

  it("shows the empty state, with the action for an owner only", async () => {
    const member = await mountTab(false, []);
    expect(member.text()).toContain("No namespace yet.");
    expect(member.text()).toContain(
      "Attach a prefix on a registry so this organisation can publish.",
    );
    expect(button(member.element, "Attach a namespace")).toBeUndefined();
    member.unmount();

    const owner = await mountTab(true, []);
    button(owner.element, "Attach a namespace")!.click();
    expect(owner.emitted("attach")).toHaveLength(1);
  });

  it("detaches after confirmation", async () => {
    const wrapper = await mountTab(true);
    button(wrapper.element, "Detach")!.click();
    await flushPromises();
    button(dialog(), "Detach")!.click();
    await flushPromises();
    expect(detachMock).toHaveBeenCalledWith({
      path: { slug: "acme", registry: "npm-local", prefix: "@acme" },
    });
    expect(wrapper.emitted("changed")).toHaveLength(1);
  });

  it("keeps the refusal in the dialog when only an administrator may detach", async () => {
    const msg = "3 packages exist under @acme; only an administrator can detach it.";
    detachMock.mockResolvedValue({ error: { message: msg } });
    const wrapper = await mountTab(true);
    button(wrapper.element, "Detach")!.click();
    await flushPromises();
    button(dialog(), "Detach")!.click();
    await flushPromises();
    expect(dialog().querySelector('[role="alert"]')!.textContent).toBe(msg);
    expect(wrapper.emitted("changed")).toBeUndefined();
  });
});

describe("OrgAttachDialog (RFC 0015-bis §4.2)", () => {
  beforeEach(() => {
    attachMock.mockReset().mockResolvedValue({ data: {} });
  });

  async function mountDialog(registries = REGISTRIES) {
    const wrapper = mount(OrgAttachDialog, {
      props: { open: false, slug: "acme", registries },
      attachTo: document.body,
    });
    await wrapper.setProps({ open: true });
    active = wrapper;
    await flushPromises();
    return wrapper;
  }

  async function typePrefix(value: string) {
    const input = dialog().querySelector("#org-attach-prefix") as HTMLInputElement;
    input.value = value;
    input.dispatchEvent(new Event("input"));
    await flushPromises();
  }

  it("attaches on the first local registry and reports it", async () => {
    const wrapper = await mountDialog();
    await typePrefix("@acme");
    button(dialog(), "Attach")!.click();
    await flushPromises();
    expect(attachMock).toHaveBeenCalledWith({
      path: { slug: "acme" },
      body: { registry: "npm-local", prefix: "@acme" },
    });
    expect(wrapper.emitted("attached")).toHaveLength(1);
  });

  it("shows the server's refusal, naming no hidden organisation", async () => {
    const msg = "@acme is sealed by the operator; it cannot be attached.";
    attachMock.mockResolvedValue({ error: { message: msg } });
    const wrapper = await mountDialog();
    await typePrefix("@acme");
    button(dialog(), "Attach")!.click();
    await flushPromises();
    expect(dialog().querySelector('[role="alert"]')!.textContent).toBe(msg);
    expect(wrapper.emitted("attached")).toBeUndefined();
  });

  it("says so when no registry can take a namespace", async () => {
    await mountDialog([{ name: "npmjs", type: "npm", mode: "proxy" }] as never[]);
    expect(dialog().textContent).toContain("a proxy registry cannot be attached");
    expect(button(dialog(), "Attach")!.disabled).toBe(true);
  });
});
