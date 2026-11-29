import type { SnippetContext } from "./registryTypes";

// Shared by the two snippet drift tests (console vs docs, CLI vs console), so
// both compare the same way.

/** A context whose values match the placeholders the documentation uses. */
export const placeholderCtx: SnippetContext = {
  base: "https://batlehub.example.com",
  registryName: "<registry>",
  registryUrl: "https://batlehub.example.com/proxy/<registry>",
  urlFor: (name) => `https://batlehub.example.com/proxy/${name}`,
  mode: "hybrid",
  isAuthenticated: true,
  token: "<token>",
  netrcHost: "batlehub.example.com",
  netrcLogin: "<user>",
  identity: null,
  selectedNames: {},
  signedDownloads: false,
};

/**
 * Reduce a line to what it asserts. Tokens, hosts and registry names are the
 * three things the two sides legitimately spell differently, and comparing them
 * would make the test fail on agreement.
 */
export function normalise(text: string): string[] {
  return text
    .split("\n")
    .map((l) =>
      l
        .replace(/<your-token>|\$\{BATLEHUB_TOKEN\}|<token>|\$BATLEHUB_TOKEN/g, "TOKEN")
        .replace(/<registry>|<registry-name>|internal-\w+/g, "REG")
        .replace(/\s+/g, " ")
        .trim(),
    )
    .filter((l) => l.length > 12 && !l.startsWith("#") && !l.startsWith("//"));
}
