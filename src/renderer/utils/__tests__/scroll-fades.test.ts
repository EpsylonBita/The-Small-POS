import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { installScrollFades } from '../scroll-fades';

function viewport(axis: 'x' | 'y' | 'both', size = 600) {
  const el = document.createElement('div');
  for (const side of axis === 'both' ? ['x', 'y'] : [axis]) {
    el.classList.add('overflow-' + side + '-auto');
    el.style.setProperty('overflow-' + side, 'auto');
  }
  Object.defineProperties(el, {
    clientWidth: { value: 200 },
    clientHeight: { value: 200 },
    scrollWidth: { value: axis === 'y' ? 200 : size, configurable: true },
    scrollHeight: { value: axis === 'x' ? 200 : size, configurable: true },
  });
  return document.body.appendChild(el);
}

// Deliver DOM mutations before flushing the frame that measures the viewports.
async function frame() {
  await Promise.resolve();
  vi.advanceTimersToNextFrame();
}

function expectEdges(el: HTMLElement, ...hidden: string[]) {
  expect(el.hasAttribute('data-pos-scroll-fade')).toBe(hidden.length > 0);
  for (const side of ['top', 'bottom', 'left', 'right']) {
    const value = el.style.getPropertyValue('--pos-fade-' + side);
    if (hidden.includes(side)) {
      expect(value).toMatch(/^\d+(?:\.\d+)?px$/);
      expect(parseFloat(value)).toBeGreaterThan(0);
    } else {
      expect(['', '0px']).toContain(value);
    }
  }
}

describe('global scroll fades', () => {
  let dispose: (() => void) | undefined;

  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => {
    dispose?.();
    dispose = undefined;
    document.body.replaceChildren();
    vi.useRealTimers();
  });

  it('tracks only hidden edges from start to middle to end, including two-axis scrolls', async () => {
    const list = viewport('y');
    const grid = viewport('both');
    dispose = installScrollFades();
    await frame();
    expectEdges(list, 'bottom');
    expectEdges(grid, 'bottom', 'right');

    for (const el of [list, grid]) {
      el.scrollTop = 200;
      el.dispatchEvent(new Event('scroll'));
    }
    grid.scrollLeft = 200;
    grid.dispatchEvent(new Event('scroll'));
    await frame();
    expectEdges(list, 'top', 'bottom');
    expectEdges(grid, 'top', 'bottom', 'left', 'right');

    list.scrollTop = grid.scrollTop = grid.scrollLeft = 400;
    for (const el of [list, grid]) el.dispatchEvent(new Event('scroll'));
    await frame();
    expectEdges(list, 'top');
    expectEdges(grid, 'top', 'left');
  });

  it('picks up new horizontal lists and removes fades when their contents shrink', async () => {
    const short = viewport('y', 200);
    dispose = installScrollFades();
    await frame();
    expectEdges(short);
    const strip = viewport('x');
    await frame();
    expectEdges(strip, 'right');
    Object.defineProperty(strip, 'scrollWidth', { value: 200 });
    strip.textContent = 'One result';
    await frame();
    expectEdges(strip);
  });

  it('leaves sticky controls visible and releases the mask when the viewport stops scrolling', async () => {
    const list = viewport('y');
    for (const [side, height] of [['top', 36], ['bottom', 48]] as const) {
      const bar = document.createElement('div');
      bar.className = 'sticky ' + side + '-0';
      Object.defineProperty(bar, 'offsetHeight', { value: height });
      list.append(bar);
    }
    list.scrollTop = 80;
    dispose = installScrollFades();
    await frame();
    expectEdges(list, 'top', 'bottom');
    expect(list.style.getPropertyValue('--pos-fade-header')).toBe('36px');
    expect(list.style.getPropertyValue('--pos-fade-footer')).toBe('48px');
    list.className = 'overflow-hidden';
    list.style.overflowY = 'hidden';
    await frame();
    expectEdges(list);
    expect(list.style.getPropertyValue('--pos-fade-footer')).toBe('');
  });

  it('preserves a custom mask and cancels pending updates when disposed', async () => {
    const custom = viewport('y');
    const mask = 'linear-gradient(black, transparent)';
    custom.style.maskImage = mask;
    const list = viewport('y');
    dispose = installScrollFades();
    await frame();
    expectEdges(custom);
    expect(custom.style.maskImage).toBe(mask);
    expectEdges(list, 'bottom');
    list.scrollTop = 100;
    list.dispatchEvent(new Event('scroll'));
    dispose();
    dispose = undefined;
    const late = viewport('x');
    await frame();
    expectEdges(list);
    expectEdges(late);
    expect(custom.style.maskImage).toBe(mask);
  });
});
