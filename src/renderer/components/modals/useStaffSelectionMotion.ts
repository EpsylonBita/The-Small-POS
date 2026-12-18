import { animateLiquidSurface, type SheetSize } from '../ui/liquid-resize';
import { useCallback, useLayoutEffect, useRef, type RefObject } from 'react';

// Keep one moving surface, with no snapshot of staff data and no animation
// observers on the individual rows. Only the pressed row is measured.
export function useStaffSelectionMotion(
  viewport: RefObject<HTMLDivElement | null>,
  step: 'list' | 'pin' | 'role' | 'cash' | null,
  reduced: boolean,
) {
  const origin = useRef<{ bounds: DOMRect | null; offset: number } | null>(null);
  const before = useRef<SheetSize | null>(null);
  const measureSheet = useCallback(() => {
    const sheet = viewport.current?.closest<HTMLElement>('.staff-clock');
    const box = !reduced && sheet?.getBoundingClientRect();
    before.current = box && box.width && box.height ? { width: box.width, height: box.height } : null;
  }, [reduced, viewport]);

  useLayoutEffect(() => {
    const from = before.current;
    before.current = null;
    if (from && !reduced && step && viewport.current) {
      const sheet = viewport.current.closest<HTMLElement>('.staff-clock');
      if (sheet) return animateLiquidSurface(sheet, from);
    }
  }, [step, reduced, viewport]);

  const identity = useRef<HTMLDivElement>(null);
  const chosen = useRef<HTMLButtonElement>(null);

  useLayoutEffect(() => {
    const scroll = viewport.current;
    if (!step) {
      origin.current = null;
      return;
    }
    if (!scroll) return;
    if (step === 'list') {
      if (!origin.current) return;
      scroll.scrollTop = origin.current.offset;
      chosen.current?.focus({ preventScroll: true });
      origin.current = null;
      return;
    }

    scroll.scrollTop = 0;
    if (step === 'role' || step === 'cash') {
      // Keep the list offset for Back, but never fly the card in again.
      if (origin.current) origin.current.bounds = null;
      return;
    }
    const card = identity.current;
    const from = origin.current?.bounds;
    if (!card || !from || reduced || !card.animate) return;
    const to = card.getBoundingClientRect();
    if (!from.width || !to.width) return;
    const dx = from.left + from.width / 2 - to.left - to.width / 2;
    const dy = from.top + from.height / 2 - to.top - to.height / 2;
    const animation = card.animate([
      { transform: `translate(${dx}px, ${dy}px) scale(${Math.min(1.12, from.width / to.width)})` },
      { transform: 'translate(0, 0) scale(1)' },
    ], { duration: 370, easing: 'cubic-bezier(.2,.82,.23,1)' });
    return () => animation.cancel();
  }, [step, reduced, viewport]);

  return {
    identity,
    chosen,
    measureSheet,
    softCornerChange() {
      const sheet = viewport.current?.closest<HTMLElement>('.staff-clock');
      if (!reduced && sheet?.animate) {
        sheet.animate([{ borderRadius: '30px' }, { borderRadius: '40px / 46px' }, { borderRadius: '30px' }],
          { duration: 355, easing: 'ease-in-out' });
      }
    },
    remember(button: HTMLButtonElement) {
      origin.current = { bounds: button.getBoundingClientRect(), offset: viewport.current?.scrollTop ?? 0 };
    },
  };
}
