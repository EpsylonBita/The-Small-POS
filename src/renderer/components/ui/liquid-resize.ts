export type SheetSize = { width: number; height: number };

// The shell takes its final layout immediately. Only the glass stretches. The
// reciprocal scale keeps labels and touch targets at their natural proportions.
export function animateLiquidSurface(sheet: HTMLElement, from: SheetSize, done?: () => void) {
  if (!sheet?.animate || !sheet.offsetWidth || !sheet.offsetHeight) return;
  const dx = from.width / sheet.offsetWidth - 1;
  const dy = from.height / sheet.offsetHeight - 1;
  if (Math.max(Math.abs(dx), Math.abs(dy)) < .005) return;

  const radius = parseFloat(getComputedStyle(sheet).borderTopLeftRadius) || 0;
  const isSheet = sheet.classList.contains('liquid-glass-modal-shell') || sheet.classList.contains('staff-clock');
  // Never promote a long list into a layer per child. The same lightweight
  // reveal also handles near-zero dimensions without inverting the surface.
  if (sheet.childElementCount > 8 || Math.max(dx, dy) > 3 || Math.min(dx, dy) < -.75) {
    const reveal = sheet.animate([
      { opacity: .86, borderRadius: (radius + 10) + 'px' },
      { opacity: 1, borderRadius: radius + 'px' },
    ], { duration: 230, easing: 'ease-out' });
    if (done) reveal.onfinish = done;
    return () => reveal.cancel();
  }
  const glass: Keyframe[] = [];
  const contents: Keyframe[] = [];
  // The two axes settle a little out of phase. Sample only on navigation,
  // letting the WebView play the frames without a JS animation loop.
  for (let i = 0; i <= 32; ++i) {
    const t = i / 32;
    const x = 1 + dx * (1 - t) ** 3 * Math.cos(t * 2.6);
    const y = 1 + dy * (1 - t) ** 2.5 * Math.cos(t * 2.35);
    const bend = Math.sin(Math.PI * t) ** 2;
    const r = radius + (isSheet ? 11 : 6) * bend;
    glass.push({
      scale: x + ' ' + y,
      borderRadius: (r / x) + 'px / ' + (r / y) + 'px',
    });
    contents.push({ scale: (1 / x) + ' ' + (1 / y) });
  }

  const timing = { duration: isSheet ? (Math.abs(dx) > .1 ? 455 : 370) : 290, easing: 'linear' };
  const animations = [sheet.animate(glass, timing)];
  if (done) animations[0].onfinish = done;
  const keepSize = (part: Element | null, origin: string) => {
    if (!part?.animate) return;
    animations.push(part.animate(contents.map(frame => ({ ...frame, transformOrigin: origin })), timing));
  };
  if (sheet.classList.contains('staff-clock')) {
    keepSize(sheet.querySelector(':scope > .liquid-glass-modal-content'), 'center top');
    keepSize(sheet.querySelector('.liquid-glass-modal-title'), 'left center');
    keepSize(sheet.querySelector('.staff-steps'), 'center center');
    keepSize(sheet.querySelector('.staff-back'), 'right center');
    keepSize(sheet.querySelector('.liquid-glass-modal-close'), 'right center');
  } else {
    for (const child of Array.from(sheet.children)) {
      keepSize(child, child.classList.contains('liquid-glass-modal-content') ? 'center top' : 'center center');
    }
  }
  return () => animations.forEach(animation => animation.cancel());
}

// Shared POS surfaces, including portals and older pages built with the same CSS kit.
// No observer on arbitrary divs, order rows, inputs or individual keypad keys.
const surfaces = [
  '.liquid-glass-modal-shell', '.liquid-glass-modal-card', '.pos-glass-form-card',
  '.pos-glass-panel', '.pos-shell-glow-panel', '.pos-card', '.pos-login-card',
  '.shift-panel', '.pin-wizard', '.setup-recovery', '[data-liquid-resize]',
].join(',');

