import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { listMock, setMock, removeMock, lookupMock } = vi.hoisted(() => ({
  listMock: vi.fn(),
  setMock: vi.fn(),
  removeMock: vi.fn(),
  lookupMock: vi.fn(),
}));

vi.mock("@/client/sdk.gen", () => ({
  listOrgMembers: listMock,
  setOrgMember: setMock,
  removeOrgMember: removeMock,
  lookupOrgSubjects: lookupMock,
}));

vi.mock("@/composables/useAuth", async () => {
  const { ref } = await import("vue");
  return { useAuth: () => ({ token: ref("t") }) };
});

import OrgMembersTab from "./OrgMembersTab.vue";
import { Select } from "@/components/ui/select";

const MEMBERS = [
  { subject: "user:oidc:alice", kind: "user", role: "owner" },
  { subject: "group:oidc1:acme-dev", kind: "group", role: "maintainer" },
  { subject: "user:oidc:carol", kind: "user", role: "maintainer" },
];

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
  document.body.innerHTML = "";
});

async function mountTab(canManage: boolean) {
  const wrapper = mount(OrgMembersTab, {
    props: { slug: "acme", canManage },
    attachTo: document.body,
  });
  active = wrapper;
  await flushPromises();
  return wrapper;
}

const button = (root: ParentNode, label: string) =>
  [...root.querySelectorAll("button")].find((b) => b.textContent?.trim() === label);
const dialog = () => document.querySelector('[role="dialog"]') as ParentNode;

describe("OrgMembersTab (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    listMock.mockReset().mockResolvedValue({ data: MEMBERS });
    setMock.mockReset().mockResolvedValue({ data: undefined });
    removeMock.mockReset().mockResolvedValue({ data: undefined });
    lookupMock.mockReset().mockResolvedValue({ data: [] });
  });

  it("lists members with their kind and role, without the kind prefix", async () => {
    const wrapper = await mountTab(false);
    const rows = wrapper.findAll("tbody tr").map((r) => r.text());
    expect(rows[0]).toContain("oidc:alice");
    expect(rows[0]).not.toContain("user:");
    expect(rows[1]).toContain("oidc1:acme-dev");
    expect(rows[1]).toContain("group");
    expect(rows[2]).toContain("Maintainer");
  });

  it("gives a non-owner the table without Add member, role selects or Remove", async () => {
    const wrapper = await mountTab(false);
    expect(button(wrapper.element, "Add member")).toBeUndefined();
    expect(button(wrapper.element, "Remove")).toBeUndefined();
    expect(wrapper.findAllComponents(Select)).toHaveLength(0);
  });

  it("gives an owner a role select and Remove on every row", async () => {
    const wrapper = await mountTab(true);
    expect(button(wrapper.element, "Add member")).toBeDefined();
    expect(wrapper.findAllComponents(Select)).toHaveLength(3);
    expect(wrapper.findAll("tbody button").filter((b) => b.text() === "Remove")).toHaveLength(3);
  });

  it("changes a role through PUT and reloads", async () => {
    const wrapper = await mountTab(true);
    wrapper.findAllComponents(Select)[2]!.vm.$emit("update:modelValue", "owner");
    await flushPromises();
    expect(setMock).toHaveBeenCalledWith({
      path: { slug: "acme", subject: "user:oidc:carol" },
      body: { role: "owner" },
    });
    expect(listMock).toHaveBeenCalledTimes(2);
  });

  it("announces the server's refusal of demoting the last owner", async () => {
    setMock.mockResolvedValue({
      error: { message: "alice is the last owner. Add another owner first." },
    });
    const wrapper = await mountTab(true);
    wrapper.findAllComponents(Select)[0]!.vm.$emit("update:modelValue", "member");
    await flushPromises();
    expect(wrapper.get('[role="alert"]').text()).toBe(
      "alice is the last owner. Add another owner first.",
    );
  });

  it("asks before removing, then removes through DELETE", async () => {
    const wrapper = await mountTab(true);
    await wrapper
      .findAll("tbody button")
      .find((b) => b.text() === "Remove")!
      .trigger("click");
    await flushPromises();
    expect(dialog().textContent).toContain("Remove oidc:alice");
    button(dialog(), "Remove")!.click();
    await flushPromises();
    expect(removeMock).toHaveBeenCalledWith({ path: { slug: "acme", subject: "user:oidc:alice" } });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });

  it("keeps the dialog open with the refusal when removal is refused", async () => {
    removeMock.mockResolvedValue({ error: { message: "last owner" } });
    const wrapper = await mountTab(true);
    await wrapper
      .findAll("tbody button")
      .find((b) => b.text() === "Remove")!
      .trigger("click");
    await flushPromises();
    button(dialog(), "Remove")!.click();
    await flushPromises();
    expect(dialog().querySelector('[role="alert"]')!.textContent).toBe("last owner");
  });

  it("opens the add-member dialog", async () => {
    const wrapper = await mountTab(true);
    button(wrapper.element, "Add member")!.click();
    await flushPromises();
    expect(dialog().textContent).toContain("Add a member");
  });
});

