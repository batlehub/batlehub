import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { REGISTRY_TYPE_DEFS } from "./registryTypes";
import { normalise, placeholderCtx as ctx } from "./snippetNormalise";

/**
 * `batlehub-cli setup` writes client configuration from its own templates
 * (`cli/src/local/client_setup`), and the Setup Guide renders the same
 * configuration from `REGISTRY_TYPE_DEFS`. Nothing tied the two together, and
 * the console was already wrong for nvm and sdkman while the CLI was right.
 *
 * The fixture is what the CLI renders for each registry kind against the same
 * placeholder context; `cargo test -p batlehub-cli` fails when it is stale and
 * rewrites it under `UPDATE_SNAPSHOTS=1`. Every line the CLI writes must appear
 * in the console's snippets for that kind, after the normalisation the docs
 * comparison uses.
 */
const FIXTURE = resolve(process.cwd(), "src/config/__fixtures__/cli-setup-bodies.json");
const cli = JSON.parse(readFileSync(FIXTURE, "utf8")) as Record<string, string[]>;

/**
 * CLI lines the console deliberately does not show, keyed by registry kind and
 * then by normalised line, with the reason.
 */
const CLI_ONLY: Record<string, Record<string, string>> = {
  nix: {
    "extra-substituters = https://batlehub.example.com/proxy/REG/nix?priority=30":
      "the CLI writes the user's nix.conf (extra-substituters); the console shows /etc/nix/nix.conf (substituters)",
  },
  rubygems: {
    "- https://batlehub.example.com/proxy/REG/":
      "the CLI writes ~/.gemrc's :sources: list; the console shows the bundle mirror and gem sources commands",
  },
  goproxy: {
    "GOPROXY=https://batlehub.example.com/proxy/REG":
      "the CLI writes go's env file with credentials in ~/.netrc; the console shows an export with the token in the URL",
  },
  composer: {
    '"url": "https://batlehub.example.com/proxy/REG/"':
      "the console's entry has an options object after url, so its url line ends with a comma",
  },
};

describe("CLI setup bodies agree with the Setup Guide", () => {
  for (const def of REGISTRY_TYPE_DEFS) {
    const bodies = cli[def.id];
    if (!bodies) continue;
    // Whole lines, not substrings: `registry=…/` must not pass against a
    // console line that merely starts with it.
    const ui = new Set(
      def.snippets
        .filter((s) => !s.showWhen || s.showWhen(ctx))
        .flatMap((s) => normalise(s.template(ctx))),
    );

    it(`${def.id}: every line the CLI writes is in the console snippet`, () => {
      const missing = bodies
        .flatMap(normalise)
        .filter((line) => !(line in (CLI_ONLY[def.id] ?? {})) && !ui.has(line));
      expect(missing, `${def.id} lines the console does not show`).toEqual([]);
    });
  }

  // The two settings the exceptions above must never hide: a refused package
  // fails instead of being fetched around the proxy.
  const snippetText = (id: string) =>
    REGISTRY_TYPE_DEFS.find((d) => d.id === id)!
      .snippets.filter((s) => !s.showWhen || s.showWhen(ctx))
      .map((s) => s.template(ctx))
      .join("\n");

  it("goproxy: the console has no ,direct fallback, as the CLI", () => {
    expect(snippetText("goproxy")).not.toContain(",direct");
  });

  it("goproxy: a local registry keeps ,direct, having no public modules", () => {
    const def = REGISTRY_TYPE_DEFS.find((d) => d.id === "goproxy")!;
    const local = { ...ctx, mode: "local" };
    expect(def.snippets.map((s) => s.template(local)).join("\n")).toContain(",direct");
  });

  it("composer: the console turns packagist.org off, as the CLI", () => {
    expect(snippetText("composer")).toContain('"packagist.org": false');
  });

  it("the fixture covers at least one kind the console knows", () => {
    expect(REGISTRY_TYPE_DEFS.some((d) => d.id in cli)).toBe(true);
  });
});
