import React from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useOrderTabMotion } from '../useOrderTabMotion';

const root = document.documentElement;
const animate = vi.fn((_frames: Keyframe[], _options: KeyframeAnimationOptions) => ({ cancel: vi.fn() }));
const originalAnimate = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'animate');

function Tabs() {
  const [tab, setTab] = React.useState('orders');
  const { panelRef, switchTab } = useOrderTabMotion();
  return <>
    {['orders', 'delivered', 'tables'].map(id => (
      <button key={id} onClick={() => switchTab(id !== tab, () => setTab(id))}>{id}</button>
    ))}
    <div ref={panelRef}>
      <div className="touch-scroll">
        <div className="pos-enter" key={tab}>{tab} card</div>
        <div className="pos-enter" data-below-fold>offscreen</div>
      </div>
    </div>
  </>;
}

function capture() {
  let update!: () => void;
  let ready!: () => void;
  let finish!: () => void;
  const skipTransition = vi.fn();
  const start = vi.fn((callback: () => void) => {
    update = callback;
    return {
      ready: new Promise<void>(resolve => { ready = resolve; }),
      finished: new Promise<void>(resolve => { finish = resolve; }),
      skipTransition,
    };
  });
  Object.defineProperty(document, 'startViewTransition', { configurable: true, value: start });
  return {
    start, skipTransition,
    commit: () => act(async () => { update(); ready(); }),
    finish: () => act(async () => { finish(); }),
  };
}

beforeEach(() => {
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
    if (this.hasAttribute('data-partial')) return new DOMRect(0, -50, 500, 100);
    return new DOMRect(0, this.hasAttribute('data-below-fold') ? 300 : 0, 500, 200);
  });
  Object.defineProperty(HTMLElement.prototype, 'animate', { configurable: true, value: animate });
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  Reflect.deleteProperty(document, 'startViewTransition');
  if (originalAnimate) Object.defineProperty(HTMLElement.prototype, 'animate', originalAnimate);
  else Reflect.deleteProperty(HTMLElement.prototype, 'animate');
});

it('moves only visible cards and releases the snapshots without hiding live content', async () => {
  const motion = capture();
  render(<Tabs />);
  const old = screen.getByText('orders card');
  fireEvent.click(screen.getByText('delivered'));
  expect(old.style.viewTransitionName).toBe('pos-tab-part-0');
  expect(screen.getByText('offscreen').style.viewTransitionName).toBeFalsy();
  expect(screen.getByText('orders').style.viewTransitionName).toBeFalsy();
  await motion.commit();
  expect(old.style.viewTransitionName).toBeFalsy();
  expect(screen.getByText('delivered card')).toBeVisible();
  expect(animate.mock.contexts).toEqual([screen.getByText('delivered card'), root]);
  await motion.finish();
  expect(animate.mock.results[1].value.cancel).toHaveBeenCalledOnce();
  expect(root).not.toHaveAttribute('data-order-switch');
  fireEvent.wheel(window);
  expect(animate.mock.results[0].value.cancel).toHaveBeenCalledOnce();
});

it('ignores an old snapshot callback when the operator picks a later tab', async () => {
  const first = capture();
  render(<Tabs />);
  fireEvent.click(screen.getByText('delivered'));
  const second = capture();
  fireEvent.click(screen.getByText('tables'));
  expect(first.skipTransition).toHaveBeenCalledOnce();
  await first.commit();
  await first.finish();
  expect(screen.queryByText('delivered card')).toBeNull();
  expect(root).toHaveAttribute('data-order-switch');
  await second.commit();
  expect(screen.getByText('tables card')).toBeVisible();
  cleanup();
  expect(root).not.toHaveAttribute('data-order-switch');
});

it('respects reduced motion and does not replay on the current tab', () => {
  const motion = capture();
  render(<Tabs />);
  fireEvent.click(screen.getByText('orders'));
  vi.stubGlobal('matchMedia', () => ({ matches: true }));
  fireEvent.click(screen.getByText('delivered'));
  expect(screen.getByText('delivered card')).toBeVisible();
  expect(motion.start).not.toHaveBeenCalled();
  expect(animate).not.toHaveBeenCalled();
});

it('still navigates when the WebView cannot snapshot the outgoing panel', () => {
  const motion = capture();
  motion.start.mockImplementationOnce(() => { throw new Error('unsupported'); });
  render(<Tabs />);
  fireEvent.click(screen.getByText('tables'));
  expect(screen.getByText('tables card')).toBeVisible();
  expect(root).not.toHaveAttribute('data-order-switch');
  expect(animate).toHaveBeenCalledTimes(1);
});

it('keeps the scroll fade on the visible portion of a departing card', async () => {
  const motion = capture();
  render(<Tabs />);
  const card = screen.getByText('orders card');
  const scroll = card.parentElement!;
  scroll.classList.add('table-workspace-scroll');
  scroll.style.maskImage = 'linear-gradient(transparent, black 30px)';
  scroll.style.setProperty('--workspace-fade-top', '30px');
  card.setAttribute('data-partial', '');
  fireEvent.click(screen.getByText('delivered'));
  await motion.commit();
  const [frames, options] = animate.mock.calls[1];
  expect(options.pseudoElement).toBe('::view-transition-old(pos-tab-part-0)');
  expect(frames.every(frame => String(frame.mask).includes('50px / 100% 200px'))).toBe(true);
});
