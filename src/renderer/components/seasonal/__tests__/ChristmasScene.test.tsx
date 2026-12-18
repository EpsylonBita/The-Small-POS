import React from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { UtilityRail } from '../../UtilityRail';
import { useSeasonalTheme } from '../../../services/seasonalTheme';
import { collectSurfaces, rimAt } from '../snowbanks';

vi.mock('../../SyncStatusIndicator', () => ({ SyncStatusIndicator: () => null }));
vi.mock('../../../contexts/theme-context', () => ({
  useTheme: () => ({ resolvedTheme: 'dark', setTheme: vi.fn() }),
}));
vi.mock('../../../contexts/cashier-gate-context', () => ({ useCashierOperationsLocked: () => false }));
vi.mock('react-i18next', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react-i18next')>()),
  useTranslation: () => ({ t: (key: string) => key }),
}));
const fx = vi.hoisted(() => ({ dispose: vi.fn(), setDay: vi.fn() }));
vi.mock('../winterScene', () => ({ mountWinter: () => fx }));
afterEach(() => {
  cleanup();
  useSeasonalTheme.getState().setChristmasEnabled(false);
  localStorage.removeItem('pos-seasonal-theme-christmas');
  vi.clearAllMocks();
});
describe('Christmas ornament in the signed-in till', () => {
  it('shows only after opt-in, and owns one noninteractive scene until disabled', async () => {
    const { container, unmount } = render(<UtilityRail />);
    const get = () => container.querySelector('.winter-toggle');
    expect(get()).toBeNull();
    act(() => useSeasonalTheme.getState().setChristmasEnabled(true));
    expect(container.querySelector('canvas')).toBeNull();
    const button = screen.getByRole('button', { name: 'seasonalThemes.christmas.activate' });
    expect(button.closest('[data-utility-rail]')).not.toBeNull();
    fireEvent.click(button);
    await waitFor(() => expect(container.querySelector('.pos-winter-sky')).not.toBeNull());
    expect(container.querySelectorAll('.pos-winter-snow[aria-hidden="true"]')).toHaveLength(1);
    expect(button.getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(button);
    expect(container.querySelector('canvas')).toBeNull();
    expect(fx.dispose).toHaveBeenCalledTimes(1);
    fireEvent.click(button);
    act(() => useSeasonalTheme.getState().setChristmasEnabled(false));
    expect(get()).toBeNull();
    expect(container.querySelector('canvas')).toBeNull();
    act(() => useSeasonalTheme.getState().setChristmasEnabled(true));
    fireEvent.click(get()!);
    unmount();
    expect(useSeasonalTheme.getState().christmasActive).toBe(false);
    expect(useSeasonalTheme.getState().christmasEnabled).toBe(true);
  });
  it('tracks both rounded ends and excludes scrolled-out cards and the title bar', () => {
    const host = document.createElement('div');
    host.innerHTML =
      '<div class="pos-nav-glass"></div><div class="pos-utility-glass"></div><div class="order-grid-stage"><div class="order-card-glass"></div></div>';
    const mock = (selector: string, top: number, left: number, width: number, height: number) => {
      const el = host.querySelector<HTMLElement>(selector)!;
      el.style.borderTopLeftRadius = '36px';
      el.getBoundingClientRect = () => new DOMRect(left, top, width, height);
    };
    mock('.pos-nav-glass', 75, 10, 82, 450);
    mock('.pos-utility-glass', 315, 1000, 80, 190);
    mock('.order-grid-stage', 220, 140, 740, 360);
    mock('.order-card-glass', 600, 140, 740, 80);
    const decks = collectSurfaces(host, new DOMRect(0, 32, 1120, 760));
    expect(decks).toHaveLength(2);
    expect(decks.map((d) => d.top)).toEqual([43, 283]);
    for (const d of decks) {
      expect(rimAt(d, d.left)).toBe(d.top + 36);
      expect(rimAt(d, d.right)).toBe(d.top + 36);
      expect(rimAt(d, (d.left + d.right) / 2)).toBe(d.top);
    }
  });
});
