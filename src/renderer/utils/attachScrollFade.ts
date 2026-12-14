/** Observe both elements: filtering changes content height even if the viewport stays put. */
export function attachScrollFade(viewport: HTMLElement, list: HTMLElement, prefix: string) {
  let previousTop = -1;
  let previousBottom = -1;
  const update = () => {
    const { scrollTop, clientHeight, scrollHeight } = viewport;
    const extent = Math.min(40, clientHeight / 4);
    const remaining = Math.max(0, scrollHeight - clientHeight);
    const top = Math.min(extent, Math.max(0, scrollTop), remaining);
    const bottom = Math.min(extent, Math.max(0, remaining - scrollTop), remaining);
    if (previousTop !== top) viewport.style.setProperty(prefix + '-top', top + 'px');
    if (previousBottom !== bottom) viewport.style.setProperty(prefix + '-bottom', bottom + 'px');
    previousTop = top;
    previousBottom = bottom;
  };

  const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(update);
  observer?.observe(viewport);
  observer?.observe(list);
  viewport.addEventListener('scroll', update, { passive: true });
  update();
  return () => {
    observer?.disconnect();
    viewport.removeEventListener('scroll', update);
    viewport.style.removeProperty(prefix + '-top');
    viewport.style.removeProperty(prefix + '-bottom');
  };
}
