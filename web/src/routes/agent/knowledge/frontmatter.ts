const FRONTMATTER = /^\uFEFF?---\r?\n(?:[\s\S]*?\r?\n)?(?:---|\.\.\.)[ \t]*(?:\r?\n|$)/;

/**
 * A Markdown file without its frontmatter block: the preview shows the text,
 * and what the block says (description, verified day) is shown above it.
 * A block that is never closed is text, as the backend reads it.
 */
export function withoutFrontmatter(content: string): string {
  const match = FRONTMATTER.exec(content);
  return match ? content.slice(match[0].length) : content;
}
