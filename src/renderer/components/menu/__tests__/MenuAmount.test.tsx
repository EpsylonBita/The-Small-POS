import React from 'react';
import { cleanup, render } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { MenuAmount } from '../MenuAmount';

vi.mock('../../../utils/format', () => ({
  formatCurrency: (amount: number) => amount.toFixed(2).replace('.', ',') + ' CHF',
}));

const originalAnimate = Object.getOwnPropertyDescriptor(Element.prototype, 'animate');

afterEach(() => {
  if (originalAnimate) Object.defineProperty(Element.prototype, 'animate', originalAnimate);
  else Reflect.deleteProperty(Element.prototype, 'animate');
  cleanup();
  vi.unstubAllGlobals();
});

describe('Menu amount counters', () => {
  it('turns every wheel including unchanged cents and keeps the final price available during rapid taps', () => {
    vi.stubGlobal('matchMedia', () => ({ matches: false }));
    const animate = vi.fn();
    Object.defineProperty(Element.prototype, 'animate', { configurable: true, value: animate });
    const { container, rerender } = render(<MenuAmount amount={77} />);
    const face = () => container.querySelector('.menu-amount-face')!;
    expect(face()).not.toHaveAttribute('data-roll');
    rerender(<MenuAmount amount={100} />);
    expect(face()).toHaveAttribute('data-roll', 'up');
    expect(face().querySelectorAll('[data-from]')).toHaveLength(5);
    expect(animate).toHaveBeenCalledTimes(5);
    expect(animate.mock.calls[4][0]).toEqual([
      { transform: 'translateY(-1000%)' },
      { transform: 'translateY(-2000%)' },
    ]);
    expect(face().querySelector('[data-literal=" CHF"]')).not.toHaveAttribute('data-from');
    expect(container.textContent).toBe('100,00 CHF');
    rerender(<MenuAmount amount={77} />);
    expect(face()).toHaveAttribute('data-roll', 'down');
    expect(container.textContent).toBe('77,00 CHF');
    expect(animate.mock.calls[8][0][1]).toEqual({ transform: 'translateY(0%)' });
    rerender(<MenuAmount amount={77.25} />);
    expect(Array.from(face().querySelectorAll('[data-from]'), n => n.getAttribute('data-digit'))).toEqual(['7', '7', '2', '5']);
    expect(container.textContent).toBe('77,25 CHF');
  });

  it('updates the price without a rolling transition for reduced motion', () => {
    vi.stubGlobal('matchMedia', () => ({ matches: true }));
    const { container, rerender } = render(<MenuAmount amount={31} />);
    rerender(<MenuAmount amount={0} />);
    expect(container.querySelector('[data-roll]')).toBeNull();
    expect(container.textContent).toBe('0,00 CHF');
  });
});
