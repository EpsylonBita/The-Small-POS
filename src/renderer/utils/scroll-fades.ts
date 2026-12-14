// Tailwind utilities and the POS controls whose overflow is defined in a stylesheet.
// Scroll events also discover viewports added by libraries without those classes.
const viewports = [
  ...['', '-x', '-y'].flatMap(axis => ['auto', 'scroll'].map(mode => `[class*="overflow${axis}-${mode}"]`)),
  '[style*="overflow"]', 'textarea', 'select[multiple]', 'select[size]', '[role="listbox"]',
  '.pos-glass-modal', '.liquid-glass-modal-content', '.pos-queue__list', '.kit-date-picker--anchored',
  '.order-tab-strip', '.pos-option-list', '.outflow-list', '.pin-scene', '.shift-prompt',
  '.terminal-auth-notice', '.table-workspace-scroll', '.table-workspace-status-filters',
].join(',');
const stickySelector = '.sticky.top-0, .sticky.bottom-0';
const properties = ['--pos-fade-top', '--pos-fade-bottom', '--pos-fade-left', '--pos-fade-right',
  '--pos-fade-header', '--pos-fade-footer'];

function clearFade(el: HTMLElement) {
  if (!el.hasAttribute('data-pos-scroll-fade')) return;
  el.removeAttribute('data-pos-scroll-fade');
  for (const name of properties) el.style.removeProperty(name);
}

function measure(el: HTMLElement, css: CSSStyleDeclaration, sticky: Set<HTMLElement>) {
  // Health, staff, order grids and draggable rows already have their own masks.
  if (!el.hasAttribute('data-pos-scroll-fade') && css.maskImage && css.maskImage !== 'none') return;
  const scrolls = (value: string) => value === 'auto' || value === 'scroll' || value === 'overlay';
  const y = scrolls(css.overflowY || css.overflow);
  const x = scrolls(css.overflowX || css.overflow);
  if (!x && !y) return;

  const height = el.clientHeight;
  const width = el.clientWidth;
  const maxY = y ? Math.max(0, el.scrollHeight - height) : 0;
  const maxX = x ? Math.max(0, el.scrollWidth - width) : 0;
  const left = css.direction === 'rtl' ? maxX + el.scrollLeft : el.scrollLeft;
  const top = css.flexDirection === 'column-reverse' ? maxY + el.scrollTop : el.scrollTop;
  // Follow the final few pixels continuously and tolerate fractional device scaling.
  const edge = (distance: number, size: number, max: number) =>
    distance <= 1 ? 0 : Math.min(32, size / 5, distance, max);
  // A pinned heading or action bar stays opaque. Start the fade at its inner edge.
  let header = 0;
  let footer = 0;
  if (maxY > 1) {
    for (const bar of sticky) {
      if (bar.parentElement?.closest(viewports) !== el) continue;
      if (bar.classList.contains('top-0')) header = bar.offsetHeight;
      else footer = bar.offsetHeight;
    }
  }
  const room = Math.max(0, height - header - footer);
  return [edge(top, room, maxY), edge(maxY - top, room, maxY),
    edge(left, width, maxX), edge(maxX - left, width, maxX), header, footer];
}

/** One observer per window. Batch layout reads before any mask changes. */
export function installScrollFades(doc: Document = document) {
  const win = doc.defaultView;
  if (!win || !doc.body) return () => {};
  const watched = new Map<HTMLElement, Element | null>();
  const sticky = new Set<HTMLElement>();
  const pending = new Set<HTMLElement>();
  let frame = 0;

  const flush = () => {
    frame = 0;
    const changes = Array.from(pending, el => ({
      el, sizes: el.isConnected ? measure(el, win.getComputedStyle(el), sticky) : undefined,
    }));
    pending.clear();
    for (const { el, sizes } of changes) {
      const previous = watched.get(el);
      const wrapper = sizes && el.childElementCount === 1 ? el.firstElementChild : null;
      if (previous && previous !== wrapper && !watched.has(previous as HTMLElement)) resize?.unobserve(previous);
      if (!sizes) {
        watched.delete(el);
        if (previous !== undefined) resize?.unobserve(el);
        clearFade(el);
        continue;
      }
      if (previous === undefined) resize?.observe(el);
      if (wrapper && previous !== wrapper) resize?.observe(wrapper);
      watched.set(el, wrapper);
      if (!sizes.slice(0, 4).some(Boolean)) {
        clearFade(el);
        continue;
      }
      el.toggleAttribute('data-pos-scroll-fade', true);
      sizes.forEach((size, index) => {
        const name = properties[index];
        const value = size + 'px';
        if (el.style.getPropertyValue(name) !== value) el.style.setProperty(name, value);
      });
    }
  };

  const queue = (el: HTMLElement) => {
    pending.add(el);
    if (!frame) frame = win.requestAnimationFrame(flush);
  };
  const discover = (el: HTMLElement) => {
    if (el.matches(stickySelector)) sticky.add(el);
    else sticky.delete(el);
    if (el.matches(viewports)) queue(el);
  };
  const scan = (root: Element) => {
    if (root instanceof HTMLElement) discover(root);
    root.querySelectorAll<HTMLElement>(viewports + ', ' + stickySelector).forEach(discover);
  };
  const parents = (node: Node) => {
    for (let el = node instanceof HTMLElement ? node : node.parentElement; el; el = el.parentElement) {
      if (watched.has(el)) queue(el);
    }
  };
  const resize = win.ResizeObserver && new win.ResizeObserver(entries => {
    for (const entry of entries) parents(entry.target);
  });
  const mutations = new win.MutationObserver(records => {
    let removed = false;
    for (const record of records) {
      parents(record.target);
      if (record.type === 'attributes' && record.target instanceof HTMLElement) discover(record.target);
      for (const node of record.addedNodes) if (node instanceof Element) scan(node);
      if (record.removedNodes.length) removed = true;
    }
    if (removed) {
      for (const el of watched.keys()) if (!el.isConnected) queue(el);
      for (const bar of sticky) if (!bar.isConnected) sticky.delete(bar);
    }
  });
  const onScroll = (event: Event) => {
    if (event.target instanceof HTMLElement) queue(event.target);
  };
  const onContent = (event: Event) => {
    if (event.target instanceof Node) parents(event.target);
  };
  const onResize = () => scan(doc.body);
  scan(doc.body);
  mutations.observe(doc.body, {
    childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ['class', 'hidden', 'open'],
  });
  doc.addEventListener('scroll', onScroll, { capture: true, passive: true });
  doc.addEventListener('input', onContent, true);
  doc.addEventListener('load', onContent, true);
  doc.addEventListener('transitionend', onContent, true);
  win.addEventListener('resize', onResize);
  doc.fonts?.addEventListener('loadingdone', onResize);

  return () => {
    mutations.disconnect();
    resize?.disconnect();
    win.cancelAnimationFrame(frame);
    doc.removeEventListener('scroll', onScroll, true);
    doc.removeEventListener('input', onContent, true);
    doc.removeEventListener('load', onContent, true);
    doc.removeEventListener('transitionend', onContent, true);
    win.removeEventListener('resize', onResize);
    doc.fonts?.removeEventListener('loadingdone', onResize);
    for (const el of watched.keys()) clearFade(el);
    watched.clear();
    sticky.clear();
    pending.clear();
  };
}
