// Invariant test for writes to the .md file. A seeded random sequence of actions drives the app (typing,
// Backspace, Delete, selections, F5, Esc, tabs, the find field, direct edits on and off) over small Markdown files
// (list items, wrapped paragraphs, LF and CRLF endings, en dashes, ellipses, an emoji). After each window of
// actions it compares every file with its text before, and checks one invariant:
//
//   The file changes only after an edit key (a printable key, Backspace, Delete) pressed in edit mode (direct edits
//   on, not presenting, the caret or a selection in the rendered text, focus in the article), on the tab shown at
//   that key press, and only by the characters typed, or the one character (or the selection) deleted at the caret.
//
// A violation prints its kind, the seed and the action list. Kinds:
//   wrong-tab          a file changed that no edit key was pressed on, or it holds keys that were pressed on another tab
//   half-smart         a delete removed part of a `--`, `---` or `...` run, so it renders as another character
//   half-surrogate     the file holds half of a surrogate pair after the write
//   crlf-break         a CRLF file holds a lone CR or a lone LF after the write
//   presentation-write the file changed after a key pressed while presenting
//   presentation-write-selection  ... after Delete, Backspace or a key over a text selected while presenting
//   edits-off-write    ... after a key pressed with direct edits off
//   field-write        ... after a key pressed outside the article (the find field, no caret in the text)
//   wrong-place        the file changed by something other than the typed or deleted characters at the caret
//   too-much           several edit keys in one window changed the file by more than they can account for
//   untargeted-write   the file changed with no edit key pressed at all
//   page-error         the page threw an uncaught error (session.errors, which session.close() only tallies)
// A kind with (attempt) means an edit_markdown call was made that way and the file did not change.
//
// Reach counters (printed in the summary; they do not decide anything): how often a run got to the state each kind needs,
// so that "not found" can be told from "never tried".
//   crlfDeleteAtBreak   Delete allowed, in a CRLF file, with the caret directly before a soft line break
//   deleteSmart         Backspace or Delete allowed next to a rendered – — or …
//   deleteSurrogate     Backspace or Delete allowed next to a rendered emoji
//   queuedThenSwitch    two or more allowed keys on one file with an edit delay on, and the window ended on another tab with equal text
//
// Run:  node tests/browser/invariants.mjs                    8 seeds of 40 actions, plus seed 29 (below)
//       INVARIANT_SEED=7 node ...                            one seed, to replay a violation
//       INVARIANT_SEEDS=60 INVARIANT_ACTIONS=60 INVARIANT_KEEP_GOING=1 node ...   search; print the first hit per kind
//       INVARIANT_AIM=1 node ...                             the aimed generator (see below); INVARIANT_DEBUG=1 prints each edit key
//       INVARIANT_INJECT=page-error node ...                 inject an uncaught page error on the first write; expect exit 1, VIOLATION page-error
//       INVARIANT_INJECT=whitespace node ...                 inject an extra space on a single-key write; expect exit 1, VIOLATION wrong-place
// Exit code 1 when any violation was found.
import { start } from './harness.mjs';

const SEEDS = Number(process.env.INVARIANT_SEEDS || 8);
const ACTIONS = Number(process.env.INVARIANT_ACTIONS || 40);
const FIRST = Number(process.env.INVARIANT_SEED || 1);
const ONLY_ONE = process.env.INVARIANT_SEED !== undefined && process.env.INVARIANT_SEEDS === undefined;
const KEEP_GOING = process.env.INVARIANT_KEEP_GOING === '1';
// The default run adds seed 29: it found presentation-write-selection (Delete over a selection while
// presenting) on the pre-fix code, so the default run fails without that guard and passes with it.
const SEED_LIST = ONLY_ONE ? [FIRST] : Array.from({ length: SEEDS }, (_, i) => FIRST + i);
if (!ONLY_ONE && process.env.INVARIANT_SEED === undefined && process.env.INVARIANT_SEEDS === undefined) SEED_LIST.push(29);
// INVARIANT_AIM=1: a second generator that aims at the states the first one reached too rarely (see the reach counters):
// a caret before a soft line break, next to a smart character or an emoji; all tabs open at the start; more tab switches,
// edit delays and bursts. It adds states to try; it changes no check.
const AIM = process.env.INVARIANT_AIM === '1';
// Fault injection, off by default: 'page-error' throws uncaught in the page on the first write;
// 'whitespace' adds a space inside a word gap on a write armed for a single-key window (see installProbe, press).
const INJECT = process.env.INVARIANT_INJECT || '';
const began = Date.now();

