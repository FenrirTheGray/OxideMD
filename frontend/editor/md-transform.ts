// Pure, dependency-free Markdown line transforms shared by the editor's
// formatting actions. Deliberately free of CodeMirror imports so they can be
// unit-tested directly with `node --test` (see md-transform.test.ts), the same
// way the accelerator layer is.

import { formatTableBlock } from '../lib/md-table.ts';

// The marker of any list item (bullet, task, or ordered) at the start of a
// line, so a line can be re-tagged from one list type to another. All
// CommonMark bullets (`-`, `*`, `+`) and ordered delimiters (`1.`, `1)`) are
// recognized on input; generation always emits `-` and `1.`.
export const LIST_PREFIX_RE = /^(?:[-*+]\s\[[ xX]\]\s|[-*+]\s|\d+[.)]\s)/;

// The line toggles' own markers, matched after the indent (see splitIndent).
export const H1_EXACT = /^#\s/;
export const H2_EXACT = /^##\s/;
export const H3_EXACT = /^###\s/;
export const HEADING_RE = /^#{1,6}\s/;
export const TASK_EXACT = /^[-*+]\s\[[ xX]\]\s/;
// A bullet that isn't a task item; text starting with `[` (a link) is still a bullet.
export const BULLET_EXACT = /^[-*+]\s(?!\[[ xX]\]\s)/;
export const QUOTE_RE = /^>\s/;

const ORDERED_RE = /^(\d+)[.)]\s/;

// Split a line into [indent, rest]. The line toggles (headings, lists,
// quotes) match and insert markers against `rest`, so a nested list item or
// indented heading toggles in place instead of getting a second marker at
// column 0.
export function splitIndent(l: string): [string, string] {
  const ind = /^[ \t]*/.exec(l)![0];
  return [ind, l.slice(ind.length)];
}

// Expand a [s, e) selection to whole-line bounds for block ops. A non-empty
// selection ending at column 0 (triple-click and Shift+Down select through
// the newline) stops at the previous line — the line the caret merely
// touches is not part of the block.
export function blockLineSpan(v: string, s: number, e: number): { lineStart: number; lineEnd: number } {
  const lineStart = s === 0 ? 0 : v.lastIndexOf('\n', s - 1) + 1;
  const end = e > s && v[e - 1] === '\n' ? e - 1 : e;
  let lineEnd = v.indexOf('\n', end);
  if (lineEnd === -1) lineEnd = v.length;
  return { lineStart, lineEnd };
}

// ── Inline wrap/unwrap ────────────────────────────────────────────────────
// Blank-line separator (odd captures survive String.split for reassembly).
const CHUNK_SPLIT = /(\n[ \t]*\n(?:[ \t]*\n)*)/;

// Wrap `text` in open/close delimiters, one wrap per blank-line-separated
// chunk (CommonMark emphasis can't span blank lines), skipping each chunk's
// edge whitespace (a delimiter touching inner whitespace doesn't parse —
// `**word **` renders its asterisks literally). Whitespace-only text is
// returned unchanged.
export function wrapChunks(text: string, open: string, close: string = open): string {
  return text.split(CHUNK_SPLIT).map((seg, i) => {
    if (i % 2 === 1) return seg;
    const lead = /^\s*/.exec(seg)![0];
    const core = seg.trim();
    if (!core) return seg;
    return lead + open + core + close + seg.slice(lead.length + core.length);
  }).join('');
}

