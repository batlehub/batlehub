import { mount } from "@vue/test-utils";
import { describe, expect, it } from "vitest";

import PackageMasthead from "./PackageMasthead.vue";

const RouterLink = { props: ["to"], template: "<a :href='to'><slot /></a>" };

const DATA = {
  registry: "npm-local",
  name: "@acme/ui",
  gate: { beta_member: false },
  links: null,
};

const mountHead = (data: object) =>
  mount(PackageMasthead, {
    props: { data: data as never, unfilteredTotal: 1 },
    global: { stubs: { RouterLink } },
  });

describe("PackageMasthead, the owning organisation (RFC 0015-bis §4.5)", () => {
  it("links the organisation the server named", () => {
    const wrapper = mountHead({ ...DATA, organisation: { slug: "acme", name: "ACME" } });
    expect(wrapper.text()).toContain("Organisation: ACME ›");
    expect(wrapper.get('a[href="/orgs/acme"]').text()).toContain("ACME");
  });

  it("says nothing when the server named none (hidden, or no organisation)", () => {
    const wrapper = mountHead(DATA);
    expect(wrapper.text()).not.toContain("Organisation:");
    expect(wrapper.find('a[href^="/orgs/"]').exists()).toBe(false);
  });
});
