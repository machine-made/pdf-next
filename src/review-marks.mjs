/// Text offsets and review decoration shared by the live viewer and its panes.
import { mapCollapsedIndex } from './review-sync.mjs';
import {
  findNormalizedSpan,
  resolveMarkdownReview,
  resolveReviewAnchor,
  reviewAction,
  reviewColor,
  reviewLabel,
  reviewStatus,
} from './review-label.mjs';

/// Replace each element matching `selector` under `root` by its children,
/// then join the text that is left, once per parent.
export function unwrapMarks(root, selector) {
  const parents = new Set();
  for (const mark of root.querySelectorAll(selector)) {
    const parent = mark.parentNode;
    if (!parent) {
      continue;
    }
    while (mark.firstChild) {
      parent.insertBefore(mark.firstChild, mark);
    }
    mark.remove();
    parents.add(parent);
  }
  for (const parent of parents) {
    parent.normalize();
  }
}

export function unwrapReviewMarks(root, pdf = false) {
  for (const node of root.querySelectorAll('.review-no, .review-nos')) node.remove();
  unwrapMarks(root, pdf ? 'review-q' : 'mark.review');
  if (pdf) return;
  for (const host of root.querySelectorAll('.review-block')) {
    host.classList.remove('review-block');
    delete host.dataset.reviewId;
    delete host.dataset.reviewTint;
    delete host.dataset.reviewAction;
  }
}

const BLOCK_ELEMENTS = 'p,li,h1,h2,h3,h4,h5,h6,td,th,tr,table,ul,ol,dt,dd,blockquote,pre,div,hr,figcaption,summary';

/// The text of `root` in reading order, lower-cased and with runs of white
/// space as one space, plus where each text node sits in it. Badges are not
/// part of the text. Separate PDF.js text items and Markdown blocks, keeping
/// one word intact when find or review marks split its nodes.
export function collectTextParts(root, inline = false) {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  const parts = [];
  let joined = '';
  let node;
  let owner = null;
  let badge = false;
  let block = null;
  let lastBlock = null;
  let spaced = false;
  // `joined.endsWith` would flatten a string of megabytes at every node.
  let endsSpace = false;
  while ((node = walker.nextNode())) {
    const parent = node.parentElement;
    if (parent !== owner) {
      owner = parent;
      badge = parent?.closest('.review-nos');
      block = inline ? parent?.closest(BLOCK_ELEMENTS) : (parent?.closest('span[role="presentation"]') ?? parent);
    }
    if (badge) {
      continue;
    }
    const piece = node.textContent.replace(/\s+/g, ' ').toLowerCase();
    if (!piece.trim()) {
      spaced = true;
      continue;
    }
    if (joined && !endsSpace && !piece.startsWith(' ') && (spaced || block !== lastBlock)) {
      joined += ' ';
      endsSpace = true;
    }
    spaced = false;
    lastBlock = block;
    const used = piece.startsWith(' ') && endsSpace ? piece.trimStart() : piece;
    const start = joined.length;
    joined += used;
    endsSpace = used.endsWith(' ');
    parts.push({
      node,
      start,
      end: joined.length,
      drop: piece.length - used.length,
    });
  }
  return { joined, parts };
}

function offsetsInPart(part, idx, end) {
  const localStart = Math.max(0, idx - part.start) + (part.drop || 0);
  const localEnd = Math.min(part.end, end) - part.start + (part.drop || 0);
  const from = mapCollapsedIndex(part.node.textContent, localStart);
  const to = mapCollapsedIndex(part.node.textContent, localEnd);
  return [from, Math.max(from, to)];
}