// True when `inner` (the slice inside an outer twin-delimiter pair
// `open`…`open`) contains a right-flanking run that closes the outer span
// early — meaning the outer edges belong to two different spans (`*a* and
// *b*`, `***a*** and ***b***`, `**a** and **b**`, `~~a~~ and ~~b~~`).
// Tracks nested inner spans so legitimate nesting (`***text***`,
// `*a **b** c*`, `**a *b* c**`, `*2 * 3*`, `_foo_bar_`, `*a\*b*`) passes.
function hasUnmatchedTwinClose(inner: string, open: string): boolean {
  if (!inner.includes(open)) return false;
  if (!/^(.)\1*$/.test(open)) return true;

  const ch = open[0];
  const m = open.length;
  const isWord = (c: string | undefined) => !!c && /[\p{L}\p{N}]/u.test(c);
  const isWs = (c: string | undefined) => !c || /\s/.test(c);

  // For single `*`, `**` (even) is bold and `*` (odd) is italic, so track
  // both depths separately (`***a* and *b***` closes the outer italic at `a*`
  // even though a bold opener was active). Other twin delimiters (`**`, `_`,
  // `~~`) track a single nesting depth in units of `open.length`.
  let openEven = 0;
  let openOdd = 0;
  let depth = 0;

  let i = 0;
  while (i < inner.length) {
    if (inner[i] !== ch) { i++; continue; }
    let bs = 0;
    for (let k = i - 1; k >= 0 && inner[k] === '\\'; k--) bs++;
    if (bs % 2 === 1) { i++; continue; }

    let j = i;
    while (j < inner.length && inner[j] === ch) j++;
    let run = j - i;
    const before = inner[i - 1];
    const after = inner[j];
    i = j;

    let leftFlanking = !isWs(after);
    let rightFlanking = !isWs(before);
    // CommonMark forbids intraword `_` emphasis (`_foo_bar_` is one span).
    if (ch === '_' && isWord(before) && isWord(after)) {
      leftFlanking = false;
      rightFlanking = false;
    }
    if (!leftFlanking && !rightFlanking) continue;

    if (open === '*') {
      if (rightFlanking) {
        const closeBold = Math.min(openEven, Math.floor(run / 2));
        openEven -= closeBold;
        run -= closeBold * 2;
        const closeItalic = Math.min(openOdd, run);
        openOdd -= closeItalic;
        run -= closeItalic;
        if (run > 0) {
          if (!leftFlanking || run % 2 === 1) return true;
          // Intraword even run (e.g. `*foo**bar**baz*`) opens bold.
          openEven += run / 2;
        }
      } else {
        openEven += Math.floor(run / 2);
        openOdd += run % 2;
      }
    } else {
      const units = Math.floor(run / m);
      if (units === 0) continue;
      if (rightFlanking) {
        const closed = Math.min(depth, units);
        depth -= closed;
        if (units - closed > 0) return true;
      } else {
        depth += units;
      }
    }
  }
  return false;
}

// Inverse of wrapChunks: strip open/close from every chunk's core. Returns
// null when any content chunk isn't wrapped — the caller wraps instead.
// Three edge-lookalike guards:
//  • single `*`: a core whose star run is even is bold (`**text**`), not
//    italic — stripping one star would corrupt the bold marker;
//  • twin delimiters (`*`, `**`, `_`, `~~`): an unmatched closing run inside
//    the inner text means the chunk holds a second span (`*a* and *b*`,
//    `***a*** and ***b***`) — unwrapping the edges would corrupt both;
//  • asymmetric delimiters: `<u>a</u> x <u>b</u>` has matching edges but a
//    closer precedes any opener in the inner text — the edges belong to
//    two different spans.
export function unwrapChunks(text: string, open: string, close: string = open): string | null {
  let sawContent = false;
  const parts = text.split(CHUNK_SPLIT).map((seg, i) => {
    if (i % 2 === 1) return seg;
    const lead = /^\s*/.exec(seg)![0];
    const core = seg.trim();
    if (!core) return seg;
    sawContent = true;
    if (core.length < open.length + close.length
        || !core.startsWith(open) || !core.endsWith(close)) return null;
    if (open === '*'
        && (/^\*+/.exec(core)![0].length % 2 === 0
          || /\*+$/.exec(core)![0].length % 2 === 0)) return null;
    const inner = core.slice(open.length, core.length - close.length);
    if (open === close) {
      if (hasUnmatchedTwinClose(inner, open)) return null;
    } else {
      const iClose = inner.indexOf(close);
      const iOpen = inner.indexOf(open);
      if (iClose !== -1 && (iOpen === -1 || iClose < iOpen)) return null;
    }
    return lead + inner + seg.slice(lead.length + core.length);
  });
  if (!sawContent || parts.some(p => p === null)) return null;
  return parts.join('');
}

