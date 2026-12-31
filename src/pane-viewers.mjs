/// Read-only viewers for panes that are not live. Each keeps its PDF.js
/// document until the pane stops showing that file.
import { pdfReviewIndex } from './review-label.mjs';
import { paintPdfPage, updatePdfMarks } from './review-marks.mjs';

const div = (className) => {
  const element = document.createElement('div');
  element.className = className;
  return element;
};

/// The text node and offset under a point in the live viewer, or null.
function caretAt({ x, y }) {
  const position = document.caretPositionFromPoint?.(x, y);
  const range = position ? null : document.caretRangeFromPoint?.(x, y);
  const node = position ? position.offsetNode : range?.startContainer;
  if (node?.nodeType !== Node.TEXT_NODE || !node.parentElement?.closest('#stage #viewer, #stage #markdown')) return null;
  return [node, position ? position.offset : range.startOffset];
}

/// A press in a pane that is not live makes it live; a drag that started
/// there goes on as a selection in the live viewer once it is up, so one
/// gesture both picks the pane and selects the text.
export function dragIntoLive(event, onPick) {
  const from = { x: event.clientX, y: event.clientY };
  let to = null;
  let ready = false;
  let released = event.button !== 0;
  let tries = 0;
  const select = () => {
    if (!ready || !to || Math.hypot(to.x - from.x, to.y - from.y) < 4) return true;
    const start = caretAt(from);
    const end = caretAt(to);
    if (!start || !end) return false;
    window.getSelection()?.setBaseAndExtent(...start, ...end);
    return true;
  };
  // The text layer of a PDF is drawn a moment after the page: keep trying.
  const settle = () => {
    if (ready && released && !select() && tries++ < 120) window.requestAnimationFrame(settle);
  };
  const move = (next) => {
    to = { x: next.clientX, y: next.clientY };
    select();
  };
  const up = (next) => {
    move(next);
    released = true;
    window.removeEventListener('pointermove', move);
    window.removeEventListener('pointerup', up);
    window.removeEventListener('pointercancel', up);
    settle();
  };
  if (!released) {
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
    window.addEventListener('pointercancel', up);
  }
  Promise.resolve(onPick?.()).finally(() => {
    ready = true;
    select();
    settle();
  });
}

/// The cover over a pane that is not live: it takes the press that makes the
/// pane live and passes the wheel to what is under it.
export function paneCover(onPick, scroller) {
  const cover = div('pane-cover');
  cover.title = 'Click to work in this pane';
  cover.addEventListener('pointerdown', (event) => {
    event.preventDefault();
    dragIntoLive(event, onPick);
  });
  cover.addEventListener('wheel', (event) => {
    scroller()?.scrollBy({ left: event.deltaX, top: event.deltaY });
  }, { passive: true });
  return cover;
}

/// An image in a pane that is not live.
export function imagePane({ url, onPick }) {
  const wrap = div('pane-snapshot pane-snapshot-image');
  const stage = div('pane-image');
  const image = document.createElement('img');
  image.alt = '';
  image.src = url;
  stage.append(image);
  wrap.append(stage, paneCover(onPick, () => stage));
  return wrap;
}

// ── PDF panes ─────────────────────────────────────────────────────────────

