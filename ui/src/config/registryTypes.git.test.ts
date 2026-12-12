import { describe, expect, it } from "vitest";
import { gitRules, REGISTRY_TYPE_DEFS } from "./registryTypes";
import { placeholderCtx } from "./snippetNormalise";

const ctx = {
  ...placeholderCtx,
  registryUrl: "https://hub.example/proxy/github",
  git: { repos: ["rbenv/ruby-build", "asdf-vm/*", "*/ruby-build"], remote: "https://github.com/" },
};

describe("the git snippets (RFC 0056 §4.1)", () => {
  it("writes one rule per entry, the owner prefix for a glob, none for a leading glob", () => {
    expect(gitRules(ctx)).toEqual([
      {
        to: "https://hub.example/proxy/github/rbenv/ruby-build",
        from: "https://github.com/rbenv/ruby-build",
      },
      { to: "https://hub.example/proxy/github/asdf-vm/", from: "https://github.com/asdf-vm/" },
    ]);
  });

  it("is hidden when the registry has no git facet", () => {
    const github = REGISTRY_TYPE_DEFS.find((d) => d.id === "github");
    expect(github?.snippets.every((s) => s.showWhen?.({ ...ctx, git: null }) === false)).toBe(true);
    const config = github?.snippets[0]?.template(ctx) ?? "";
    expect(config).toContain(
      'git config --global url."https://hub.example/proxy/github/rbenv/ruby-build".insteadOf "https://github.com/rbenv/ruby-build"',
    );
    expect(config).toContain(
      'url."https://github.com/rbenv/ruby-build".pushInsteadOf "https://github.com/rbenv/ruby-build"',
    );
  });
});