// Minimal single-splice diff between two versions of a buffer: shared prefix
// and suffix are kept, only the differing middle is replaced. Used to swap
// the editor buffer (format-on-save, discard) without a whole-document
// replacement — CM6 then maps the selection through the small change, so the
// caret and scroll survive. Returns null when the strings are equal.
export function diffSplice(
  oldStr: string, newStr: string,
): { from: number; to: number; insert: string } | null {
  if (oldStr === newStr) return null;
  let from = 0;
  const max = Math.min(oldStr.length, newStr.length);
  while (from < max && oldStr.charCodeAt(from) === newStr.charCodeAt(from)) from++;
  let endOld = oldStr.length, endNew = newStr.length;
  while (endOld > from && endNew > from
      && oldStr.charCodeAt(endOld - 1) === newStr.charCodeAt(endNew - 1)) {
    endOld--; endNew--;
  }
  return { from, to: endOld, insert: newStr.slice(from, endNew) };
}

// Toggle a line marker (heading, bullet, task, quote) over a block of lines:
// strip it when every content line already has it (`exactRe`), else put
// `prefix` on every content line, replacing any marker of the same family.
// Markers go after the indent so nested items toggle in place. Blank lines
// are separators and stay blank, as in toggleOrderedBlock, unless
// `markBlank`: a quote marks them so its paragraphs stay one quote. An
// all-blank block (caret on an empty line) gets the marker so typing
// continues after it.
export function togglePrefixBlock(block: string, prefix: string, exactRe: RegExp, familyRe: RegExp = exactRe, markBlank = false): string {
  const lines = block.split('\n');
  const content = markBlank ? lines : lines.filter(l => l.trim() !== '');
  if (content.length === 0) return prefix + block.replace(/^[ \t]*/, '');
  const allExact = content.every(l => exactRe.test(splitIndent(l)[1]));
  return lines.map(l => {
    if (!markBlank && l.trim() === '') return l;
    const [ind, rest] = splitIndent(l);
    return allExact ? ind + rest.replace(exactRe, '') : ind + prefix + rest.replace(familyRe, '');
  }).join('\n');
}

// Toggle an ordered list over a block of lines.
//
// Markdown ordered lists render like an HTML <ol>: only the first item's
// number sets the start, every later number is ignored and the renderer
// auto-increments (CommonMark §5.3, and every major renderer — GitHub,
// GitLab, VS Code, Obsidian, Pandoc). The source digits are therefore
// cosmetic: we emit a readable 1./2./3.… sequence but never need to rewrite
// them as the document is edited.
//
// Blank lines inside a multi-line selection are list separators and are left
// untouched — numbering them is what turned selections of files like
// CHANGELOG.md into a mess. The counter only advances on real content lines,
// so the numbering has no gaps. When the block has no content at all (caret on
// an empty line) we start a fresh list with `1. `.
//
// Nesting is kept: each indent level counts on its own, and a nested line is
// re-indented to its parent's new content column — `1. ` is wider than `- `,
// and a child left at the bullet's two spaces would fall out of the list.
export function toggleOrderedBlock(block: string): string {
  const lines = block.length === 0 ? [''] : block.split('\n');
  const contentLines = lines.filter(l => l.trim() !== '');

  if (contentLines.length === 0) return `1. ${block}`;

  const allNumbered = contentLines.every(l => ORDERED_RE.test(splitIndent(l)[1]));
  if (allNumbered) {
    return lines.map(l => {
      if (l.trim() === '') return l;
      const [ind, rest] = splitIndent(l);
      return ind + rest.replace(ORDERED_RE, '');
    }).join('\n');
  }

  // Open levels, outermost first: source indent width, emitted indent, count.
  // shortcut: a tab counts as one column of indent, fine for space-indented lists.
  const levels: { src: number, ind: string, n: number }[] = [];
  return lines.map(l => {
    if (l.trim() === '') return l;
    const [ind, rest] = splitIndent(l);
    while (levels.length && levels[levels.length - 1].src > ind.length) levels.pop();
    let top = levels[levels.length - 1];
    if (!top || top.src < ind.length) {
      const childInd = top ? top.ind + ' '.repeat(`${top.n}. `.length) : ind;
      top = { src: ind.length, ind: childInd, n: 0 };
      levels.push(top);
    }
    top.n += 1;
    return `${top.ind}${top.n}. ${rest.replace(LIST_PREFIX_RE, '')}`;
  }).join('\n');
}