/// Wrap the text nodes under `found` in elements from `makeWrap`, splitting
/// the first and last node at the span's edges. Returns the first element.
/// Wrapping later spans first keeps the offsets of earlier ones valid.
export function wrapSpanParts(root, parts, found, makeWrap) {
  let first = null;
  // `parts` is in reading order: find the first one that ends after the span
  // starts, and stop at the first that starts after it ends.
  let low = 0;
  for (let high = parts.length; low < high;) {
    const middle = (low + high) >> 1;
    if (parts[middle].end > found.start) {
      high = middle;
    } else {
      low = middle + 1;
    }
  }
  for (let at = low; at < parts.length && parts[at].start < found.end; at += 1) {
    const part = parts[at];
    const node = part.node;
    if (!node.parentNode || !root.contains(node)) {
      continue;
    }
    const [from, to] = offsetsInPart(part, found.start, found.end);
    if (to <= from) {
      continue;
    }
    const textLen = node.textContent.length;
    const endAt = Math.min(Math.max(to, from), textLen);
    const startAt = Math.min(from, endAt);
    if (endAt < textLen) {
      node.splitText(endAt);
    }
    const mid = startAt > 0 ? node.splitText(startAt) : node;
    const wrap = makeWrap();
    mid.parentNode.insertBefore(wrap, mid);
    wrap.appendChild(mid);
    if (!first) {
      first = wrap;
    }
  }
  return first;
}

/// The article's own block, as opposed to the article or one of its page boxes.
export function isBlockOwner(article, element) {
  return Boolean(element) && element !== article && !element.classList.contains('md-page');
}

export function placeMarkdownBadge(host, review) {
  let pack = host.querySelector(':scope > .review-nos');
  if (!pack) {
    pack = document.createElement('span');
    pack.className = 'review-nos';
    host.append(pack);
  }
  pack.append(makeReviewBadge(review));
}

function wrapQuoteIn(root, review) {
  const { joined, parts } = collectTextParts(root, true);
  const span = findNormalizedSpan(joined, review.quote);
  return span && wrapSpanParts(root, parts, span, () => markdownReviewMark(review));
}

/// A review saved without context: look for its quote in the blocks of its
/// line range, or tint those blocks. Returns the block that takes the badge.
export function paintMarkdownByLines(article, review) {
  const start = review.at.line;
  const end = review.at.end || start;
  const hosts = [];
  for (const anchor of article.querySelectorAll('[data-line]')) {
    const line = Number(anchor.dataset.line);
    if (line < start || line > end) {
      continue;
    }
    hosts.push(isBlockOwner(article, anchor.parentElement) ? anchor.parentElement : anchor);
  }
  let badgeHost = null;
  let wrapped = false;
  for (const host of hosts) {
    if (wrapQuoteIn(host, review)) {
      wrapped = true;
      badgeHost ??= host;
    }
  }
  if (!wrapped) {
    for (const host of hosts) {
      host.classList.add('review-block');
      tintReview(host, review);
      badgeHost ??= host;
    }
  }
  return badgeHost;
}

/// The block that carries a mark's line anchor, where its badge goes.
export function markdownBadgeHost(article, mark) {
  let host = mark.parentElement;
  while (isBlockOwner(article, host) && !host.querySelector(':scope > [data-line]')) {
    host = host.parentElement;
  }
  return isBlockOwner(article, host) ? host : mark.parentElement;
}

const isLocated = (found) => found.status === 'located' || found.status === 'changed';
const gone = (review) => reviewAction(review) === 'delete' && reviewStatus(review) === 'done';

function tintReview(element, review, changed) {
  if (changed) element.classList.add('changed');
  element.dataset.reviewId = review.id;
  element.dataset.reviewTint = String(reviewColor(review));
  if (reviewAction(review) === 'delete') element.dataset.reviewAction = 'delete';
  return element;
}

export function makeReviewBadge(review) {
  const node = document.createElement('span');
  node.className = 'review-no';
  node.textContent = reviewLabel(review);
  node.dataset.reviewId = review.id;
  node.dataset.reviewTint = String(reviewColor(review));
  return node;
}

function markdownReviewMark(review, changed = false) {
  const mark = document.createElement('mark');
  mark.className = 'review';
  return tintReview(mark, review, changed);
}

// Match before splitting text nodes and wrap backwards. Only overlaps need
// a fresh walk. PDF.js styles every textLayer span as position:absolute, so
// a nested span would cover the line. Use review-q for the exact glyphs.
export function wrapReviewSpans(root, parts, located, inline) {
  const hosts = new Map();
  let lowest = Infinity;
  for (const { review, found } of located.sort((a, b) => b.found.start - a.found.start)) {
    if (found.end > lowest) ({ parts } = collectTextParts(root, inline));
    lowest = found.start;
    const changed = found.status === 'changed';
    let last;
    const first = wrapSpanParts(root, parts, found, () => {
      last = inline
        ? markdownReviewMark(review, changed)
        : tintReview(document.createElement('review-q'), review, changed);
      return last;
    });
    if (first) hosts.set(review, { first, last, found });
  }
  return hosts;
}

