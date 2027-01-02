import assert from "node:assert/strict";
import { test } from "node:test";

import { withAccTitle } from "./mermaid-acc-title.mjs";

test("puts the title under the diagram-type line", () => {
  assert.equal(
    withAccTitle("flowchart LR\n  A --> B\n", "Request lifecycle"),
    "flowchart LR\n  accTitle: Request lifecycle\n  A --> B\n",
  );
});

test("skips leading blank lines to find the type line", () => {
  assert.equal(withAccTitle("\nsequenceDiagram\n", "X"), "\nsequenceDiagram\n  accTitle: X\n");
});

test("keeps a fence's own accTitle", () => {
  const own = "flowchart LR\n  accTitle: Mine\n  A --> B\n";
  assert.equal(withAccTitle(own, "Heading"), own);
});

test("folds the title to one line and defuses a %% comment", () => {
  assert.equal(withAccTitle("graph TD\n", "a\n b %% c"), "graph TD\n  accTitle: a b % c\n");
});

test("leaves the fence alone with no title", () => {
  assert.equal(withAccTitle("graph TD\n", ""), "graph TD\n");
  assert.equal(withAccTitle("graph TD\n", undefined), "graph TD\n");
});