// Build the text to insert for a thematic break (`---`) at a cursor whose
// preceding document text is `before`.
//
// A line of dashes sitting directly under a non-blank line is parsed as a
// setext heading underline — it turns that line into an <h2> instead of
// drawing a rule (CommonMark "Setext headings": the setext interpretation
// takes precedence, and a blank line is needed to separate a paragraph from a
// following line of dashes). So we guarantee a blank line precedes the rule by
// topping the trailing newlines up to two (none needed at the start of the
// document).
export function buildHrInsert(before: string): string {
  return blankLineBefore(before) + '---\n';
}

// Newlines that top `before`'s trailing ones up to a blank line (none at the
// start of the document), so an inserted block starts on its own paragraph.
function blankLineBefore(before: string): string {
  if (before.length === 0) return '';
  const trailing = /\n*$/.exec(before)?.[0].length ?? 0;
  return '\n'.repeat(Math.max(0, 2 - trailing));
}

// A GFM table with one column per entry of `headers` (a blank entry becomes
// the placeholder `Header N`), a delimiter row and `rows` empty body rows, to
// insert between `before` and `after`. Pre-aligned by the same formatter the
// live realign uses so it lands verbatim. Blank lines go on both sides: one
// is needed before so the header isn't read as part of a paragraph, and one
// after because a non-blank line directly under a table is taken as another
// row (GFM tables end at a blank line). `header` and `body` are the offsets
// in `text` of the first header cell's text and the first body cell.
export function buildTableInsert(before: string, after: string, headers: string[], rows: number): { text: string, header: number, body: number } {
  // An unescaped `|` in a header would split it into two columns.
  const cells = headers.map((h, i) => h.trim().replace(/(?<!\\)\|/g, '\\|') || `Header ${i + 1}`);
  const lines = formatTableBlock([
    `| ${cells.join(' | ')} |`,
    '|' + ' --- |'.repeat(cells.length),
    ...Array<string>(rows).fill('|' + ' |'.repeat(cells.length)),
  ]);
  const lead = blankLineBefore(before);
  const leading = /^\n*/.exec(after)![0].length;
  const tail = after.length === 0 ? '\n' : '\n'.repeat(Math.max(0, 2 - leading));
  // Each row opens with `| `, so a cell's text starts two columns in.
  const header = lead.length + 2;
  const body = header + lines[0].length + 1 + lines[1].length + 1;
  return { text: lead + lines.join('\n') + tail, header, body };
}

