import { WebglAddon } from "@xterm/addon-webgl";
import type { Terminal } from "@xterm/xterm";

import { beyondBudget, WEBGL_BUDGET, withinBudget } from "./webglBudget";

/**
 * The pixels the glyph atlases may hold in all, about 64 MB, before the terminals drawing
 * with WebGL start over with new ones. An atlas keeps every glyph it has drawn, once for each
 * color and style it was drawn in, and grows by pages up to 4096 pixels square: with Chinese
 * text in many colors it keeps growing, by hundreds of MB over a long session. A screenful of
 * distinct wide glyphs, each in its own color, takes a tenth of this (150 by 40 cells at 175%)
 * and a third on a 4K screen at 200%: starting over never follows itself, and is rare.
 */
const ATLAS_PIXEL_LIMIT = 4096 * 4096;

/** The part of xterm.js's internals used here, which may be missing in another version. */
interface Internals {
  _core?: { _renderService?: { _renderRows?(start: number, end: number): void } };
}

interface Renderer {
  /** The atlas pages this terminal's addon has added and not yet removed. */
  pages: Set<HTMLCanvasElement>;
  /** When the terminal was last shown or focused, in `clock` ticks. */
  used: number;
  drawing(): boolean;
  load(): void;
  release(): void;
  /** Releases the context to make room for another terminal's, until this one is focused or there is room again. */
  evict(): void;
  isEvicted(): boolean;
  /**
   * Tries WebGL again if its context was lost and the tries to get one back are used up, unless
   * it tried less than `RETRY_GAP_MS` ago.
   */
  retry(): void;
}

/**
 * How long after losing its context a terminal tries WebGL again, and how many times. After
 * those, it tries once each time it or the window is focused, or the window shown: a driver
 * update can keep the GPU away for longer.
 */
const RETRY_MS = [1000, 5000, 30_000];
/**
 * How long a context must last for its loss to start the tries over: longer than they take,
 * so that a context lost again soon after each try doesn't keep them going.
 */
const LASTING_MS = 60_000;
/**
 * The least time between two tries of a stalled terminal: focusing the window also focuses
 * the terminal that had the focus, and showing it can focus it too, each one more try.
 */
const RETRY_GAP_MS = 1000;

const renderers = new Set<Renderer>();
/** Releases put off until the effects of the commit that hid their terminals have run, by terminal. */
const pendingReleases = new Map<Terminal, () => void>();
let renewal: ReturnType<typeof setTimeout> | undefined;
let clock = 0;
/**
 * Set while no addon has loaded and the last try failed: WebGL2 may be missing, or the GPU not
 * ready yet as the app started (during a driver update, say).
 */
let unavailable = false;
/** Set once an addon has loaded: a failure from then on means the GPU isn't back yet. */
let loadedOnce = false;
let watchingWindow = false;

/**
 * Atlases are shared by the terminals with the same font, colors and pixel ratio, and live
 * while a terminal uses them: all the terminals drawing with WebGL let theirs go before any
 * loads a new addon. Some pages may be missed (those an atlas had beyond its first before a
 * terminal joined it, once the terminal that saw them is gone), so the count errs low.
 */
function checkAtlases() {
  if (renewal !== undefined) return;
  const pages = new Set([...renderers].flatMap((renderer) => [...renderer.pages]));
  const pixels = [...pages].reduce((sum, page) => sum + page.width * page.height, 0);
  if (pixels <= ATLAS_PIXEL_LIMIT) return;
  // Not while the atlas is drawing a glyph, which is when it adds a page.
  renewal = setTimeout(() => {
    renewal = undefined;
    const drawing = [...renderers].filter((renderer) => renderer.drawing());
    drawing.forEach((renderer) => renderer.release());
    drawing.forEach((renderer) => renderer.load());
  }, 0);
}

/**
 * Gives the terminals that made room for others their contexts back, the most recently used
 * first, while there is room again (a pane closed, say).
 */
