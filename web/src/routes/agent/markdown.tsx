import * as React from 'react';
import { Link } from 'react-router-dom';

import { cn } from '@/shell/lib/cn';

type HeadingLevel = 1 | 2 | 3 | 4;

export type MarkdownBlock =
  | { type: 'heading'; level: HeadingLevel; text: string }
  | { type: 'paragraph'; text: string }
  | { type: 'list'; ordered: boolean; items: string[] }
  | { type: 'code'; lang?: string; code: string }
  | { type: 'quote'; text: string }
  | { type: 'table'; headers: string[]; rows: string[][] };

const FENCE_RE = /^\s*```([\w-]+)?\s*$/;
const HEADING_RE = /^(#{1,4})\s+(.+)$/;
const UNORDERED_RE = /^\s*[-*+]\s+(.+)$/;
const ORDERED_RE = /^\s*\d+[.)]\s+(.+)$/;
const QUOTE_RE = /^\s*>\s?(.*)$/;

/**
 * Models occasionally append a block heading to the end of a sentence, for
 * example `已完成查询： ## 结果`. CommonMark only treats a heading marker as
 * block syntax at the start of a line, so repair that narrow case before
 * parsing. Fenced code is intentionally left byte-for-byte unchanged.
 */
export function normalizeMarkdownSource(content: string): string {
  const lines = content.replace(/\r\n/g, '\n').split('\n');
  let insideFence = false;

  return lines
    .map((line) => {
      if (FENCE_RE.test(line)) {
        insideFence = !insideFence;
        return line;
      }
      if (insideFence) return line;

      return line.replace(
        /([:：。.!?！？])\s+(#{1,4})\s+(?=\S)/g,
        '$1\n\n$2 ',
      );
    })
    .join('\n');
}

export function parseMarkdownBlocks(content: string): MarkdownBlock[] {
  const lines = normalizeMarkdownSource(content).split('\n');
  const blocks: MarkdownBlock[] = [];
  const paragraph: string[] = [];

  const flushParagraph = () => {
    const text = paragraph.join('\n').trim();
    if (text) blocks.push({ type: 'paragraph', text });
    paragraph.length = 0;
  };

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i] ?? '';
    const trimmed = line.trim();

    if (!trimmed) {
      flushParagraph();
      continue;
    }

    const fence = line.match(FENCE_RE);
    if (fence) {
      flushParagraph();
      const lang = fence[1];
      const code: string[] = [];
      i += 1;
      while (i < lines.length && !FENCE_RE.test(lines[i] ?? '')) {
        code.push(lines[i] ?? '');
        i += 1;
      }
      blocks.push(lang ? { type: 'code', lang, code: code.join('\n') } : { type: 'code', code: code.join('\n') });
      continue;
    }

    const heading = line.match(HEADING_RE);
    if (heading) {
      flushParagraph();
      const marks = heading[1] ?? '#';
      const text = heading[2] ?? '';
      blocks.push({
        type: 'heading',
        level: Math.min(marks.length, 4) as HeadingLevel,
        text: text.trim(),
      });
      continue;
    }

    if (isTableStart(lines, i)) {
      flushParagraph();
      const headers = splitTableRow(lines[i] ?? '');
      const rows: string[][] = [];
      i += 2;
      while (i < lines.length && isTableRow(lines[i] ?? '')) {
        rows.push(splitTableRow(lines[i] ?? ''));
        i += 1;
      }
      i -= 1;
      blocks.push({ type: 'table', headers, rows });
      continue;
    }

    const unordered = line.match(UNORDERED_RE);
    const ordered = line.match(ORDERED_RE);
    if (unordered || ordered) {
      flushParagraph();
      const listOrdered = Boolean(ordered);
      const items: string[] = [];
      while (i < lines.length) {
        const current = lines[i] ?? '';
        const match = listOrdered ? current.match(ORDERED_RE) : current.match(UNORDERED_RE);
        if (!match) break;
        items.push((match[1] ?? '').trim());
        i += 1;
      }
      i -= 1;
      blocks.push({ type: 'list', ordered: listOrdered, items });
      continue;
    }

    const quote = line.match(QUOTE_RE);
    if (quote) {
      flushParagraph();
      const parts = [(quote[1] ?? '').trim()];
      i += 1;
      while (i < lines.length) {
        const next = (lines[i] ?? '').match(QUOTE_RE);
        if (!next) break;
        parts.push((next[1] ?? '').trim());
        i += 1;
      }
      i -= 1;
      blocks.push({ type: 'quote', text: parts.join('\n') });
      continue;
    }

    paragraph.push(line);
  }

  flushParagraph();
  return blocks;
}