// ── A seeded generator (mulberry32) ─────────────────────────────────────────
function rng(seed) {
  let a = seed >>> 0;
  const next = () => {
    a = (a + 0x6D2B79F5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  next.int = (n) => Math.floor(next() * n);
  next.pick = (list) => list[next.int(list.length)];
  next.chance = (p) => next() < p;
  return next;
}

// ── The files ───────────────────────────────────────────────────────────────
const WORDS = ['alpha', 'bravo', 'cobalt', 'delta', 'ember', 'fjord', 'garnet', 'harbor', 'indigo', 'jasper', 'kelp', 'lumen',
  'maple', 'nickel', 'onyx', 'pearl', 'quartz', 'raven', 'sable', 'tundra', 'umber', 'violet', 'willow', 'xenon'];
// Each appears at most once in a file, so the app does not refuse an edit as repeated text.
const SPECIAL = ['north--south', 'wait...', 'range–end', 'dash—ish', 'smile😀now', 'moon😀', 'long---pause', 'trail…', 'a--b'];

function makeFile(random, crlf) {
  const pool = [...SPECIAL, ...SPECIAL, ...WORDS, ...WORDS];
  const unique = [...new Set(pool)];
  for (let i = unique.length - 1; i > 0; i -= 1) {
    const j = random.int(i + 1);
    [unique[i], unique[j]] = [unique[j], unique[i]];
  }
  const words = (n) => unique.splice(0, n).join(' ');
  const blocks = [];
  for (let b = 0, count = 2 + random.int(3); b < count; b += 1) {
    // The first block is a paragraph: the harness waits for a <p> when it opens the file.
    const kind = b === 0 ? 'paragraph' : random.pick(['paragraph', 'paragraph', 'list', 'heading']);
    if (kind === 'heading') {
      blocks.push(`# ${words(2)}`);
    } else if (kind === 'paragraph') {
      blocks.push(Array.from({ length: 1 + random.int(3) }, () => words(3 + random.int(2))).join('\n'));
    } else {
      blocks.push(Array.from({ length: 2 + random.int(2) }, () => {
        const wrapped = random.chance(0.5);
        return `- ${words(2 + random.int(2))}${wrapped ? `\n  ${words(2)}` : ''}`;
      }).join('\n'));
    }
  }
  const text = `${blocks.join('\n\n')}\n`;
  return crlf ? text.replace(/\n/g, '\r\n') : text;
}

function makeFiles(random) {
  const first = makeFile(random, random.chance(0.35));
  // Equal text in two tabs is what lets a write meant for one pass the digest check of the other.
  const other = () => (random.chance(0.6) ? first : makeFile(random, first.includes('\r')));
  return { '/d/a.md': first, '/d/b.md': other(), '/d/c.md': other() };
}

// ── In the page: the renderer stands in for Rust's, and a probe for quiet ──
// Soft breaks are `\n` in the page's text, smart punctuation is rendered, each block and item has a line anchor.
function installProbe(inject) {
  window.readShown = () => document.querySelector('#tabs [aria-selected="true"]')?.getAttribute('title') ?? '/d/a.md';
  const smart = (s) => s.replace(/---/g, '—').replace(/--/g, '–').replace(/\.\.\./g, '…');
  const render = (raw) => {
    const lines = raw.split(/\r?\n/);
    const out = [];
    let block = null;
    const flush = () => {
      if (!block) return;
      // As the Markdown renderer: no leading spaces on a continuation line, no trailing spaces at the end of a line.
      const text = smart(block.lines.map((l, i) => (i ? l.replace(/^\s+/, '') : l).replace(/\s+$/, '')).join('\n'));
      const anchor = `<span class="src" data-line="${block.line}"></span>`;
      if (block.kind === 'li') out.push(`<ul><li>${anchor}${text}</li></ul>`);
      else if (block.kind === 'h') out.push(`<h1>${anchor}${text}</h1>`);
      else out.push(`<p>${anchor}${text}</p>`);
      block = null;
    };
    lines.forEach((line, i) => {
      if (!line.trim()) flush();
      else if (/^# /.test(line)) { flush(); block = { kind: 'h', line: i + 1, lines: [line.slice(2)] }; flush(); }
      else if (/^- /.test(line)) { flush(); block = { kind: 'li', line: i + 1, lines: [line.slice(2)] }; }
      else if (block) block.lines.push(line);
      else block = { kind: 'p', line: i + 1, lines: [line] };
    });
    flush();
    return out.join('\n');
  };
  window.__render = render;
  window.__renderedText = (raw) => new DOMParser().parseFromString(render(raw), 'text/html').body.textContent;
  window.__probe = { inflight: 0, last: performance.now(), edits: [], injected: false, armed: false };
  const real = window.__TAURI__.core.invoke;
  window.__TAURI__.core.invoke = async (cmd, args = {}) => {
    const probe = window.__probe;
    probe.inflight += 1;
    if (cmd === 'edit_markdown') probe.edits.push(args.path ?? '/d/a.md');
    try {
      const result = await real(cmd, args);
      if (cmd === 'edit_markdown' && !probe.injected && (inject === 'page-error' || (inject === 'whitespace' && probe.armed))) {
        probe.injected = true;
        const path = args.path ?? '/d/a.md';
        if (inject === 'page-error') {
          setTimeout(() => { throw new Error('injected page error'); }, 0);
        } else if (inject === 'whitespace' && typeof window.__files?.[path] === 'string') {
          const raw = window.__files[path];
          const gap = raw.match(/[A-Za-z0-9] [A-Za-z0-9]/);
          const at = gap ? gap.index + 1 : -1;
          if (at >= 0) window.__files[path] = raw.slice(0, at + 1) + ' ' + raw.slice(at + 1);
        }
      }
      if (cmd === 'read_markdown' && result && typeof result.raw === 'string') return { ...result, html: render(result.raw) };
      return result;
    } finally {
      probe.inflight -= 1;
      probe.last = performance.now();
    }
  };
}

// The state at an edit key: what decides whether a write is allowed, read from the page, not from the app's state.
function readContext() {
  const article = document.getElementById('markdown');
  const sel = getSelection();
  const tab = document.querySelector('#tabs [aria-selected="true"]');
  const inArticle = (node) => node && article.contains(node);
  const walk = document.createTreeWalker(article, NodeFilter.SHOW_TEXT);
  let total = 0;
  let anchor = -1;
  let focus = -1;
  while (walk.nextNode()) {
    if (walk.currentNode === sel.anchorNode) anchor = total + sel.anchorOffset;
    if (walk.currentNode === sel.focusNode) focus = total + sel.focusOffset;
    total += walk.currentNode.textContent.length;
  }
  const sameNode = sel.anchorNode === sel.focusNode && sel.anchorNode?.nodeType === 3;
  let direct = true;
  try { direct = localStorage.getItem('pdf-next.direct-edits') !== '0'; } catch { /* default */ }
  const node = sel.anchorNode;
  return {
    // With one file open there is no tab strip: the file is the one the window opened.
    path: tab ? tab.getAttribute('title') : '/d/a.md',
    presenting: document.body.classList.contains('presenting'),
    direct,
    focused: document.activeElement === article,
    selected: inArticle(sel.anchorNode) && inArticle(sel.focusNode) && sameNode && sel.rangeCount > 0,
    from: Math.min(anchor, focus),
    to: Math.max(anchor, focus),
    nodeText: sameNode ? node.textContent : '',
    nodeAt: sameNode ? Math.min(sel.anchorOffset, sel.focusOffset) : 0,
    nodeEnd: sameNode ? Math.max(sel.anchorOffset, sel.focusOffset) : 0,
    text: article.textContent,
  };
}

// ── The expected effect of an edit key, on the rendered text ───────────────
const isHigh = (c) => c >= 0xD800 && c <= 0xDBFF;
const isLow = (c) => c >= 0xDC00 && c <= 0xDFFF;

/// The rendered text after the key, from the state at the key press; null when no change is expected.
function expectedText(ctx, key) {
  const { text, from, to, nodeText, nodeAt, nodeEnd } = ctx;
  if (to > from) return text.slice(0, from) + (key.length === 1 && key !== 'Backspace' ? key : '') + text.slice(to);
  if (key.length === 1) return text.slice(0, from) + key + text.slice(from);
  if (key === 'Backspace') {
    if (nodeAt === 0) return null;
    const pair = nodeAt >= 2 && isLow(nodeText.charCodeAt(nodeAt - 1)) && isHigh(nodeText.charCodeAt(nodeAt - 2));
    return text.slice(0, from - (pair ? 2 : 1)) + text.slice(from);
  }
  if (nodeEnd >= nodeText.length) return null;
  const pair = isHigh(nodeText.charCodeAt(nodeEnd)) && isLow(nodeText.charCodeAt(nodeEnd + 1));
  return text.slice(0, from) + text.slice(from + (pair ? 2 : 1));
}

const collapse = (s) => s.replace(/\s+/g, ' ').trim();
/// Whitespace as the renderer shows it: no trailing spaces at the end of a line and no leading
/// spaces on a continuation line (see the render in installProbe). In the flat rendered text
/// every line after the first is read as a continuation line, so a leading space at a block
/// start is allowed too; internal whitespace (a doubled space, a tab, a space before a
/// punctuation mark) is kept exactly.
const renderedWhitespace = (s) => s.split('\n').map((line, i) => line.replace(/\s+$/, '').replace(i ? /^\s+/ : /^$/, '')).join('\n');
/// The expected text after the one space a selection delete also removes, tidying an adjacent
/// space so no double space or space before punctuation is left (deleteEdit in src/md-edit.mjs,
/// the app's documented normalization for Backspace/Delete over a selection).
function tidiedSelectionDelete(ctx) {
  const { text, from, to } = ctx;
  const before = text[from - 1];
  const after = text[to];
  if (before === ' ' && after && (after === ' ' || ',.;:!?)]}'.includes(after))) return text.slice(0, from - 1) + text.slice(to);
  if (after === ' ' && (from === 0 || before === '\n')) return text.slice(0, from) + text.slice(to + 1);
  return null;
}
const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/;
const LONE_BREAK = /(?<!\r)\n|\r(?!\n)/;

/// One contiguous replacement turning `before` into `after`.
function splice(before, after) {
  let p = 0;
  while (p < before.length && p < after.length && before[p] === after[p]) p += 1;
  let s = 0;
  while (s < before.length - p && s < after.length - p && before[before.length - 1 - s] === after[after.length - 1 - s]) s += 1;
  return { at: p, removed: before.slice(p, before.length - s), inserted: after.slice(p, after.length - s) };
}

/// True when the removed text is a strict part of a `--`, `---` or `...` run of `before`.
function partOfSmartRun(before, change) {
  for (const run of before.matchAll(/---|--|\.\.\./g)) {
    const [from, to] = [run.index, run.index + run[0].length];
    const [a, b] = [change.at, change.at + change.removed.length];
    if (change.removed.length > 0 && from <= a && b <= to && b - a < to - from) return true;
  }
  return false;
}

// ── The checks for one window ──────────────────────────────────────────────
const REASON = { presenting: 'presentation-write', direct: 'edits-off-write', focus: 'field-write' };

/// The kind for a change after keys that were not allowed to write. While presenting, a key at a caret and a key over a
/// selection are told apart: they are two paths in the app.
function refusedKind(refused, change = null) {
  // A pure removal while presenting can only come from a selection: a caret key there removes nothing of its own.
  const removal = change && change.inserted === '' ? refused.find((p) => p.ctx.to > p.ctx.from) : null;
  const first = removal ?? refused.find((p) => p.ctx.selected && p.ctx.to === p.ctx.from) ?? refused[0];
  if (first.reason === 'presenting' && first.ctx.to > first.ctx.from) return 'presentation-write-selection';
  return REASON[first.reason];
}

/// Whether an edit key at this state is allowed to write, and if not, why.
function authorised(ctx) {
  if (ctx.presenting) return 'presenting';
  if (!ctx.direct) return 'direct';
  if (!ctx.focused || !ctx.selected) return 'focus';
  return null;
}

/// True when a pure insertion holds characters beyond the keys typed on this file, and they are keys that were pressed
/// on another file (allowed to write there or not: a key pressed while a write runs is queued with no caret needed):
/// a write meant for another tab.
function crossedKeys(change, mine, presses, path) {
  if (change.removed !== '' || change.inserted.length < 2) return false;
  const left = [...change.inserted];
  for (const p of mine) {
    const at = p.key.length === 1 ? left.indexOf(p.key) : -1;
    if (at >= 0) left.splice(at, 1);
  }
  const foreign = presses.filter((p) => p.ctx.path !== path && p.key.length === 1).map((p) => p.key);
  return left.some((c) => foreign.includes(c));
}

/// The violations of one window. `presses` are the edit keys pressed in it, each with the state it was pressed in.
async function check(page, before, presses, calls) {
  const after = await page.evaluate(() => JSON.parse(JSON.stringify(window.__files)));
  const found = [];
  const allowed = presses.filter((p) => p.reason === null);
  const allowedPaths = new Set(allowed.map((p) => p.ctx.path));
  for (const path of Object.keys(after)) {
    if (after[path] === before[path]) continue;
    const mine = allowed.filter((p) => p.ctx.path === path);
    const refused = presses.filter((p) => p.reason !== null && p.ctx.path === path);
    const change = splice(before[path], after[path]);
    const where = { path, change };
    let kind = null;
    // A write that no allowed key asked for is named by the state the key was pressed in, before what the write did.
    if (mine.length === 0 && refused.length) kind = refusedKind(refused, change);
    else if (LONE_SURROGATE.test(after[path]) && !LONE_SURROGATE.test(before[path])) kind = 'half-surrogate';
    else if (!LONE_BREAK.test(before[path]) && LONE_BREAK.test(after[path]) && before[path].includes('\r')) kind = 'crlf-break';
    else if (mine.length === 0) kind = presses.length ? 'wrong-tab' : 'untargeted-write';
    else if (mine.length === 1) {
      const { key, ctx } = mine[0];
      const want = expectedText(ctx, key);
      const got = await page.evaluate((raw) => window.__renderedText(raw), after[path]);
      const tidied = want !== null && key.length > 1 && ctx.to > ctx.from ? tidiedSelectionDelete(ctx) : null;
      const whitespaceOff = want !== null && renderedWhitespace(got) !== renderedWhitespace(tidied ?? want);
      if (want === null || collapse(got) !== collapse(want) || whitespaceOff) {
        kind = refused.length ? refusedKind(refused, change) : crossedKeys(change, mine, presses, path) ? 'wrong-tab' : 'wrong-place';
        if (kind === 'wrong-place' && key.length > 1 && partOfSmartRun(before[path], change)) kind = 'half-smart';
      }
    } else {
      // Several keys change the file in several places; only the size of the whole change can be bounded.
      const typed = mine.filter((p) => p.key.length === 1).length;
      // A deleted character is up to 3 source characters (`---`), a selected one too.
      const room = mine.reduce((n, p) => n + 3 * Math.max(p.ctx.to - p.ctx.from, p.key.length === 1 ? 0 : 1), 0);
      const growth = after[path].length - before[path].length;
      if (growth > typed || -growth > room) kind = refused.length ? refusedKind(refused, change) : 'too-much';
      else if (crossedKeys(change, mine, presses, path)) kind = 'wrong-tab';
    }
    if (kind) found.push({ kind, ...where });
  }
  // A call that was made in a state that forbids it, or to a file no allowed key was pressed on, when no file changed.
  if (!found.length) {
    for (const path of calls) {
      if (!allowedPaths.has(path)) {
        const refused = presses.find((p) => p.reason !== null && p.ctx.path === path);
        found.push({ kind: `${refused ? refusedKind([refused]) : presses.length ? 'wrong-tab' : 'untargeted-write'} (attempt)`, path });
        break;
      }
    }
  }
  return { found, after };
}

// ── One seed ────────────────────────────────────────────────────────────────
const EDIT_KEYS = [...'abcdefghijklmnopqrstuvwxyz0123456789 ', 'Backspace', 'Delete'];
const ACTION_WEIGHTS = AIM
  ? [['click', 16], ['aimdel', 12], ['burstswitch', 12], ['arrow', 4], ['select', 6], ['key', 16], ['burst', 14], ['f5', 2], ['esc', 5], ['open', 1],
    ['switch', 14], ['find', 2], ['edits', 2], ['delay', 10]]
  : [['click', 20], ['arrow', 6], ['select', 8], ['key', 22], ['burst', 8], ['f5', 3], ['esc', 7], ['open', 3],
    ['switch', 8], ['find', 3], ['edits', 3], ['delay', 5]];

async function runSeed(seed) {
  const random = rng(seed);
  const files = makeFiles(random);
  const session = await start({ files, initial: '/d/a.md', prepare: (page) => page.addInitScript(installProbe, INJECT) });
  const { page } = session;
  page.on('dialog', (dialog) => void dialog.dismiss());
  const list = [];
  const hits = [];
  let before = await page.evaluate(() => JSON.parse(JSON.stringify(window.__files)));
  let presses = [];
  let windowStart = 0;
  let errorsSeen = 0;
  let whitespaceInjected = false;
  let closeAfterAction = false;
  const drainPageErrors = (actions) => {
    const drained = [];
    while (session.errors.length > errorsSeen) {
      drained.push({ kind: 'page-error', error: session.errors[errorsSeen], seed, actions, list: list.slice(), window: list.slice(windowStart) });
      errorsSeen += 1;
    }
    return drained;
  };
  // How much the run exercised: edit keys pressed, those allowed to write, and files that really changed.
  const stats = { keys: 0, allowed: 0, changed: 0, presenting: 0, crlfDeleteAtBreak: 0, deleteSmart: 0, deleteSurrogate: 0, queuedThenSwitch: 0 };
  let delay = 0;
  const idle = async () => {
    for (let waited = 0; waited < 4000; waited += 40) {
      const quiet = await page.evaluate(() => window.__probe.inflight === 0 && performance.now() - window.__probe.last > 160);
      if (quiet) return;
      await page.waitForTimeout(40);
    }
  };
  const press = async (key, single = false) => {
    const ctx = await page.evaluate(readContext);
    const reason = authorised(ctx);
    presses.push({ key, ctx, reason, delay });
    // Arm the whitespace fault only for a lone allowed key opening a window, and close that
    // window after the action: the strict whitespace check runs on exactly one allowed key
    // with no refused key in the window to rename a wrong-place change.
    if (INJECT === 'whitespace' && single && reason === null && presses.length === 1 && !whitespaceInjected) {
      await page.evaluate(() => { window.__probe.armed = true; });
      closeAfterAction = true;
    }
    if (reason === null && key.length > 1 && ctx.to === ctx.from) {
      const unit = key === 'Backspace' ? ctx.nodeText[ctx.nodeAt - 1] : ctx.nodeText[ctx.nodeEnd];
      if (unit && '–—…'.includes(unit)) stats.deleteSmart += 1;
      if (unit && (isHigh(unit.charCodeAt(0)) || isLow(unit.charCodeAt(0)))) stats.deleteSurrogate += 1;
      if (key === 'Delete' && unit === '\n' && files[ctx.path]?.includes('\r')) stats.crlfDeleteAtBreak += 1;
    }
    if (process.env.INVARIANT_DEBUG) console.log(`  key ${JSON.stringify(key)} path=${ctx.path} presenting=${ctx.presenting} direct=${ctx.direct} focused=${ctx.focused} selected=${ctx.selected} from=${ctx.from} to=${ctx.to} reason=${reason}`);
    stats.keys += 1;
    if (reason === null) stats.allowed += 1;
    if (ctx.presenting) stats.presenting += 1;
    await page.keyboard.press(key);
  };
  const clickSomewhere = async () => {
    const at = await page.evaluate(([a, b]) => {
      const article = document.getElementById('markdown');
      const nodes = [];
      const walk = document.createTreeWalker(article, NodeFilter.SHOW_TEXT);
      while (walk.nextNode()) if (walk.currentNode.textContent.trim()) nodes.push(walk.currentNode);
      if (!nodes.length) return null;
      const node = nodes[Math.floor(a * nodes.length)];
      const offset = Math.floor(b * node.textContent.length);
      const range = document.createRange();
      range.setStart(node, offset);
      range.setEnd(node, Math.min(offset + 1, node.textContent.length));
      const box = range.getBoundingClientRect();
      return box.width || box.height ? { x: box.left + 1, y: box.top + box.height / 2 } : null;
    }, [random(), random()]);
    if (at) await page.mouse.click(at.x, at.y);
    return Boolean(at);
  };
  // A caret put by script at a place worth trying: before a soft line break, or next to a smart character or an emoji.
  const aimCaret = async () => page.evaluate((pick) => {
    const article = document.getElementById('markdown');
    const spots = [];
    const walk = document.createTreeWalker(article, NodeFilter.SHOW_TEXT);
    while (walk.nextNode()) {
      const node = walk.currentNode;
      const text = node.textContent;
      for (let i = 0; i <= text.length; i += 1) {
        const near = `${text[i - 1] ?? ''}${text[i] ?? ''}`;
        const besideEmoji = text.slice(Math.max(0, i - 2), i + 2).includes('😀');
        if (text[i] === '\n' || /[–—…]/.test(near) || besideEmoji) spots.push([node, i]);
      }
    }
    if (!spots.length) return false;
    const [node, at] = spots[Math.floor(pick * spots.length)];
    article.focus({ preventScroll: true });
    getSelection().collapse(node, at);
    return true;
  }, random());
  const selectWord = async () => {
    await page.evaluate(([a, b]) => {
      const article = document.getElementById('markdown');
      const nodes = [];
      const walk = document.createTreeWalker(article, NodeFilter.SHOW_TEXT);
      while (walk.nextNode()) if (/\S/.test(walk.currentNode.textContent)) nodes.push(walk.currentNode);
      if (!nodes.length) return;
      const node = nodes[Math.floor(a * nodes.length)];
      const text = node.textContent;
      const words = [...text.matchAll(/\S+/gu)];
      const word = words[Math.floor(b * words.length)];
      article.focus({ preventScroll: true });
      getSelection().setBaseAndExtent(node, word.index, node, word.index + word[0].length);
    }, [random(), random()]);
  };

  const act = async (name) => {
    switch (name) {
      case 'click':
        if (AIM && random.chance(0.6)) { list.push('aimCaret'); await aimCaret(); } else { list.push('click'); await clickSomewhere(); }
        break;
      case 'aimdel': {
        // A caret at a place worth trying, then Backspace or Delete.
        const k = random.pick(['Backspace', 'Delete']);
        list.push(`aimCaret+key(${JSON.stringify(k)})`);
        await aimCaret();
        await press(k, true);
        break;
      }
      case 'burstswitch': {
        // Two or more keys with a write held in flight, then a switch to another tab before the write ends.
        const keys = Array.from({ length: 2 + random.int(2) }, () => random.pick(EDIT_KEYS.slice(0, 36)));
        const n = 1 + random.int(3);
        list.push(`editDelay(250)+burst(${JSON.stringify(keys)})+Control+${n}`);
        delay = 250;
        await page.evaluate(() => { window.__editDelay = 250; });
        for (const k of keys) { await press(k); await page.waitForTimeout(8); }
        await page.waitForTimeout(20);
        await page.keyboard.press(`Control+${n}`);
        break;
      }
      case 'arrow': { const k = random.pick(['ArrowLeft', 'ArrowRight']); list.push(k); await page.keyboard.press(k); break; }
      case 'select': list.push('select'); await selectWord(); break;
      case 'key': { const k = random.pick(EDIT_KEYS); list.push(`key(${JSON.stringify(k)})`); await press(k, true); break; }
      case 'burst': {
        const keys = Array.from({ length: 2 + random.int(2) }, () => random.pick(EDIT_KEYS));
        list.push(`burst(${JSON.stringify(keys)})`);
        for (const k of keys) { await press(k); await page.waitForTimeout(8); }
        break;
      }
      case 'f5': list.push('F5'); await page.keyboard.press('F5'); break;
      case 'esc': list.push('Escape'); await page.keyboard.press('Escape'); break;
      case 'open': { const f = random.pick(['/d/b.md', '/d/c.md']); list.push(`open(${f})`); await page.evaluate((p) => window.__emit('open-files', [p]), f); break; }
      case 'switch': { const n = 1 + random.int(3); list.push(`Control+${n}`); await page.keyboard.press(`Control+${n}`); break; }
      case 'find': {
        const k = random.pick(['a', 'e', 'o']);
        list.push(`find(${k})`);
        await page.keyboard.press('Control+f');
        await page.waitForTimeout(40);
        await press(k);
        if (random.chance(0.5)) await press(random.pick(['Backspace', 'Delete']));
        if (random.chance(0.7)) await page.keyboard.press('Escape');
        break;
      }
      case 'edits': { const on = random.chance(0.7); list.push(`directEdits(${on ? 'on' : 'off'})`); await page.evaluate((v) => localStorage.setItem('pdf-next.direct-edits', v), on ? '1' : '0'); break; }
      case 'delay': { const ms = random.pick([0, 250, 400]); list.push(`editDelay(${ms})`); delay = ms; await page.evaluate((v) => { window.__editDelay = v; }, ms); break; }
      default: break;
    }
  };
  const total = ACTION_WEIGHTS.reduce((n, [, w]) => n + w, 0);
  const choose = () => {
    let r = random.int(total);
    for (const [name, w] of ACTION_WEIGHTS) { if (r < w) return name; r -= w; }
    return 'click';
  };

  let ran = 0;
  if (AIM) {
    for (const f of ['/d/b.md', '/d/c.md']) {
      await page.evaluate((p) => window.__emit('open-files', [p]), f);
      await page.waitForTimeout(250);
    }
    await page.keyboard.press('Control+1');
    list.push('open(/d/b.md)', 'open(/d/c.md)', 'Control+1');
    await idle();
  }
  while (ran < ACTIONS) {
    // Start every window with a click so that most edit keys have a caret; the rest is random.
    const name = ran === 0 ? 'click' : choose();
    await act(name);
    ran += 1;
    await page.waitForTimeout(random.pick([10, 25, 60]));
    // Keys that leave a write in flight may be followed by more actions before the file is read.
    const pending = !closeAfterAction && presses.length > 0 && random.chance(0.45) && ran - windowStart < 4;
    if (pending && ran < ACTIONS) continue;
    await idle();
    const calls = await page.evaluate(() => window.__probe.edits.splice(0));
    const { found, after } = await check(page, before, presses, calls);
    const shownNow = await page.evaluate(() => window.readShown());
    for (const path of new Set(presses.filter((p) => p.reason === null).map((p) => p.ctx.path))) {
      const mine = presses.filter((p) => p.reason === null && p.ctx.path === path);
      if (mine.length >= 2 && mine.some((p) => p.delay > 0) && shownNow !== path && before[shownNow] === before[path]) stats.queuedThenSwitch += 1;
    }
    stats.changed += Object.keys(after).filter((path) => after[path] !== before[path]).length;
    for (const hit of found) hits.push({ ...hit, seed, actions: ran, list: list.slice(), window: list.slice(windowStart) });
    const pageErrors = drainPageErrors(ran);
    for (const hit of pageErrors) hits.push(hit);
    before = after;
    presses = [];
    windowStart = ran;
    if (INJECT === 'whitespace' && closeAfterAction) {
      if (!whitespaceInjected) whitespaceInjected = await page.evaluate(() => window.__probe.injected);
      await page.evaluate(() => { window.__probe.armed = false; });
      closeAfterAction = false;
    }
    if ((found.length || pageErrors.length) && !KEEP_GOING) break;
  }
  for (const hit of drainPageErrors(ran)) hits.push(hit);
  await session.close();
  return { hits, actions: ran, files, stats };
}

// ── Run ─────────────────────────────────────────────────────────────────────
const first = new Map();
let violations = 0;
let seeds = 0;
let actions = 0;
const reach = { crlfDeleteAtBreak: 0, deleteSmart: 0, deleteSurrogate: 0, queuedThenSwitch: 0 };
for (const seed of SEED_LIST) {
  const result = await runSeed(seed);
  seeds += 1;
  const before = actions;
  actions += result.actions;
  for (const name of Object.keys(reach)) reach[name] += result.stats[name];
  for (const hit of result.hits) {
    violations += 1;
    const secs = ((Date.now() - began) / 1000).toFixed(1);
    console.log(`VIOLATION ${hit.kind} seed=${hit.seed} actions=${hit.actions} after ${secs} s`);
    if (hit.error) console.log(`  error ${JSON.stringify(hit.error)}`);
    else console.log(`  file ${hit.path}${hit.change ? ` removed=${JSON.stringify(hit.change.removed)} inserted=${JSON.stringify(hit.change.inserted)}` : ''}`);
    console.log(`  window ${JSON.stringify(hit.window)}`);
    console.log(`  actions ${JSON.stringify(hit.list)}`);
    if (!first.has(hit.kind)) first.set(hit.kind, { seed: hit.seed, actionsInSeed: hit.actions, actionsTotal: before + hit.actions, seconds: secs });
  }
  if (!result.hits.length) console.log(`ok   seed ${seed}: ${result.actions} actions, no violation (edit keys ${result.stats.keys}, allowed ${result.stats.allowed}, while presenting ${result.stats.presenting}, files changed ${result.stats.changed})`);
  if (result.hits.length && !KEEP_GOING) break;
}
console.log(`summary: ${seeds} seeds, ${actions} actions, ${violations} violations, ${((Date.now() - began) / 1000).toFixed(1)} s`);
console.log(`reach: ${JSON.stringify(reach)}`);
for (const [kind, hit] of first) console.log(`first ${kind}: ${JSON.stringify(hit)}`);
process.exit(violations ? 1 : 0);