function restoreEvicted() {
  const all = [...renderers];
  const drawing = all.filter((renderer) => renderer.drawing()).length;
  withinBudget(
    all.filter((renderer) => renderer.isEvicted()),
    drawing,
    WEBGL_BUDGET,
  ).forEach((renderer) => renderer.load());
}

/**
 * Tries WebGL again for the terminals that ran out of tries after losing their contexts. While
 * none has loaded yet, the most recently used one tries alone, and the others follow once it
 * works: WebGL2 may be missing for good, which a try in each would only confirm.
 */
function retryStalled() {
  const all = [...renderers];
  if (unavailable) {
    const latest = all.reduce<Renderer | undefined>((last, renderer) => (last && last.used > renderer.used ? last : renderer), undefined);
    latest?.retry();
    if (unavailable) return;
  }
  all.forEach((renderer) => renderer.retry());
}

/**
 * Draws the terminal with WebGL until the returned function is called, and with the DOM
 * renderer while WebGL is unavailable (it is tried again when the window is focused or shown)
 * or its context is lost (it is tried again a few times, then on focus: after the computer
 * sleeps, the system switches GPUs, or the driver is updated).
 */
export function drawWithWebgl(term: Terminal): () => void {
  if (!watchingWindow) {
    watchingWindow = true;
    window.addEventListener("focus", retryStalled);
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible") retryStalled();
    });
  }
  // One addon at a time: a release still pending (hidden and shown again at once) goes first.
  pendingReleases.get(term)?.();
  let addon: WebglAddon | undefined;
  let retry: ReturnType<typeof setTimeout> | undefined;
  let losses = 0;
  // When the addon last loaded, in `performance.now()` time.
  let loadedAt = 0;
  // The addon's context, while it is there to release.
  let gl: WebGL2RenderingContext | undefined;
  // Draws the canvas each time it changes size, which empties it.
  let sized: ResizeObserver | undefined;
  // Drawing with the DOM renderer to leave the context to terminals used more recently.
  let evicted = false;
  // The tries after a lost context are used up, or WebGL is unavailable: tried again on focus.
  let stalled = false;
  // When it last tried again while stalled, in `performance.now()` time.
  let retriedAt = -Infinity;
  const pages = new Set<HTMLCanvasElement>();
  // After a lost context: tries WebGL again later, while tries are left.
  const retryLater = () => {
    const delay = RETRY_MS[losses++];
    if (delay === undefined) {
      stalled = true;
      return;
    }
    retry = setTimeout(() => {
      retry = undefined;
      if (renderers.has(renderer)) renderer.load();
    }, delay);
  };
  const renderer: Renderer = {
    pages,
    used: 0,
    drawing: () => addon !== undefined,
    load() {
      const wasStalled = stalled;
      stalled = false;
      // Room for this one, unless the others were all used since (trying again after a lost
      // context, say).
      const drawing = [...renderers].filter((other) => other === renderer || other.drawing());
      const beyond = beyondBudget(drawing, WEBGL_BUDGET);
      evicted = beyond.includes(renderer);
      if (evicted) return;
      beyond.forEach((other) => other.evict());
      let webgl: WebglAddon | undefined;
      try {
        webgl = new WebglAddon();
        webgl.onContextLoss(() => {
          // After a context that lasted (until the computer slept again, say), the tries start
          // over rather than go on from those the last loss used.
          if (performance.now() - loadedAt >= LASTING_MS) losses = 0;
          gl = undefined;
          renderer.release();
          retryLater();
        });
        webgl.onAddTextureAtlasCanvas((page) => {
          pages.add(page);
          checkAtlases();
        });
        webgl.onRemoveTextureAtlasCanvas((page) => pages.delete(page));
        // Another atlas (new colors, font or pixel ratio): the old one's pages are no longer
        // this terminal's, and the atlas removes none of them as it goes.
        webgl.onChangeTextureAtlas((page) => {
          pages.clear();
          pages.add(page);
          checkAtlases();
        });
        const before = new Set(term.element?.querySelectorAll("canvas"));
        term.loadAddon(webgl);
        // The addon adds a 2D canvas for link underlines before its WebGL one. Asking a canvas
        // that has a 2D context for "webgl2" gives null, and creates nothing.
        const added = [...(term.element?.querySelectorAll("canvas") ?? [])].filter((c) => !before.has(c));
        gl = added.map((c) => c.getContext("webgl2")).find((context) => context !== null) ?? undefined;
        addon = webgl;
        loadedAt = performance.now();
        loadedOnce = true;
        unavailable = false;
        // The new canvas is empty, and the terminal shows nothing until it is drawn. xterm.js
        // draws it on the next animation frame, which a shown tab's frame doesn't wait for: its
        // terminal is still paused until the IntersectionObserver reports it on screen, a frame
        // late. At fractional pixel ratios the addon's ResizeObserver also fits the canvas to the
        // device pixels on the first layout, which clears it again. Each later change of the
        // terminal's size clears it too, and the same wait would show every frame of dragging the
        // window's edge empty. Observing the canvas after the addon does, this is called right
        // after that, and the frame is painted after it: drawing then, past the pause, keeps the
        // frame from showing an empty terminal. (On xterm.js master the addon draws right away
        // after fitting the canvas, but not while paused, and a new renderer still waits for the
        // pause to end.)
        const canvas = added[added.length - 1];
        if (canvas) {
          sized = new ResizeObserver(() => (term as unknown as Internals)._core?._renderService?._renderRows?.(0, term.rows - 1));
          sized.observe(canvas);
        }
      } catch (e) {
        // The terminal keeps an addon whose activation failed until it is disposed.
        webgl?.dispose();
        // Once WebGL has worked, the GPU may still be starting again after a lost context (this
        // terminal's or another's, for one shown or opened meanwhile): that is one try used, and
        // the other terminals keep trying theirs. A try on focus that fails again isn't logged,
        // since the window may be focused many times before the GPU is back.
        if (loadedOnce) {
          if (!wasStalled) console.warn("WebGL renderer not back yet, using DOM renderer", e);
          retryLater();
          return;
        }
        // Before any has loaded, WebGL2 may be missing, and only a focus of the window tries again.
        if (!wasStalled) console.warn("WebGL renderer unavailable, using DOM renderer", e);
        unavailable = true;
        stalled = true;
      }
    },
    release() {
      clearTimeout(retry);
      retry = undefined;
      sized?.disconnect();
      sized = undefined;
      // Does nothing once the terminal has disposed it (unmounting).
      addon?.dispose();
      addon = undefined;
      pages.clear();
      // The addon leaves its context to the garbage collector, which keeps the context's
      // memory (and its place among the web view's contexts) until it runs.
      gl?.getExtension("WEBGL_lose_context")?.loseContext();
      gl = undefined;
    },
    evict() {
      renderer.release();
      evicted = true;
    },
    isEvicted: () => evicted,
    retry() {
      const now = performance.now();
      if (!stalled || now - retriedAt < RETRY_GAP_MS) return;
      retriedAt = now;
      renderer.load();
    },
  };
  // A terminal drawing with the DOM renderer to make room takes a context again once focused
  // (or once there is room, see `restoreEvicted`), and so does one that ran out of tries; while
  // WebGL is unavailable, only a focus of the window tries again (see `retryStalled`).
  const focused = () => {
    renderer.used = ++clock;
    if (evicted) renderer.load();
    else if (!unavailable) renderer.retry();
  };
  term.element?.addEventListener("focusin", focused);
  renderer.used = ++clock;
  renderers.add(renderer);
  if (unavailable) stalled = true;
  else renderer.load();
  return () => {
    term.element?.removeEventListener("focusin", focused);
    renderers.delete(renderer);
    // After the other effects of the same commit: the terminals of a tab shown in place of
    // this one load their addons first, and share this one's atlas (by font, colors and pixel
    // ratio) rather than build it again from nothing once it is gone.
    const release = () => {
      clearTimeout(timer);
      pendingReleases.delete(term);
      renderer.release();
    };
    // Not when the terminal is shown again at once: it takes the room back itself.
    const timer = setTimeout(() => {
      release();
      restoreEvicted();
    }, 0);
    pendingReleases.set(term, release);
  };
}
