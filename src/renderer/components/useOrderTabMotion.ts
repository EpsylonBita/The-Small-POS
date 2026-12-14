import { useCallback, useLayoutEffect, useRef } from 'react';
import { flushSync } from 'react-dom';
import './order-tab-motion.css';

// Capture only independent surfaces. The live tab strip, rails, FAB, modal
// portals and scrolling containers must never become part of the effect.
const pieces = [
  '.touch-scroll > .pos-enter', '[data-orders-empty] > *',
  '.table-workspace-heading', '.table-workspace-toolbar', '.table-floor-plan', '[data-order-tab-empty]',
  '.table-workspace-group > h3', '.table-workspace-card',
  '[data-appointment-card]', '[data-appointments-empty]', '.table-workspace-hour-label',
].join(', ');
const maxPieces = 32;

interface Part { el: HTMLElement; name: string; wave: number; drift: number; tilt: number; mask?: string }

function measure(panel: HTMLElement, snapshot = false) {
  const box = panel.getBoundingClientRect();
  const result: Part[] = [];
  if (!box.width || !box.height) return result;
  const scroll = panel.querySelector('.table-workspace-scroll, [data-appointment-scroll]');
  const clip = scroll?.getBoundingClientRect();
  const fade = snapshot && scroll ? getComputedStyle(scroll) : null;
  const top = parseFloat(fade?.getPropertyValue('--workspace-fade-top') || '0');
  const bottom = parseFloat(fade?.getPropertyValue('--workspace-fade-bottom') || '0');
  for (const el of panel.querySelectorAll<HTMLElement>(pieces)) {
    // Pip owns the drop and title fade on arrival, including when returning to Orders.
    if (!snapshot && el.parentElement?.classList.contains('pip-stage')) continue;
    const rect = el.getBoundingClientRect();
    const bounds = clip && scroll?.contains(el) ? clip : box;
    if (!rect.width || !rect.height || rect.bottom <= bounds.top) continue;
    if (rect.top >= bounds.bottom) {
      // Rows are in visual order. Stop here on long, scrollable order histories.
      if (el.matches('.touch-scroll > .pos-enter, .table-workspace-card')) break;
      continue;
    }
    if (rect.right <= bounds.left || rect.left >= bounds.right) continue;
    const x = (rect.left + rect.width / 2 - box.left) / box.width;
    const y = (rect.top + rect.height / 2 - box.top) / box.height;
    const wave = Math.max(0, Math.min(1, x * 0.42 + y * 0.58));
    const sign = result.length % 2 ? 1 : -1;
    const drift = (x - 0.5) * 22 + sign * 4;
    const tilt = sign * Math.min(4, 650 / rect.width);
    // Named snapshots lose their parent's clipping. Carry the existing fade
    // with each edge row so a partly scrolled card stays partly hidden.
    const edge = bounds === clip && (rect.top < bounds.top + top || rect.bottom > bounds.bottom - bottom);
    const mask = edge && fade?.maskImage && fade.maskImage !== 'none'
      ? `${fade.maskImage} 0 ${bounds.top - rect.top}px / 100% ${bounds.height}px no-repeat`
      : undefined;
    result.push({ el, wave, drift, tilt, mask, name: 'pos-tab-part-' + result.length });
    if (result.length === maxPieces) break;
  }
  return result;
}

// A slight lift, then gravity. The short stagger is spatial, not proportional
// to the total number of orders in the store.
function fall({ name, wave, drift, tilt, mask }: Part) {
  const frames: Keyframe[] = [
    { opacity: 1, transform: 'none', easing: 'ease-out' },
    { opacity: 0.96, transform: 'translateY(-3px) scale(.99)', offset: 0.2, easing: 'cubic-bezier(.34,0,.72,.7)' },
    { opacity: 0.28, transform: `translate(${drift * .5}px, 30px) rotate(${tilt * .5}deg) scale(.9,.79)`, offset: 0.69, easing: 'ease-out' },
    { opacity: 0, transform: `translate(${drift}px, 68px) rotate(${tilt}deg) scale(.72,.54)` },
  ];
  if (mask) frames.forEach(frame => { frame.mask = mask; });
  return document.documentElement.animate(frames, {
    pseudoElement: `::view-transition-old(${name})`,
    duration: 270, delay: wave * 100, fill: 'both',
  });
}

