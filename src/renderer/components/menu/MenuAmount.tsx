import React, { useLayoutEffect, useRef } from 'react';
import { formatCurrency } from '../../utils/format';
import './menu-amount.css';

interface MenuAmountProps {
  amount: number;
  currency?: string;
  className?: string;
}

// Rest on the middle copy so a wheel can turn a full revolution in either direction.
const strip = Array.from({ length: 30 }, (_, i) => i % 10).join('\n');
const offset = (digit: number) => `translateY(${-(10 + digit) * 100}%)`;

/** Keep the formatted amount available immediately. Only the visual wheels move. */
export function MenuAmount({ amount, currency, className = '' }: MenuAmountProps) {
  const value = formatCurrency(amount, currency);
  const previous = useRef({ amount, value });
  const face = useRef<HTMLSpanElement>(null);

  useLayoutEffect(() => {
    const last = previous.current;
    previous.current = { amount, value };
    const node = face.current;
    if (!node || last.value === value || last.amount === amount) return;
    const reduced = window.matchMedia?.('(prefers-reduced-motion: reduce)').matches;
    const up = amount > last.amount;
    const digits = last.value.match(/[0-9]/g) ?? [];
    const cells = node.querySelectorAll<HTMLElement>('[data-digit]');
    if (reduced) delete node.dataset.roll;
    else node.dataset.roll = up ? 'up' : 'down';

    cells.forEach((cell, index) => {
      const wheel = cell.querySelector<HTMLElement>('.menu-digit-reel');
      if (!wheel) return;
      const place = cells.length - index - 1;
      let from = Number(digits[digits.length - place - 1] ?? 0);
      // A new tap picks up the moving wheel at its fractional position, without queuing turns.
      const running = wheel.getAnimations?.()[0];
      if (running) {
        const progress = running.effect?.getComputedTiming().progress ?? 1;
        const start = Number(cell.dataset.from);
        from = (start + (Number(cell.dataset.to) - start) * progress + 10) % 10;
        running.cancel();
      }
      if (reduced || !wheel.animate) return;
      let to = Number(cell.dataset.digit);
      if (up && to <= from) to += 10;
      if (!up && to >= from) to -= 10;
      cell.dataset.from = String(from);
      cell.dataset.to = String(to);
      wheel.animate([{ transform: offset(from) }, { transform: offset(to) }], {
        duration: 570 + Math.min(place, 5) * 22,
        easing: 'cubic-bezier(.32, .04, .18, 1)',
      });
    });
  }, [amount, value]);

  const parts = value.match(/[0-9]|[^0-9]+/g) ?? [];
  return (
    <span className={`menu-amount ${className}`}>
      <span className="sr-only">{value}</span>
      <span ref={face} className="menu-amount-face" aria-hidden="true">
        {parts.map((part, index) => {
          // Align by place from the right, even when an extra digit or grouping mark appears.
          const key = parts.length - index;
          return /[0-9]/.test(part) ? (
            <span key={key} data-digit={part}>
              <span className="menu-digit-reel" data-strip={strip} style={{ transform: offset(Number(part)) }} />
            </span>
          ) : <span key={key} data-literal={part} />;
        })}
      </span>
    </span>
  );
}