describe("OrgMembersTab, what the server knows (RFC 0015-bis §4.4, §4.5)", () => {
  beforeEach(() => {
    removeMock.mockReset().mockResolvedValue({ data: undefined });
  });

  it("marks a group no token has carried as not seen yet, and nothing else", async () => {
    listMock.mockReset().mockResolvedValue({
      data: [
        { subject: "group:oidc1:acme-dev", kind: "group", role: "maintainer", seen: false },
        { subject: "group:oidc1:ops", kind: "group", role: "member", seen: true },
        { subject: "group:oidc1:old", kind: "group", role: "member" },
        { subject: "user:oidc:alice", kind: "user", role: "owner" },
      ],
    });
    const wrapper = await mountTab(false);
    const rows = wrapper.findAll("tbody tr").map((r) => r.text());
    expect(rows[0]).toContain("not seen yet");
    expect(rows.slice(1).some((r) => r.includes("not seen yet"))).toBe(false);
  });

  it("warns that a user stays in through a group, and asks to remove anyway", async () => {
    listMock.mockReset().mockResolvedValue({
      data: [
        { subject: "group:oidc1:acme-dev", kind: "group", role: "maintainer" },
        {
          subject: "user:oidc:carol",
          kind: "user",
          role: "maintainer",
          via_groups: ["group:oidc1:acme-dev"],
        },
      ],
    });
    const wrapper = await mountTab(true);
    await wrapper
      .findAll("tbody button")
      .filter((b) => b.text() === "Remove")[1]!
      .trigger("click");
    await flushPromises();
    expect(dialog().textContent).toContain(
      "oidc:carol is also a member through oidc1:acme-dev (maintainer) and keeps that access.",
    );
    button(dialog(), "Remove anyway")!.click();
    await flushPromises();
    expect(removeMock).toHaveBeenCalledWith({ path: { slug: "acme", subject: "user:oidc:carol" } });
  });

  it("shows a group without a provider bare, and a provider's group as provider:name", async () => {
    listMock.mockReset().mockResolvedValue({
      data: [
        { subject: "group::platform", kind: "group", role: "maintainer" },
        { subject: "group:oidc1:acme-dev", kind: "group", role: "member" },
        {
          subject: "user:oidc:carol",
          kind: "user",
          role: "member",
          via_groups: ["group::platform"],
        },
      ],
    });
    const wrapper = await mountTab(true);
    const cells = wrapper.findAll("tbody tr").map((r) => r.find("td").text());
    expect(cells).toEqual(["platform", "oidc1:acme-dev", "oidc:carol"]);
    await wrapper
      .findAll("tbody button")
      .filter((b) => b.text() === "Remove")[2]!
      .trigger("click");
    await flushPromises();
    expect(dialog().textContent).toContain("through platform (maintainer)");
    expect(dialog().textContent).not.toContain(":platform");
  });

  it("marks a migrated member, and confirms its role with the same role", async () => {
    setMock.mockReset().mockResolvedValue({ data: undefined });
    listMock.mockReset().mockResolvedValue({
      data: [
        { subject: "group::acme-devs", kind: "group", role: "maintainer", verbs_pending: true },
        { subject: "user:oidc:carol", kind: "user", role: "member", verbs_pending: false },
      ],
    });
    const wrapper = await mountTab(true);
    const rows = wrapper.findAll("tbody tr").map((r) => r.text());
    expect(rows[0]).toContain("migrated, role not yet confirmed");
    expect(rows[1]).not.toContain("migrated");
    const confirm = wrapper.findAll("tbody button").filter((b) => b.text() === "Confirm role");
    expect(confirm).toHaveLength(1);
    await confirm[0]!.trigger("click");
    await flushPromises();
    expect(setMock).toHaveBeenCalledWith({
      path: { slug: "acme", subject: "group::acme-devs" },
      body: { role: "maintainer" },
    });
  });

  it("shows the marker without a confirm button to a non-owner", async () => {
    listMock.mockReset().mockResolvedValue({
      data: [
        { subject: "group::acme-devs", kind: "group", role: "maintainer", verbs_pending: true },
      ],
    });
    const wrapper = await mountTab(false);
    expect(wrapper.find("tbody tr").text()).toContain("migrated, role not yet confirmed");
    expect(button(wrapper.element, "Confirm role")).toBeUndefined();
  });

  it("keeps the plain dialog when no group is known to keep the user in", async () => {
    listMock.mockReset().mockResolvedValue({
      data: [{ subject: "user:oidc:carol", kind: "user", role: "member", via_groups: [] }],
    });
    const wrapper = await mountTab(true);
    await wrapper
      .findAll("tbody button")
      .find((b) => b.text() === "Remove")!
      .trigger("click");
    await flushPromises();
    expect(dialog().textContent).not.toContain("keeps that access");
    expect(button(dialog(), "Remove")).toBeDefined();
  });
});