function assemble({ el, wave, drift, tilt }: Part, delay: number) {
  return el.animate([
    { opacity: 0, transform: `translate(${-drift}px, -24px) rotate(${-tilt * 0.6}deg) scale(.91,.8)`, easing: 'cubic-bezier(.22,.78,.22,1)' },
    { opacity: 1, transform: 'translateY(3px) scale(1.006,.985)', offset: 0.64, easing: 'ease-in-out' },
    { opacity: 1, transform: 'none' },
  ], { duration: 420, delay: delay + wave * 135, fill: 'backwards' });
}

// Rooms and Services can mount their controls before their data. Include the
// first batch of cards, then stop observing: live updates are not navigation.
function reveal(panel: HTMLElement, signal: AbortSignal, delay: number) {
  const started = performance.now();
  const animations: Animation[] = [];
  const seen = new Set<HTMLElement>();
  const observer = new MutationObserver(enter);
  const limit = window.setTimeout(() => observer.disconnect(), 750);
  function enter() {
    for (const part of measure(panel)) {
      if (seen.has(part.el)) continue;
      seen.add(part.el);
      animations.push(assemble(part, Math.max(0, delay - (performance.now() - started))));
    }
    if (panel.querySelector('.pos-enter, [data-orders-empty], [data-order-tab-empty], .table-workspace-card, [data-appointment-scroll], [data-order-grid="tables"]')) {
      observer.disconnect();
      window.clearTimeout(limit);
    }
  }
  signal.addEventListener('abort', () => {
    observer.disconnect();
    window.clearTimeout(limit);
    animations.forEach(animation => animation.cancel());
  }, { once: true });
  observer.observe(panel, { childList: true, subtree: true });
  enter();
}

export function useOrderTabMotion() {
  const panelRef = useRef<HTMLDivElement>(null);
  const current = useRef<AbortController | null>(null);
  useLayoutEffect(() => () => current.current?.abort(), []);

  const switchTab = useCallback((changed: boolean, commit: () => void) => {
    current.current?.abort();
    const panel = panelRef.current;
    const root = document.documentElement;
    if (!changed || !panel || !panel.animate || document.hidden || root.hasAttribute('data-pos-paint') ||
        window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) {
      commit();
      return;
    }

    const controller = new AbortController();
    const { signal } = controller;
    current.current = controller;
    let committed = false;
    const show = (delay: number) => {
      if (committed || signal.aborted) return;
      committed = true;
      flushSync(commit);
      if (signal.aborted) return;
      // Interrupt on the next interaction, never queue a tap behind a visual effect.
      for (const event of ['pointerdown', 'keydown', 'wheel', 'resize']) {
        window.addEventListener(event, () => controller.abort(), { signal, capture: true, passive: true });
      }
      reveal(panel, signal, delay);
      // Release input listeners after even the last lazy-mounted card has settled.
      const release = window.setTimeout(() => controller.abort(), 1400);
      signal.addEventListener('abort', () => window.clearTimeout(release), { once: true });
    };

    if (!document.startViewTransition) return show(0);
    const old = measure(panel, true);
    if (!old.length) return show(0);
    const rect = panel.getBoundingClientRect();
    const original = old.map(part => part.el.style.viewTransitionName);
    const restoreNames = () => old.forEach(({ el }, i) => { el.style.viewTransitionName = original[i]; });
    const outgoing: Animation[] = [];
    const clearLayer = () => {
      outgoing.splice(0).forEach(animation => animation.cancel());
      if (current.current !== controller) return;
      root.removeAttribute('data-order-switch');
      root.style.removeProperty('--order-switch-clip');
    };

    // Only the outgoing pieces have snapshot names. The incoming elements
    // are the actual live UI, with no duplicate handlers or frozen root.
    root.setAttribute('data-order-switch', '');
    root.style.setProperty('--order-switch-clip',
      `inset(${rect.top}px ${innerWidth - rect.right}px ${innerHeight - rect.bottom}px ${rect.left}px)`);
    old.forEach(({ el, name }) => { el.style.viewTransitionName = name; });
    try {
      const transition = document.startViewTransition(() => {
        if (signal.aborted) return;
        restoreNames();
        show(184);
      });
      signal.addEventListener('abort', () => {
        if (!committed) restoreNames();
        transition.skipTransition();
        clearLayer();
      }, { once: true });
      transition.ready.then(() => {
        if (!signal.aborted) old.forEach(part => outgoing.push(fall(part)));
      }).catch(() => {
        if (!committed && !signal.aborted) {
          restoreNames();
          show(0);
        }
        clearLayer();
      });
      transition.finished.then(clearLayer, clearLayer);
    } catch {
      restoreNames();
      clearLayer();
      show(0);
    }
  }, []);

  return { panelRef, switchTab };
}
