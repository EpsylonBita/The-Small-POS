import { afterEach, describe, expect, it, vi } from 'vitest';
import { animateLiquidSurface, observeLiquidSurfaces } from '../liquid-resize';

function surface(css: string, parent: HTMLElement = document.body) {
  const node = document.createElement('div');
  node.className = css;
  const cancel = vi.fn();
  const animate = vi.fn((_frames: Keyframe[]) => ({ cancel }));
  let width = 480;
  let height = 380;
  Object.defineProperties(node, {
    animate: { value: animate },
    offsetHeight: { get: () => height },
    offsetWidth: { get: () => width },
    getBoundingClientRect: { value: () => ({ width, height, top: 0, bottom: height, left: 0, right: width }) },
  });
  parent.append(node);
  return { node, cancel, animate, size: (w: number, h: number) => { width = w; height = h; } };
}

function mountObserver() {
  let notify!: (items: { target: Element }[]) => void;
  const observe = vi.fn();
  const unobserve = vi.fn();
  const disconnect = vi.fn();
  const preference = { matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() };
  vi.stubGlobal('matchMedia', () => preference);
  vi.stubGlobal('ResizeObserver', class {
    constructor(callback: typeof notify) { notify = callback; }
    observe = observe;
    unobserve = unobserve;
    disconnect = disconnect;
  });
  const dispose = observeLiquidSurfaces(document.body)!;
  return { observe, unobserve, disconnect, preference, dispose,
    resize: (...nodes: HTMLElement[]) => notify(nodes.map(target => ({ target }))) };
}

afterEach(() => {
  document.body.replaceChildren();
  vi.unstubAllGlobals();
});

describe('liquid container resizing', () => {
  it('changes the shell in both dimensions with inverse text scaling and returns to natural size', () => {
    const shell = surface('liquid-glass-modal-shell');
    const body = surface('liquid-glass-modal-content', shell.node);
    const stop = animateLiquidSurface(shell.node, { width: 880, height: 720 });
    const glass = shell.animate.mock.calls[0][0];
    const text = body.animate.mock.calls[0][0];
    glass.forEach((frame, index) => {
      const [x, y] = String(frame.scale).split(' ').map(Number);
      const [a, b] = String(text[index].scale).split(' ').map(Number);
      expect(x * a).toBeCloseTo(1, 5);
      expect(y * b).toBeCloseTo(1, 5);
    });
    expect(glass.at(-1)?.scale).toBe('1 1');
    stop!();
    expect(shell.cancel).toHaveBeenCalledOnce();
    expect(body.cancel).toHaveBeenCalledOnce();
  });

  it('avoids a separate animation for every row of a large collection', () => {
    const panel = surface('pos-glass-panel');
    const rows = Array.from({ length: 30 }, () => surface('row', panel.node));
    animateLiquidSurface(panel.node, { width: 430, height: 250 });
    expect(panel.animate).toHaveBeenCalledOnce();
    rows.forEach(row => expect(row.animate).not.toHaveBeenCalled());
  });

  it('observes portals and ordinary panels once, skipping text updates and duplicate motion on staff steps', async () => {
    const panel = surface('pos-glass-form-card');
    const input = document.createElement('input');
    panel.node.append(input);
    const observer = mountObserver();
    try {
      const portal = surface('liquid-glass-modal-shell');
      surface('liquid-glass-modal-shell staff-clock');
      await Promise.resolve();
      expect(observer.observe).toHaveBeenCalledTimes(2);
      observer.resize(panel.node, portal.node);
      expect(panel.animate).not.toHaveBeenCalled();
      panel.size(480, 510);
      observer.resize(panel.node);
      expect(panel.animate).toHaveBeenCalledOnce();
      panel.node.remove();
      await Promise.resolve();
      expect(observer.unobserve).toHaveBeenCalledWith(panel.node);
      expect(panel.cancel).toHaveBeenCalledOnce();
      observer.preference.matches = true;
      portal.size(600, 560);
      observer.resize(portal.node);
      expect(portal.animate).not.toHaveBeenCalled();
    } finally {
      observer.dispose();
    }
    expect(observer.disconnect).toHaveBeenCalledOnce();
    expect(observer.preference.removeEventListener).toHaveBeenCalledOnce();
  });

  it('avoids compounding a nested resize or chasing an ongoing drag', () => {
    const window = surface('liquid-glass-modal-shell');
    const wrapper = surface('liquid-glass-modal-content', window.node);
    const card = surface('pos-glass-form-card', wrapper.node);
    const observer = mountObserver();
    try {
      observer.resize(window.node, card.node);
      card.size(380, 370);
      window.size(500, 460);
      observer.resize(card.node, window.node);
      expect(window.animate).toHaveBeenCalledOnce();
      expect(card.animate).not.toHaveBeenCalled();
      window.size(530, 460);
      observer.resize(window.node);
      expect(window.cancel).toHaveBeenCalledOnce();
      expect(window.animate).toHaveBeenCalledOnce();
    } finally {
      observer.dispose();
    }
  });
});