/**
 * How Markdown is set: `answer` is a Mole Agent answer in the chat, every line
 * 25px apart, the items of a list too, 40px from one block to the next, headings a
 * step larger than the text, bold and a tone darker. `article` is long text read as
 * a page: its blocks are bare, set by `.ms-article` (shell/polish/article.css).
 */
export type MarkdownVariant = 'default' | 'answer' | 'article';

export function MarkdownMessage({
  content,
  streaming,
  className,
  variant = 'default',
}: {
  content: string;
  streaming?: boolean;
  className?: string;
  variant?: MarkdownVariant;
}) {
  const { shown, ink } = useInkStream(content, Boolean(streaming));
  const blocks = React.useMemo(() => parseMarkdownBlocks(shown), [shown]);
  // The words still bleeding in are the newest, at the end of the block being written.
  const lastIndex = blocks.length - 1;
  return (
    <div
      className={cn(
        variant === 'article' && 'ms-article',
        variant === 'answer' && 'flex flex-col gap-[15px] leading-[25px] text-tx-1',
        variant === 'default' && 'flex flex-col gap-2.5 leading-relaxed',
        className,
      )}
    >
      {blocks.map((block, index) =>
        renderBlock(block, index, index === lastIndex && ink.length > 0 ? ink : null, variant),
      )}
    </div>
  );
}

/** The time a released character takes to bleed in: the length of `ms-ink` (polish/motion.css). */
const INK_MS = 600;
/** A backlog is worked off in about this many frames, never slower than a character a frame. */
const CATCH_UP_FRAMES = 12;

/** What one frame released: `start` and `end` index the shown text. */
interface InkChunk {
  start: number;
  end: number;
  born: number;
}

/**
 * An answer arrives in bursts. While it streams, release its text at an even pace instead, a
 * few characters a frame and faster when a burst piles up, and remember for a moment what each
 * frame released, so those characters bleed in like ink rather than drop in. Text already
 * there when the message mounts, and a message that never streamed, shows whole at once.
 */
function useInkStream(content: string, streaming: boolean): { shown: string; ink: readonly InkChunk[] } {
  const [frame, setFrame] = React.useState<{ length: number; ink: readonly InkChunk[] }>(() => ({
    length: content.length,
    ink: [],
  }));
  const latest = React.useRef(frame);
  const target = React.useRef(content.length);
  const streamed = React.useRef(streaming);
  const loop = React.useRef<number | null>(null);
  target.current = content.length;
  if (streaming) streamed.current = true;

  React.useEffect(() => {
    if (!streamed.current) {
      if (latest.current.length !== content.length || latest.current.ink.length > 0) {
        latest.current = { length: content.length, ink: [] };
        setFrame(latest.current);
      }
      return;
    }
    if (latest.current.length > content.length) {
      latest.current = { length: content.length, ink: [] };
      setFrame(latest.current);
    }
    if (loop.current !== null) return;

    const tick = (now: number) => {
      const { length, ink } = latest.current;
      const backlog = target.current - length;
      const next = backlog > 0 ? length + Math.max(1, Math.ceil(backlog / CATCH_UP_FRAMES)) : length;
      const alive = ink.filter((chunk) => now - chunk.born < INK_MS);
      if (next > length) alive.push({ start: length, end: next, born: now });
      if (next !== length || alive.length !== ink.length) {
        latest.current = { length: next, ink: alive };
        setFrame(latest.current);
      }
      loop.current = next < target.current || alive.length > 0 ? window.requestAnimationFrame(tick) : null;
    };
    loop.current = window.requestAnimationFrame(tick);
  }, [content]);

  React.useEffect(
    () => () => {
      if (loop.current !== null) window.cancelAnimationFrame(loop.current);
    },
    [],
  );

  return { shown: content.slice(0, frame.length), ink: frame.ink };
}