type Watched = {
  size?: SheetSize;
  stop?: () => void;
  lastChange?: number;
};

export function observeLiquidSurfaces(root: HTMLElement) {
  if (typeof ResizeObserver === 'undefined' || typeof MutationObserver === 'undefined') return;
  const reduced = window.matchMedia?.('(prefers-reduced-motion: reduce)');
  const watched = new WeakMap<HTMLElement, Watched>();
  const playing = new Set<Watched>();
  const stop = (item: Watched) => {
    item.stop?.();
    item.stop = undefined;
    playing.delete(item);
  };
  const stopAll = () => playing.forEach(stop);
  let viewportWidth = window.innerWidth;
  let viewportHeight = window.innerHeight;
  const resize = new ResizeObserver(entries => {
    const next = new Map<HTMLElement, SheetSize>();
    const windowChanged = viewportWidth !== window.innerWidth || viewportHeight !== window.innerHeight;
    viewportWidth = window.innerWidth;
    viewportHeight = window.innerHeight;
    const now = performance.now();
    for (const entry of entries) {
      const node = entry.target as HTMLElement;
      const item = watched.get(node);
      if (!item) continue;
      const box = entry.borderBoxSize?.[0];
      const width = Math.round(box?.inlineSize ?? node.offsetWidth);
      const height = Math.round(box?.blockSize ?? node.offsetHeight);
      const from = item.size;
      item.size = width && height ? { width, height } : undefined;
      if (!from || !item.size || windowChanged || reduced?.matches || document.hidden) {
        if (item.stop) stop(item);
        continue;
      }
      const continuous = item.lastChange !== undefined && now - item.lastChange < 60;
      item.lastChange = now;
      // A continuous resize already has its own animation (drawer, CSS grid, live drag).
      if (item.stop) stop(item);
      if (continuous || (Math.abs(from.width - width) < 3 && Math.abs(from.height - height) < 3)) continue;
      if (node.closest('.staff-clock, .leaving, [data-liquid-resize="off"]')) continue;
      next.set(node, from);
    }
    for (const [node, from] of next) {
      // Only the outermost changing surface moves in a nested form.
      let parent = node.parentElement;
      while (parent && !next.has(parent) && !watched.get(parent)?.stop) parent = parent.parentElement;
      if (parent) continue;
      const item = watched.get(node)!;
      const box = node.getBoundingClientRect();
      if (!box.width || !box.height || box.bottom < 0 || box.top > viewportHeight ||
        box.right < 0 || box.left > viewportWidth) continue;
      item.stop = animateLiquidSurface(node, from, () => {
        item.stop = undefined;
        playing.delete(item);
      });
      if (item.stop) playing.add(item);
    }
  });
  const register = (node: HTMLElement) => {
    if (watched.has(node) || node.closest('.staff-clock, [data-liquid-resize="off"]')) return;
    watched.set(node, {});
    resize.observe(node, { box: 'border-box' });
  };
  const unregister = (node: HTMLElement) => {
    const item = watched.get(node);
    if (!item) return;
    stop(item);
    resize.unobserve(node);
    watched.delete(node);
  };
  const visit = (node: Node, action: (element: HTMLElement) => void) => {
    if (!(node instanceof HTMLElement)) return;
    if (node.matches(surfaces)) action(node);
    if (node.firstElementChild) node.querySelectorAll<HTMLElement>(surfaces).forEach(action);
  };
  // Only examine subtrees React actually inserts/removes. Text, scrolling, CSS
  // changes and each frame of an animated transition need no DOM-wide scan.
  const changes = new MutationObserver(records => {
    for (const record of records) {
      record.removedNodes.forEach(node => visit(node, unregister));
      record.addedNodes.forEach(node => visit(node, register));
    }
  });
  visit(root, register);
  changes.observe(root, { subtree: true, childList: true });
  reduced?.addEventListener?.('change', stopAll);
  return () => {
    reduced?.removeEventListener?.('change', stopAll);
    changes.disconnect();
    resize.disconnect();
    stopAll();
  };
}
