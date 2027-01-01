import React from 'react';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import NavigationSidebar from '../NavigationSidebar';
import { CashierGateContext, CashierWaiterContext } from '../../contexts/cashier-gate-context';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }));
vi.mock('../../contexts/shift-context', () => ({ useShift: () => ({ staff: null, isShiftActive: false }) }));
vi.mock('../../contexts/module-context', () => {
  const navigationModules = [{ module: { id: 'orders', name: 'Orders', icon: 'ClipboardList', category: 'core' }, isLocked: false }];
  return { useModules: () => ({ isLoading: false, navigationModules }) };
});
vi.mock('../../hooks/useEfoodPartner', () => ({ useEfoodPartner: () => ({ available: false }) }));
vi.mock('../modals/UpgradePromptModal', () => ({ default: () => null }));
afterEach(cleanup);

describe('real sidebar cashier-day admission', () => {
  it.each([false, true])('uses the main day while preserving waiter personal check-in (waiter=%s)', waiter => {
    const onViewChange = vi.fn();
    const onStartShift = vi.fn();
    render(<CashierWaiterContext.Provider value={waiter}>
      <CashierGateContext.Provider value={false}>
        <NavigationSidebar currentView="dashboard" onViewChange={onViewChange} onLogout={() => {}} onStartShift={onStartShift} />
      </CashierGateContext.Provider>
    </CashierWaiterContext.Provider>);
    fireEvent.click(screen.getByRole('button', { name: 'navigation.menu.orders' }));
    if (waiter) {
      expect(onStartShift).toHaveBeenCalledOnce();
      expect(onViewChange).not.toHaveBeenCalled();
    } else {
      expect(onViewChange).toHaveBeenCalledWith('orders');
      expect(onStartShift).not.toHaveBeenCalled();
    }
  });

  it('opens Z for the verified main day without triggering a duplicate personal check-in', () => {
    const onStartShift = vi.fn();
    const onOpenZReport = vi.fn();
    render(<CashierGateContext.Provider value={false}>
      <NavigationSidebar currentView="dashboard" onViewChange={() => {}} onLogout={() => {}} onStartShift={onStartShift} onOpenZReport={onOpenZReport} />
    </CashierGateContext.Provider>);
    fireEvent.click(screen.getByRole('button', { name: 'navigation.zReport' }));
    expect(onOpenZReport).toHaveBeenCalledOnce();
    expect(onStartShift).not.toHaveBeenCalled();
  });

  // Founder rule R6 (13/10/2026, field incident): with nobody on shift and no pending Z,
  // the Z button opened the check-in, and the shift started there survived the Z.
  it.each([
    { locked: true, pending: false },
    { locked: true, pending: true },
    { locked: false, pending: false },
  ])('opens the Z, never the check-in (locked=$locked, pending=$pending)', ({ locked, pending }) => {
    const onStartShift = vi.fn();
    const onOpenZReport = vi.fn();
    render(<CashierGateContext.Provider value={locked}>
      <NavigationSidebar currentView="dashboard" onViewChange={() => {}} onLogout={() => {}}
        onStartShift={onStartShift} onOpenZReport={onOpenZReport} hasPendingLocalSubmit={pending} />
    </CashierGateContext.Provider>);
    fireEvent.click(screen.getByRole('button', { name: 'navigation.zReport' }));
    expect(onOpenZReport).toHaveBeenCalledOnce();
    expect(onStartShift).not.toHaveBeenCalled();
  });
});

describe('glass sidebar controls', () => {
  it('scrolls only the list to reveal the selected module after a height change', () => {
    const { container } = render(<NavigationSidebar currentView="orders" onViewChange={vi.fn()} onLogout={vi.fn()} />);
    const rail = container.querySelector<HTMLElement>('.pos-nav-rail')!;
    const list = container.querySelector<HTMLElement>('[data-navigation-module-scroll]')!;
    const selected = list.querySelector<HTMLElement>('[aria-current="page"]')!;
    Object.defineProperty(rail, 'clientHeight', { value: 460 });
    list.scrollTop = 0;
    vi.spyOn(list, 'getBoundingClientRect').mockReturnValue(new DOMRect(10, 72, 72, 240));
    vi.spyOn(selected, 'getBoundingClientRect').mockImplementation(() => new DOMRect(24, 360 - list.scrollTop, 44, 44));

    fireEvent(window, new Event('resize'));
    expect(list.scrollTop).toBe(100);
    expect(rail.scrollTop).toBe(0);
  });

  it('keeps the clock and utility controls outside the scrolling current route', () => {
    const onStartShift = vi.fn();
    const onOpenSettings = vi.fn();
    const onLogout = vi.fn();
    const props = { onStartShift, onOpenSettings, onLogout, onViewChange: vi.fn() };
    const { container, rerender } = render(<NavigationSidebar currentView="orders" {...props} />);
    const scroll = container.querySelector('[data-navigation-module-scroll]')!;
    const clock = screen.getByTestId('check-in-btn');
    const actions = container.querySelector('[data-navigation-utility-actions]')!;
    expect(clock.querySelector('.shift-dial')).toBeInTheDocument();
    expect(scroll).not.toContainElement(clock);
    expect(scroll).not.toContainElement(actions);
    expect(scroll.querySelectorAll('[aria-current="page"]')).toHaveLength(1);
    expect([...actions.querySelectorAll('button')].map(button => button.getAttribute('aria-label')))
      .toEqual(['navigation.zReport', 'navigation.settings', 'navigation.logout']);

    fireEvent.click(clock);
    fireEvent.click(screen.getByRole('button', { name: 'navigation.settings' }));
    fireEvent.click(screen.getByRole('button', { name: 'navigation.logout' }));
    expect(onStartShift).toHaveBeenCalledOnce();
    expect(onOpenSettings).toHaveBeenCalledOnce();
    expect(onLogout).toHaveBeenCalledOnce();
    expect(props.onViewChange).not.toHaveBeenCalled();

    rerender(<NavigationSidebar currentView="dashboard" isZReportOpen {...props} />);
    expect(scroll.querySelector('[aria-current]')).toBeNull();
    expect(screen.getByRole('button', { name: 'navigation.zReport' })).toHaveAttribute('aria-expanded', 'true');
  });
});
