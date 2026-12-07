import { describe, it, expect } from "vitest";
import { mount } from "@vue/test-utils";
import NotFoundPage from "./NotFoundPage.vue";

describe("NotFoundPage", () => {
  it("says the page does not exist and links back to the catalog", () => {
    const wrapper = mount(NotFoundPage, {
      global: { stubs: { RouterLink: { props: ["to"], template: "<a :href='to'><slot/></a>" } } },
    });
    expect(wrapper.find("h1").text()).toBe("Page not found");
    expect(wrapper.find("a").attributes("href")).toBe("/packages");
    expect(wrapper.find("a").text()).toBe("Go to the catalog");
  });
});