export function paintMarkdownCopy(article, reviews) {
  unwrapReviewMarks(article);
  const { joined, parts } = collectTextParts(article, true);
  const hits = [];
  for (const review of reviews) {
    if (!review.at?.line || gone(review)) continue;
    const found = resolveMarkdownReview(joined, review, { normalized: true });
    if (isLocated(found)) hits.push({ review, found });
  }
  const hosts = wrapReviewSpans(article, parts, hits, true);
  for (const [review, { first }] of [...hosts].reverse()) {
    placeMarkdownBadge(markdownBadgeHost(article, first), review);
  }
}

// Resolve each review against the whole document once. A text layer arriving
// later needs only its own entries. Never keep DOM nodes from evicted pages.
export function updatePdfMarks(viewer, previous, { reviews, locate, digest, report }) {
  const pages = new Map();
  for (const review of locate ? reviews : []) {
    if (gone(review)) {
      report?.(review, 'preserved');
      continue;
    }
    const found = locate(review);
    const matched = isLocated(found);
    const anchor = review.anchor;
    const position = digest && digest === anchor?.documentRevision ? anchor.position : null;
    const number = matched ? found.page : position?.page;
    if (!Number.isInteger(number) || number < 1 || number > viewer.pagesCount) {
      report?.(review, found.status);
      continue;
    }
    report?.(review, matched ? found.status : 'positioned');
    if (!pages.has(number)) pages.set(number, []);
    pages.get(number).push({ review, matched, position: position?.page === number ? position : null });
  }
  const changed = new Set(previous?.keys());
  for (const number of pages.keys()) changed.add(number);
  for (const number of changed) paintPdfPage(viewer.getPageView(number - 1), pages.get(number));
  return pages;
}

export function paintPdfPage(view, entries) {
  const page = view?.div;
  if (!page) return;
  unwrapReviewMarks(page, true);
  if (!entries) return;
  const layer = page.querySelector('.textLayer');
  if (!layer && !view.pdfPage) return;
  let hosts;
  if (layer && entries.some((entry) => entry.matched)) {
    const { joined, parts } = collectTextParts(layer);
    const local = [{ page: view.id, text: joined, normalized: true }];
    const hits = [];
    for (const { review, matched } of entries) {
      if (!matched) continue;
      const found = resolveReviewAnchor(local, review.quote, review.anchor);
      if (isLocated(found)) hits.push({ review, found });
    }
    hosts = wrapReviewSpans(layer, parts, hits, false);
  }

  // Finish all text edits before reading geometry. Append badges together
  // so their positions cost one layout per page instead of one per quote.
  const box = hosts?.size ? page.getBoundingClientRect() : null;
  const maxLeft = box && Math.max(0, page.clientWidth - 58);
  const badges = document.createDocumentFragment();
  const tops = [];
  let base;
  for (const { review, position } of entries) {
    const first = hosts?.get(review)?.first;
    let left, top, near;
    if (first) {
      const at = first.getBoundingClientRect();
      top = Math.max(0, at.top - box.top - 12);
      near = 0;
      for (const y of tops) if (Math.abs(y - top) < 10) near += 1;
      left = Math.min(maxLeft, at.right - box.left + (near % 4) * 24);
    } else if (position && view.pdfPage) {
      base ??= view.pdfPage.getViewport({ scale: 1, rotation: view.viewport.rotation });
      near = tops.length;
      left = Math.max(0, (position.x * view.viewport.width) / base.width + (near % 4) * 24);
      top = (position.y * view.viewport.height) / base.height - 12;
    } else continue;
    top = Math.max(0, top + Math.floor(near / 4) * 18);
    tops.push(top);
    const node = makeReviewBadge(review);
    node.style.left = `${left}px`;
    node.style.top = `${top}px`;
    badges.append(node);
  }
  page.append(badges);
}