// `[text](url)`, or `![alt](url)` with `image`. Unescaped brackets in the
// text, and a trailing unescaped backslash (it would escape the closing `]`),
// get a backslash so they can't end or break the label. A character is
// unescaped when an even number of backslashes precedes it. A destination with
// whitespace or parentheses is wrapped in `<…>`, the CommonMark form that
// allows them (a bare space would end the URL); `<`/`>` can't appear inside
// that form, so they're percent-encoded.
export function buildLink(text: string, url: string, image = false): string {
  const label = text.replace(/(?<=(?:^|[^\\])(?:\\\\)*)(?:[[\]]|\\$)/g, '\\$&');
  const dest = url.replace(/</g, '%3C').replace(/>/g, '%3E');
  return `${image ? '!' : ''}[${label}](${/[\s()]/.test(dest) ? `<${dest}>` : dest})`;
}

// A fenced code block around `sel` (empty for a new block) tagged with
// `lang`, to replace the selection that follows `before`. The info string
// keeps only the first word with backticks dropped: a backtick there would
// stop the line being a fence. `caret` (offset in `text`) is the empty body
// line for a new block, null when wrapping a selection.
export function buildCodeBlockInsert(before: string, sel: string, lang: string): { text: string, caret: number | null } {
  const info = lang.trim().split(/\s+/)[0].replace(/`/g, '');
  const pre = before === '' || before.endsWith('\n') ? '' : '\n';
  const fence = codeFence(sel);  // ≥3 backticks, longer than any run inside
  // Whole selected lines already end in a newline; don't add a blank body line.
  const body = sel.endsWith('\n') ? sel : `${sel}\n`;
  const text = `${pre}${fence}${info}\n${body}${fence}\n`;
  return { text, caret: sel ? null : pre.length + fence.length + info.length + 1 };
}

const longestBacktickRun = (s: string): number =>
  (s.match(/`+/g) ?? [] as string[]).reduce((n, r) => Math.max(n, r.length), 0);

// Choose the delimiter for an inline code span around `content`. A code span's
// fence must be longer than the longest backtick run it contains, and content
// that touches a backtick at either edge needs a space of padding, otherwise
// the fence can't be told apart from the content (CommonMark code spans).
export function codeSpan(content: string): { fence: string; pad: string } {
  return {
    fence: '`'.repeat(longestBacktickRun(content) + 1),
    pad: content.startsWith('`') || content.endsWith('`') ? ' ' : '',
  };
}

// The reverse of the padding `codeSpan` adds: a code span that both begins and
// ends with a space (and isn't all spaces) has one space stripped from each
// side by the renderer, so we strip it back off when unwrapping.
export function unpadCode(s: string): string {
  return s.length >= 2 && s.startsWith(' ') && s.endsWith(' ') && s.trim() !== ''
    ? s.slice(1, -1)
    : s;
}

// Strip an inline code span back to its content — the inverse of wrapping with
// `codeSpan`. Returns null when `s` isn't a single fenced code span: a run of
// the fence's length inside would close the span early (`a` and `b` is two).
export function stripCodeSpan(s: string): string | null {
  const m = /^(`+)([\s\S]+?)\1$/.exec(s);
  if (!m || m[2].startsWith('`') || m[2].endsWith('`') || (m[2].match(/`+/g) ?? []).some(r => r.length === m[1].length)) return null;
  return unpadCode(m[2]);
}

// Length of a line's block marker — indent, then any `>` quote markers, then
// a list, task or heading marker — or 0 when it has no quote, list or heading
// marker. Inline formats over several such lines wrap each line's text after
// its marker, since emphasis can't span two list items or headings.
export function blockMarkerLength(line: string): number {
  const m = /^[ \t]*((?:>[ \t]?)*)[ \t]*([-*+][ \t]+(?:\[[ xX]\][ \t]+)?|\d+[.)][ \t]+|#{1,6}[ \t]+)?/.exec(line)!;
  return m[1] || m[2] ? m[0].length : 0;
}

// The fence for a fenced code block: at least three backticks, and longer than
// the longest backtick run in the body so a line inside the block can't close
// it early (CommonMark fenced code blocks).
export function codeFence(body: string): string {
  return '`'.repeat(Math.max(3, longestBacktickRun(body) + 1));
}
