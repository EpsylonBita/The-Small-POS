import React from 'react';
import { act, cleanup, fireEvent, render, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ t: (key: string) => key }),
}));

vi.mock('../../../hooks/useBlockerRegistration', () => ({
  useBlockerRegistration: () => undefined,
}));

import { LiquidGlassModal } from '../pos-glass-components';
import { resetModalOriginForTests } from '../modal-origin';

beforeEach(() => resetModalOriginForTests());

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const shellOf = (id: string) => document.getElementById(id) as HTMLElement;
const backdropOf = (id: string) =>
  shellOf(id).parentElement?.querySelector('.liquid-glass-modal-backdrop') as HTMLElement;

describe('LiquidGlassModal opening', () => {
  it.each(['pointer', 'Enter', ' '])('leaves the origin centered when opened with %j', async input => {
    const Host = () => {
      const [open, setOpen] = React.useState(false);
      return (
        <>
          <button onClick={() => setOpen(true)}>Open picker</button>
          <LiquidGlassModal isOpen={open} onClose={() => setOpen(false)} title="Picker" modalId="picker">
            <input aria-label="Search" autoFocus />
          </LiquidGlassModal>
        </>
      );
    };
    const view = render(<Host />);
    const trigger = view.getByRole('button', { name: 'Open picker' });
    trigger.focus();
    // Supply a nonzero box so a regression cannot pass due to jsdom's zero-size layout.
    const measurement = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect')
      .mockReturnValue(new DOMRect(400, 150, 800, 500));
    if (input === 'pointer') {
      fireEvent.pointerDown(trigger, { clientX: 1500, clientY: 900 });
    } else {
      fireEvent.keyDown(trigger, { key: input });
      fireEvent.keyUp(trigger, { key: input });
    }
    // jsdom does not generate an activation click for Enter or Space.
    fireEvent.click(trigger);
    const shell = shellOf('picker');
    await waitFor(() => expect(view.getByLabelText('Search')).toHaveFocus());
    expect(measurement.mock.instances).not.toContain(trigger);
    expect(measurement.mock.instances).not.toContain(shell);
    expect(shell).not.toHaveAttribute('data-modal-origin');
    expect(shell.style.getPropertyValue('--modal-origin-x')).toBe('');
    expect(shell.style.getPropertyValue('--modal-origin-y')).toBe('');
    expect(shell.style.transformOrigin).toBe('');
    expect(shell.style.animation).toBe('');
  });

  it('keeps the backdrop when one window replaces another, and fades it in over a window that stays', async () => {
    const Host = ({ picker, next, onTop }: { picker: boolean; next: boolean; onTop: boolean }) => (
      <>
        <LiquidGlassModal isOpen={picker} onClose={vi.fn()} title="Picker" modalId="picker">
          <p>picker</p>
        </LiquidGlassModal>
        <LiquidGlassModal isOpen={next} onClose={vi.fn()} title="Next" modalId="next">
          <p>next</p>
        </LiquidGlassModal>
        <LiquidGlassModal isOpen={onTop} onClose={vi.fn()} title="On top" modalId="on-top">
          <p>on top</p>
        </LiquidGlassModal>
      </>
    );
    const view = render(<Host picker next={false} onTop={false} />);
    // The first window fades its own backdrop in.
    expect(backdropOf('picker').className).not.toContain('liquid-glass-modal-backdrop--continued');

    // The cashier picks an option: the picker closes and the next window opens in one step.
    act(() => {
      view.rerender(<Host picker={false} next onTop={false} />);
    });
    expect(backdropOf('next').className).toContain('liquid-glass-modal-backdrop--continued');
    // The closing window's backdrop is gone at once: the dim never doubles and never dips.
    expect(backdropOf('picker').style.opacity).toBe('0');
    expect(backdropOf('picker').style.animation).toBe('none');

    // The picker's close settles (its exit animation never ends in jsdom: the fallback timer does).
    await act(async () => {
      await new Promise(resolve => setTimeout(resolve, 320));
    });
    expect(document.getElementById('picker')).toBeNull();

    // A window opened ON TOP of one that stays open is not a replacement.
    act(() => {
      view.rerender(<Host picker={false} next onTop />);
    });
    expect(backdropOf('on-top').className).not.toContain('liquid-glass-modal-backdrop--continued');
    expect(backdropOf('next').style.opacity).toBe('');
  });
});
