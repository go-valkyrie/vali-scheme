// Checks a review summary against SKILL.md's Review format, reading it as
// Gerrit shows it: with marked, the Markdown library Gerrit's web UI renders
// review messages with, set up as Gerrit sets it up (GitHub-flavoured, a line
// break at every newline, no autolinks and no inline HTML). The rules are
// about the token tree marked builds, not about how a line is spelled, so
// whitespace, invisible characters, other emphasis markers, fences, quotes
// and lists can't hide a section or a verdict, or make one up.
//
//   node shape.mjs ANSWER.json
//
// Prints why the summary doesn't follow the format, or nothing when it does.
// review.sh check runs it; vendor/marked/README.md says where marked is from.
import { readFileSync } from 'node:fs';
import { Marked } from './vendor/marked/marked.esm.js';

const known = ['Blocking', 'Disagreements', 'Checked', 'Not blocking'];

const marked = new Marked({
  gfm: true,
  breaks: true,
  // As gr-formatted-text has it: no autolinks, and inline HTML is text.
  tokenizer: { url: () => undefined, autolink: () => undefined, tag: () => undefined },
});

// Text as a reader sees it: invisible format characters gone, any run of
// whitespace (a no-break space too) one space, and a minus sign a hyphen.
const tidy = (s) => s.replace(/\p{Cf}/gu, '').replace(/\s+/gu, ' ').replace(/\u2212/g, '-').trim();
const blank = (t) => t.type === 'space' || ((t.type === 'text' || t.type === 'escape') && tidy(t.text ?? t.raw) === '');
const emphasis = (t) => t.type === 'strong' || t.type === 'em';
const plain = (t) => (t.tokens ? t.tokens.map(plain).join('') : (t.text ?? t.raw ?? ''));

// Every token, nested ones included, outside code.
function* walk(tokens, nested = false) {
  for (const t of tokens ?? []) {
    if (t.type === 'code' || t.type === 'codespan') continue;
    yield [t, nested];
    const inner = nested || ['blockquote', 'list', 'list_item', 'table'].includes(t.type);
    yield* walk(t.tokens, inner);
    for (const item of t.items ?? []) yield* walk([item], true);
    for (const cell of t.header ?? []) yield* walk(cell.tokens, true);
    for (const row of t.rows ?? []) for (const cell of row) yield* walk(cell.tokens, true);
  }
}

// A block's inline tokens, as the lines Gerrit renders them on; `seen`
// leaves out what shows as nothing (whitespace, invisible characters).
const seen = (line) => line.filter((t) => !blank(t));
function lines(tokens) {
  const out = [[]];
  for (const t of tokens ?? []) {
    if (t.type === 'br') { out.push([]); continue; }
    if (t.type === 'text' && !t.tokens && t.text.includes('\n')) {
      t.text.split('\n').forEach((part, i) => {
        if (i > 0) out.push([]);
        out.at(-1).push({ ...t, raw: part, text: part });
      });
      continue;
    }
    out.at(-1).push(t);
  }
  return out;
}

// A line that is emphasis alone (bold, italic or both) names a section.
const sectionName = (line) => {
  const v = seen(line);
  return v.length === 1 && emphasis(v[0]) ? tidy(plain(v[0])) : null;
};
// Emphasis that reads as a Code-Review verdict, however it is spelled.
const verdictLike = (t) => emphasis(t) && /^code[\s-]*review\b/i.test(tidy(plain(t)));

function shape(summary, vote) {
  const tree = marked.lexer(summary);
  const verdicts = [];
  for (const [t, nested] of walk(tree)) {
    if (t.type === 'heading') {
      return `it has a Markdown heading, "${tidy(t.text)}"; sections are bold lines, such as **Checked**`;
    }
    if (verdictLike(t)) verdicts.push({ t, nested });
    // A section name inside a quote, a list or a table.
    const inside = t.type === 'table'
      ? [...t.header, ...t.rows.flat()].map((cell) => cell.tokens)
      : nested && (t.type === 'paragraph' || t.type === 'text') && t.tokens ? lines(t.tokens) : [];
    for (const line of inside) {
      const name = sectionName(line);
      if (name !== null && known.includes(name)) {
        return `**${name}** is inside a quote, a list or a table; a section's name is a line of its own`;
      }
    }
  }
  if (verdicts.length !== 1) {
    return 'it needs exactly one verdict line, **Code-Review N:** ..., and nothing else that reads as one';
  }

  // The top level, in order: verdict and section lines, and lists.
  const events = [];
  for (const t of tree) {
    if (t.type === 'paragraph') {
      for (const line of lines(t.tokens)) {
        const v = seen(line);
        if (v.length === 0) continue;
        const name = sectionName(line);
        if (name !== null) { events.push({ kind: 'section', name }); continue; }
        // The verdict opens its line: nothing before it, not even a space.
        if (v[0] === verdicts[0].t) {
          events.push({ kind: 'verdict', line: line[0] === v[0] ? line : null });
          continue;
        }
        if (emphasis(v[0]) && known.includes(tidy(plain(v[0])))) {
          return `a section line holds only its name: put what follows **${tidy(plain(v[0]))}** on the lines below it`;
        }
        events.push({ kind: 'text' });
      }
    } else if (t.type === 'list') {
      events.push({ kind: 'list', items: t.items.filter((i) => tidy(plain(i)) !== '').length });
    } else if (t.type !== 'space') {
      events.push({ kind: 'other' });
    }
  }

  const verdict = events.find((e) => e.kind === 'verdict');
  const m = verdict?.line && verdict.line[0].raw.match(/^\*\*Code-Review (-1|\+1|0):\*\*$/);
  const rest = verdict?.line ? verdict.line.slice(1).map((t) => t.raw).join('') : '';
  if (!m || !/^ \S/.test(rest)) {
    return 'its verdict line must start a line of its own, as **Code-Review -1:**, **Code-Review +1:** or **Code-Review 0:**, then a sentence';
  }
  if (Number(m[1]) !== vote) return `its verdict line disagrees with the vote, ${vote}`;

  const sections = events.filter((e) => e.kind === 'section').map((e) => e.name);
  const unknown = sections.filter((s) => !known.includes(s));
  if (unknown.length > 0) {
    return `it has a section SKILL.md does not define: ${unknown.join(', ')}; only ${known.join(', ')} may appear`;
  }
  const at = sections.map((s) => known.indexOf(s));
  if (at.some((n, i) => i > 0 && n <= at[i - 1])) {
    return `its sections must appear once each, in this order: ${known.join(', ')}`;
  }
  if (events.findIndex((e) => e.kind === 'section') !== -1 &&
      events.findIndex((e) => e.kind === 'section') < events.indexOf(verdict)) {
    return 'the verdict line comes before every section';
  }
  if (sections.includes('Blocking') && vote !== -1) return 'it has a Blocking section without a -1';
  if (!sections.includes('Blocking') && vote === -1) return 'a -1 needs a Blocking section, listing what must change';
  // Checked, with its bullets: list items before the next section.
  const from = events.findIndex((e) => e.kind === 'section' && e.name === 'Checked');
  let bullets = 0;
  for (const e of from === -1 ? [] : events.slice(from + 1)) {
    if (e.kind === 'section') break;
    if (e.kind === 'list') bullets += e.items;
  }
  if (bullets < 1) {
    return from === -1
      ? 'it has no Checked section; every review says what it verified'
      : 'its Checked section has no bullets; list what you verified';
  }
  return '';
}

const answer = JSON.parse(readFileSync(process.argv[2], 'utf8'));
process.stdout.write(shape(answer.review, answer.codeReview));
