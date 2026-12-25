/**
 * The accessible name of a rendered diagram.
 *
 * mermaid 13 draws every diagram as `<svg role="img">`, and an image needs a
 * name (axe `svg-img-alt`). The only name mermaid writes is the diagram's own
 * `accTitle:` line, which it turns into `<title>` + `aria-labelledby`. None of
 * the fences in the tree carries one, so the build gives each the heading it
 * sits under — what a sighted reader takes the diagram to be about. A fence
 * that declares its own `accTitle:` keeps it.
 *
 * Shared by `.vitepress/config.ts` (what ships) and `check-mermaid.mjs` (what
 * is parsed), so the gate parses the text the browser renders.
 */

/** `title` reduced to one line mermaid reads to its end: no `%%` comment opener. */
const clean = (title) => title.replace(/\s+/g, " ").replace(/%%/g, "%").trim();

/** `content` with an `accTitle:` line under its diagram-type line, unless it has one. */
export function withAccTitle(content, title) {
  if (/^\s*accTitle\s*:/m.test(content)) return content;
  const name = clean(title ?? "");
  if (!name) return content;
  const lines = content.split("\n");
  const head = lines.findIndex((line) => line.trim() !== "");
  if (head < 0) return content;
  lines.splice(head + 1, 0, `  accTitle: ${name}`);
  return lines.join("\n");
}