/// `load(url)` starts a PDF.js loading task on the app's shared worker;
/// `makeViewer(options)` builds a viewer like the app's; `onPick(path)` makes
/// the pane live and resolves when it is.
export function createPaneViewers({ load, makeViewer, EventBus, createChangeMarks, recolor, spreadMode, find, onPick, remember }) {
  const viewers = new Map();

  function pdfPane(path, { url, view, reviews, still }) {
    const wrap = div('pane-snapshot pane-snapshot-pdf');
    const container = div('pane-pdf');
    const pages = div('pdfViewer');
    container.append(pages);
    wrap.append(container);
    // The pixels of the live view, until this viewer has drawn a page.
    if (still) {
      wrap.append(still);
      wrap.addEventListener('pane-attached', () => still.dispatchEvent(new Event('pane-attached')), { once: true });
    }
    wrap.append(paneCover(() => onPick(path), () => container));
    const abort = new AbortController();
    const eventBus = new EventBus();
    let viewer = null;
    const changes = createChangeMarks?.({ host: wrap, container, eventBus, viewer: () => viewer });
    let task = null;
    let source = null;
    let kept = view;
    let marks = reviews ?? [];
    let byPage;
    let serial = 0;
    let disposed = false;

    const current = () => (viewer?.pdfDocument
      ? { kind: 'pdf', page: viewer.currentPageNumber || 1, scale: viewer.currentScaleValue || 'auto', top: container.scrollTop, left: container.scrollLeft }
      : kept);

    function restore(at) {
      viewer.currentScaleValue = String(at?.scale ?? 'auto');
      if (at?.page > 1 && at.page <= viewer.pagesCount) viewer.currentPageNumber = at.page;
      container.scrollTop = at?.top ?? 0;
      container.scrollLeft = at?.left ?? 0;
    }

    async function refresh() {
      const pdf = viewer?.pdfDocument;
      if (!pdf) return;
      const reviews = marks;
      byPage ??= new Map();
      const locate = reviews.length ? await pdfReviewIndex(pdf) : null;
      if (pdf !== viewer?.pdfDocument || reviews !== marks) return;
      byPage = updatePdfMarks(viewer, byPage, { reviews, locate });
      if (reviews.length && !locate) byPage = null;
    }

    async function open(url) {
      const mine = ++serial;
      source = url;
      const next = load(url);
      let pdf;
      try {
        pdf = await next.promise;
      } catch {
        void next.destroy();
        return;
      }
      if (disposed || mine !== serial) {
        void next.destroy();
        return;
      }
      kept = current();
      viewer ??= makeViewer({ container, viewer: pages, eventBus, abortSignal: abort.signal });
      const previous = task;
      task = next;
      const ready = Promise.race([
        new Promise((resolve) => eventBus.on('pagesinit', resolve, { once: true })),
        new Promise((resolve) => window.setTimeout(resolve, 10_000)),
      ]);
      // The old pages go with setDocument, then their document.
      byPage = null;
      viewer.setDocument(pdf);
      changes?.load(pdf, path);
      void previous?.destroy();
      await ready;
      if (disposed || mine !== serial) return;
      viewer.spreadMode = spreadMode();
      restore(kept);
      void refresh();
    }

    eventBus.on('pagerendered', (event) => recolor?.(event));
    eventBus.on('pagerendered', () => still?.remove(), { once: true });
    eventBus.on('textlayerrendered', ({ pageNumber, source }) => {
      const layer = source?.textLayer?.div;
      if (layer) find?.(layer);
      if (!byPage && marks.length) return void refresh();
      const entries = byPage?.get(pageNumber);
      if (entries && source === viewer?.getPageView(pageNumber - 1)) paintPdfPage(source, entries);
    });
    void open(url);

    return {
      element: wrap,
      view: current,
      reload(url) {
        if (url !== source) void open(url);
      },
      setReviews(list) {
        marks = list ?? [];
        void refresh();
      },
      refind() {
        for (const layer of pages.querySelectorAll('.textLayer')) find?.(layer);
      },
      recolor() {
        if (!viewer?.pdfDocument) return;
        for (const pageView of viewer._pages ?? []) {
          try {
            pageView.reset();
          } catch {
            // Redrawn by the update below anyway.
          }
        }
        viewer.update();
      },
      cleanup() {
        viewer?.pdfDocument?.cleanup().catch(() => {});
      },
      dispose() {
        remember(path, current());
        disposed = true;
        serial += 1;
        try {
          viewer?.setDocument(null);
        } catch {
          // An empty viewer is not an error.
        }
        abort.abort();
        changes?.dispose();
        void task?.destroy();
        task = null;
        viewer = null;
        wrap.remove();
      },
    };
  }

  function drop(path) {
    const viewer = viewers.get(path);
    if (!viewer) return;
    viewers.delete(path);
    viewer.dispose();
  }

  return {
    /// A live PDF viewer for `path`, to put in its pane.
    pdf(path, options) {
      drop(path);
      const viewer = pdfPane(path, options);
      viewers.set(path, viewer);
      viewer.element.addEventListener('pane-detached', () => {
        if (viewers.get(path) === viewer) drop(path);
      }, { once: true });
      return viewer.element;
    },
    has: (path) => viewers.has(path),
    /// Load the newest revision; false when there is no viewer for `path`.
    reload(path, url) {
      viewers.get(path)?.reload(url);
      return viewers.has(path);
    },
    setReviews: (path, reviews) => viewers.get(path)?.setReviews(reviews),
    viewOf: (path) => viewers.get(path)?.view() ?? null,
    /// Free every viewer whose pane no longer shows its file.
    keep(paths) {
      for (const path of [...viewers.keys()]) if (!paths.includes(path)) drop(path);
    },
    recolor() {
      for (const viewer of viewers.values()) viewer.recolor();
    },
    /// Mark the find query again in every PDF pane.
    refind() {
      for (const viewer of viewers.values()) viewer.refind();
    },
    cleanup() {
      for (const viewer of viewers.values()) viewer.cleanup();
    },
    get count() {
      return viewers.size;
    },
  };
}