/**
 * Wrap the last characters of a block's inline nodes in fading spans, one per released chunk,
 * the newest last. A chunk's span keeps its key across renders, so it bleeds in once while
 * the text grows past it, and leaves the plain text it settles into unchanged.
 */
function bleedInk(nodes: readonly React.ReactNode[], ink: readonly InkChunk[]): React.ReactNode[] {
  const chunks = [...ink].reverse();
  let chunk = 0;
  let placed = 0;

  const walk = (list: readonly React.ReactNode[]): React.ReactNode[] => {
    const out: React.ReactNode[] = [];
    for (let index = list.length - 1; index >= 0; index -= 1) {
      const node = list[index];
      if (chunk >= chunks.length) {
        out.unshift(node);
      } else if (typeof node === 'string') {
        let text = node;
        const pieces: React.ReactNode[] = [];
        while (text.length > 0 && chunk < chunks.length) {
          const current = chunks[chunk]!;
          const take = Math.min(current.end - current.start - placed, text.length);
          pieces.unshift(
            <span key={`ink-${current.start}-${placed}`} className="ms-ink">
              {text.slice(text.length - take)}
            </span>,
          );
          text = text.slice(0, text.length - take);
          placed += take;
          if (placed >= current.end - current.start) {
            chunk += 1;
            placed = 0;
          }
        }
        if (text) pieces.unshift(text);
        out.unshift(...pieces);
      } else if (
        React.isValidElement<{ children?: React.ReactNode }>(node) &&
        typeof node.props.children === 'string'
      ) {
        out.unshift(React.cloneElement(node, undefined, ...walk([node.props.children])));
      } else {
        out.unshift(node);
      }
    }
    return out;
  };

  return walk(nodes);
}

