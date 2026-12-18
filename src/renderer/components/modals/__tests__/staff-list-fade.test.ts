import { describe, expect, it, vi } from 'vitest';
import { attachStaffListFade } from '../staff-list-fade';

describe('staff picker edge fade', () => {
  it('softens only overflowing edges and releases the viewport on step change', () => {
    const viewport = document.createElement('div');
    viewport.className = 'pos-scroll-room';
    const list = viewport.appendChild(document.createElement('div'));
    let height = 680;
    Object.defineProperties(viewport, {
      clientHeight: { value: 400 },
      scrollHeight: { get: () => height },
    });
    const scroll = (top: number) => {
      viewport.scrollTop = top;
      viewport.dispatchEvent(new Event('scroll'));
    };
    const edges = () => ['top', 'bottom'].map(edge =>
      viewport.style.getPropertyValue('--staff-fade-' + edge),
    );
    let resize = () => {};
    const disconnect = vi.fn();
    vi.stubGlobal('ResizeObserver', class {
      constructor(callback: () => void) { resize = callback; }
      observe() {}
      disconnect = disconnect;
    });
    try {
      const detach = attachStaffListFade(list);
      expect(edges()).toEqual(['0px', '40px']);
      scroll(8);
      expect(edges()).toEqual(['8px', '40px']);
      scroll(150);
      expect(edges()).toEqual(['40px', '40px']);
      scroll(275);
      expect(edges()).toEqual(['40px', '5px']);
      scroll(280);
      expect(edges()).toEqual(['40px', '0px']);
      height = 320;
      resize();
      expect(edges()).toEqual(['0px', '0px']);
      detach?.();
      expect(disconnect).toHaveBeenCalledOnce();
      height = 680;
      scroll(160);
      expect(edges()).toEqual(['', '']);
    } finally {
      vi.unstubAllGlobals();
    }
  });
});
