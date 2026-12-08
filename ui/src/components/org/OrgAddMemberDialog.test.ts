import { flushPromises, mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { setMock, lookupMock } = vi.hoisted(() => ({ setMock: vi.fn(), lookupMock: vi.fn() }));

vi.mock("@/client/sdk.gen", () => ({ setOrgMember: setMock, lookupOrgSubjects: lookupMock }));

import OrgAddMemberDialog from "./OrgAddMemberDialog.vue";

let active: ReturnType<typeof mount> | null = null;
afterEach(() => {
  active?.unmount();
  active = null;
  document.body.innerHTML = "";
  vi.useRealTimers();
});

async function mountDialog() {
  const wrapper = mount(OrgAddMemberDialog, {
    props: { open: false, slug: "acme" },
    attachTo: document.body,
  });
  await wrapper.setProps({ open: true });
  active = wrapper;
  await flushPromises();
  return wrapper;
}

const dialog = () => document.querySelector('[role="dialog"]') as HTMLElement;
const type = async (value: string) => {
  const input = dialog().querySelector("#org-member-who") as HTMLInputElement;
  input.value = value;
  input.dispatchEvent(new Event("input"));
  await flushPromises();
};
const submit = async () => {
  [...dialog().querySelectorAll("button")].find((b) => b.textContent?.trim() === "Add")!.click();
  await flushPromises();
};

describe("OrgAddMemberDialog (RFC 0015-bis §4.5)", () => {
  beforeEach(() => {
    setMock.mockReset().mockResolvedValue({ data: undefined });
    lookupMock.mockReset().mockResolvedValue({ data: ["user:oidc:carol", "user:oidc:carlos"] });
  });

  it("labels every field and says what the chosen role may do", async () => {
    await mountDialog();
    expect(dialog().textContent).toContain("Add a member");
    expect(dialog().querySelector('label[for="org-member-who"]')).not.toBeNull();
    expect(dialog().querySelector("legend")!.textContent).toContain("Kind");
    expect(dialog().textContent).toContain("can publish and yank");
  });

  it("looks users up only from three characters", async () => {
    vi.useFakeTimers();
    await mountDialog();
    await type("ca");
    vi.advanceTimersByTime(500);
    await flushPromises();
    expect(lookupMock).not.toHaveBeenCalled();

    await type("car");
    vi.advanceTimersByTime(500);
    await flushPromises();
    expect(lookupMock).toHaveBeenCalledWith({ path: { slug: "acme" }, query: { q: "car" } });
    expect(dialog().textContent).toContain("oidc:carlos");
  });

  it("adds a user with the kind prefix it was typed without", async () => {
    const wrapper = await mountDialog();
    await type("oidc:carol");
    await submit();
    expect(setMock).toHaveBeenCalledWith({
      path: { slug: "acme", subject: "user:oidc:carol" },
      body: { role: "maintainer" },
    });
    expect(wrapper.emitted("added")).toHaveLength(1);
    expect(wrapper.emitted("update:open")?.at(-1)).toEqual([false]);
  });

  it("adds a group as typed, and never looks groups up", async () => {
    await mountDialog();
    (dialog().querySelector('input[value="group"]') as HTMLInputElement).click();
    await flushPromises();
    await type("group:oidc1:acme-dev");
    await submit();
    // A debounce left over from the previous case may still fire; no group query may.
    expect(lookupMock.mock.calls.some(([o]) => String(o.query.q).includes("acme-dev"))).toBe(false);
    expect(setMock.mock.calls[0]![0].path.subject).toBe("group:oidc1:acme-dev");
  });

  it("shows the server's refusal in the dialog's live region", async () => {
    setMock.mockResolvedValue({ error: { message: "No user by that name is known here." } });
    const wrapper = await mountDialog();
    await type("oidc:nobody");
    await submit();
    expect(dialog().querySelector('[role="alert"]')!.textContent).toBe(
      "No user by that name is known here.",
    );
    expect(wrapper.emitted("added")).toBeUndefined();
  });
});