function renderBlock(
  block: MarkdownBlock,
  index: number,
  ink: readonly InkChunk[] | null = null,
  variant: MarkdownVariant = 'default',
): React.ReactNode {
  const answer = variant === 'answer';
  const article = variant === 'article';
  const inline = (text: string) => (ink ? bleedInk(renderInline(text), ink) : renderInline(text));
  switch (block.type) {
    case 'heading': {
      const className = article ? undefined : cn(
        'font-sans font-display-strong tracking-normal text-tx-0',
        answer && 'text-md',
        !answer && block.level === 1 && 'text-lg',
        !answer && block.level === 2 && 'text-base',
        !answer && block.level >= 3 && 'text-sm',
      );
      const children = inline(block.text);
      if (block.level === 1) return <h1 key={index} className={className}>{children}</h1>;
      if (block.level === 2) return <h2 key={index} className={className}>{children}</h2>;
      if (block.level === 3) return <h3 key={index} className={className}>{children}</h3>;
      return <h4 key={index} className={className}>{children}</h4>;
    }
    case 'paragraph':
      return (
        <p
          key={index}
          className={cn('whitespace-pre-wrap break-words', !article && 'text-tx-1')}
        >
          {inline(block.text)}
        </p>
      );
    case 'list': {
      const ListTag = block.ordered ? 'ol' : 'ul';
      return (
        <ListTag
          key={index}
          className={article ? undefined : cn(
            'pl-5',
            answer ? 'text-tx-1' : 'space-y-1 text-tx-1',
            block.ordered ? 'list-decimal' : 'list-disc',
          )}
        >
          {block.items.map((item, itemIndex) => (
            <li key={`${index}-${itemIndex}`} className={article ? undefined : 'pl-0.5'}>
              {itemIndex === block.items.length - 1 ? inline(item) : renderInline(item)}
            </li>
          ))}
        </ListTag>
      );
    }
    case 'code':
      return (
        <div key={index} className="overflow-hidden rounded-md border border-bd-0 bg-bg-2">
          {block.lang && (
            <div className="border-b border-bd-0 px-3 py-1 font-mono text-xs uppercase text-tx-3">
              {block.lang}
            </div>
          )}
          <pre className="whitespace-pre-wrap break-words p-3 font-mono text-xs leading-relaxed text-tx-0 [overflow-wrap:anywhere]">
            <code>{ink ? bleedInk([block.code], ink) : block.code}</code>
          </pre>
        </div>
      );
    case 'quote':
      return (
        <blockquote key={index} className={article ? undefined : 'border-l-2 border-indigo/50 pl-3 text-tx-2'}>
          {inline(block.text)}
        </blockquote>
      );
    case 'table':
      return (
        <div key={index} className="overflow-x-auto rounded-md border border-bd-0">
          <table className="min-w-full border-collapse bg-bg-1 font-sans text-xs">
            <thead className="bg-[var(--table-head-surface)] text-tx-0">
              <tr>
                {block.headers.map((header, headerIndex) => (
                  <th key={`${index}-h-${headerIndex}`} className="border-b border-bd-0 px-2.5 py-1.5 text-left font-strong">
                    {renderInline(header)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {block.rows.map((row, rowIndex) => (
                <tr key={`${index}-r-${rowIndex}`} className="border-t border-bd-0">
                  {block.headers.map((_, cellIndex) => (
                    <td key={`${index}-c-${rowIndex}-${cellIndex}`} className="px-2.5 py-1.5 text-tx-1">
                      {renderInline(row[cellIndex] ?? '')}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      );
  }
}

function renderInline(text: string): React.ReactNode[] {
  const nodes: React.ReactNode[] = [];
  const tokenRe = /(\*\*([^*]+)\*\*|`([^`]+)`|\[([^\]]+)\]\(([^)\s]+)\))/g;
  let last = 0;
  let match: RegExpExecArray | null;

  while ((match = tokenRe.exec(text)) !== null) {
    if (match.index > last) nodes.push(text.slice(last, match.index));

    if (match[2]) {
      nodes.push(<strong key={match.index} className="font-display-strong text-tx-0">{match[2]}</strong>);
    } else if (match[3]) {
      nodes.push(
        <code key={match.index} className="rounded bg-bg-3 px-1 py-0.5 font-mono text-[0.92em] text-tx-0">
          {match[3]}
        </code>,
      );
    } else if (match[4] && match[5]) {
      nodes.push(renderLink(match[4], match[5], match.index));
    }

    last = match.index + match[0].length;
  }

  if (last < text.length) nodes.push(text.slice(last));
  return nodes;
}

function renderLink(label: string, href: string, key: React.Key): React.ReactNode {
  if (href.startsWith('/')) {
    return <Link key={key} to={href} className="text-indigo hover:underline">{label}</Link>;
  }
  if (/^https?:\/\//i.test(href)) {
    return (
      <a key={key} href={href} target="_blank" rel="noreferrer" className="text-indigo hover:underline">
        {label}
      </a>
    );
  }
  return `${label} (${href})`;
}

function isTableStart(lines: string[], index: number): boolean {
  const current = lines[index] ?? '';
  const next = lines[index + 1] ?? '';
  return isTableRow(current) && isTableDivider(next);
}

function isTableRow(line: string): boolean {
  return line.includes('|') && splitTableRow(line).length >= 2;
}

function isTableDivider(line: string): boolean {
  const cells = splitTableRow(line);
  return cells.length >= 2 && cells.every((cell) => /^:?-{3,}:?$/.test(cell));
}

function splitTableRow(line: string): string[] {
  return line
    .trim()
    .replace(/^\|/, '')
    .replace(/\|$/, '')
    .split('|')
    .map((cell) => cell.trim());
}
