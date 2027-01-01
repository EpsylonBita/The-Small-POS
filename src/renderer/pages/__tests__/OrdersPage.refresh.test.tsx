import React from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import OrdersPage from '../OrdersPage';

const state = vi.hoisted(() => ({
  bridge: {
    orders: { getAll: vi.fn(), saveFromRemote: vi.fn(), getById: vi.fn() },
    sync: { fetchOrders: vi.fn() },
  },
  t: (key: string) => key,
  error: vi.fn(),
  listeners: new Map<string, () => void>(),
}));
vi.mock('../../../lib', () => ({
  getBridge: () => state.bridge,
  isBrowser: () => false,
  onEvent: (name: string, callback: () => void) => state.listeners.set(name, callback),
  offEvent: (name: string) => state.listeners.delete(name),
}));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: state.t }) }));
vi.mock('react-hot-toast', () => ({ toast: { error: state.error } }));
vi.mock('../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }));
vi.mock('../../utils/format', () => ({ formatCurrency: String, formatDateTime: String }));
vi.mock('../../contexts/module-context', () => ({ useOptionalModules: () => null }));
vi.mock('../../hooks/useReturnedOrderCancellation', () => ({ useReturnedOrderCancellation: () => ({ modal: null }) }));
vi.mock('../../components/ui/KitDateField', () => ({ KitDateField: () => null }));
vi.mock('../../hooks/useLocalPreparation', () => ({ useLocalPreparationSnapshot: () => ({}) }));
vi.mock('../../components/order/KitchenStageBadge', () => ({ selectActiveKitchenStage: () => null }));
vi.mock('../../components/modals/OrderDetailsModal', () => ({
  default: ({ isOpen, orderId, openPaymentOnMount }: any) =>
    isOpen ? <p>{openPaymentOnMount ? 'payment' : 'details'}-{orderId}</p> : null,
}));

const row = (id: string, customer: string) => ({
  id, order_number: id, customer_name: customer, created_at: '2026-09-01T08:00:00Z',
});
const local = [row('1', 'Alice'), row('2', 'Bruno')];
const pending = () => {
  let resolve!: (result: unknown) => void;
  const promise = new Promise(yes => { resolve = yes; });
  return { promise, resolve };
};
const renderPage = async () => {
  const view = render(<OrdersPage />);
  await act(async () => {});
  return view;
};
const search = (text: string) => fireEvent.change(screen.getByRole('textbox'), { target: { value: text } });

describe('Orders page live refresh', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    state.bridge.orders.getAll.mockReset().mockResolvedValue(local);
    state.bridge.orders.saveFromRemote.mockReset().mockResolvedValue({ success: true });
    state.bridge.sync.fetchOrders.mockReset().mockResolvedValue({ success: true, orders: [] });
  });
  afterEach(() => {
    cleanup();
    window.sessionStorage.clear();
    vi.useRealTimers();
  });

  it('filters immediately and only dispatches one read for a burst of input', async () => {
    await renderPage();
    const onCreated = state.listeners.get('order-created');
    expect(onCreated).toBeDefined();
    search('A');
    search('Al');
    search('Ali');
    expect(state.listeners.get('order-created')).toBe(onCreated);
    onCreated?.();
    expect(screen.getByText('Alice')).toBeTruthy();
    expect(screen.queryByText('Bruno')).toBeNull();
    await act(async () => { await vi.advanceTimersByTimeAsync(199); });
    expect(state.bridge.orders.getAll).toHaveBeenCalledTimes(1);
    await act(async () => { await vi.advanceTimersByTimeAsync(1); });
    expect(state.bridge.orders.getAll).toHaveBeenCalledTimes(2);
    expect(state.bridge.sync.fetchOrders).toHaveBeenCalledTimes(2);
    expect(state.bridge.sync.fetchOrders).toHaveBeenLastCalledWith({ search: 'Ali', offset: 0, limit: 500 });
    onCreated?.();
    await act(async () => { await vi.advanceTimersByTimeAsync(150); });
    expect(state.bridge.sync.fetchOrders).toHaveBeenCalledTimes(3);
    expect(state.bridge.sync.fetchOrders).toHaveBeenLastCalledWith({ search: 'Ali', offset: 0, limit: 500 });
    search('');
    await act(async () => {});
    expect(screen.getByText('Bruno')).toBeTruthy();
  });

  it('keeps search available while an empty SQLite read waits for the network', async () => {
    const remote = pending();
    state.bridge.orders.getAll.mockResolvedValueOnce([]);
    state.bridge.sync.fetchOrders.mockReturnValueOnce(remote.promise);
    await renderPage();
    expect(screen.getByRole('textbox')).toBeTruthy();
    expect(screen.getByRole('status')).toHaveTextContent('orders.loadingOrders');
    await act(async () => { remote.resolve({ success: true, orders: [] }); });
    expect(screen.getByText('orders.emptyTitle')).toBeTruthy();
  });

  it('ignores superseded remote replies before starting recovery and ignores late local reads', async () => {
    const first = pending();
    const slow = pending();
    state.bridge.sync.fetchOrders.mockReturnValueOnce(first.promise);
    await renderPage();
    state.bridge.orders.getAll.mockReturnValueOnce(slow.promise);
    search('Ali');
    await act(async () => { await vi.advanceTimersByTimeAsync(200); });
    search('Bru');
    await act(async () => { await vi.advanceTimersByTimeAsync(200); });
    await act(async () => {
      first.resolve({ success: true, orders: [row('8', 'Bruno stale')] });
      slow.resolve([row('9', 'Bruno stale')]);
    });
    expect(screen.getByText('Bruno')).toBeTruthy();
    expect(screen.queryByText('Bruno stale')).toBeNull();
    expect(state.bridge.sync.fetchOrders).toHaveBeenCalledTimes(2);
    expect(state.bridge.orders.saveFromRemote).not.toHaveBeenCalled();
    expect(state.error).not.toHaveBeenCalled();
  });

  it('keeps a 12 euro order excluded by native day recovery out of the list', async () => {
    const old = { ...row('3', 'Previous day'), total_amount: 12, is_closed: false };
    state.bridge.sync.fetchOrders.mockResolvedValueOnce({ success: true, orders: [old, row('4', 'Current day')] });
    state.bridge.orders.saveFromRemote.mockResolvedValueOnce({ success: true, ignored: true, reason: 'already_z_closed' });
    await renderPage();
    expect(screen.getByText('Current day')).toBeTruthy();
    expect(screen.queryByText('Previous day')).toBeNull();
    expect(screen.getByText('Alice')).toBeTruthy();
  });

  it('keeps unverified orders off the screen if local recovery stops', async () => {
    const old = { ...row('3', 'Previous day'), total_amount: 12, is_closed: false };
    state.bridge.sync.fetchOrders.mockResolvedValueOnce({ success: true, orders: [old, row('4', 'Unverified')] });
    state.bridge.orders.saveFromRemote.mockRejectedValueOnce(new Error('interrupted'));
    await renderPage();
    expect(screen.queryByText('Previous day')).toBeNull();
    expect(screen.queryByText('Unverified')).toBeNull();
    expect(screen.getByText('Alice')).toBeTruthy();
  });

  it('keeps native recovery ordered and suppresses auto-print for a current reply', async () => {
    const record = row('3', 'Emma');
    const save = pending();
    state.bridge.sync.fetchOrders.mockResolvedValueOnce({ success: true, orders: [record] });
    state.bridge.orders.saveFromRemote.mockReturnValueOnce(save.promise);
    await renderPage();
    expect(state.bridge.orders.saveFromRemote).toHaveBeenCalledWith({
      orderData: record, suppressAutoPrint: true, recoverySource: 'orders_page_admin_recovery',
    });
    expect(state.bridge.orders.getAll).toHaveBeenCalledTimes(1);
    await act(async () => { save.resolve({ success: true }); });
    expect(state.bridge.orders.getAll).toHaveBeenCalledTimes(2);
    expect(screen.getByText('Emma')).toBeTruthy();
  });

  it('does not strand a pending payment lookup when unrelated rows refresh', async () => {
    const lookup = pending();
    state.bridge.orders.getById.mockReturnValueOnce(lookup.promise);
    window.sessionStorage.setItem('pos-recovery-order-payment-target', JSON.stringify({ orderId: '99' }));
    await renderPage();
    state.listeners.get('order-created')?.();
    await act(async () => { await vi.advanceTimersByTimeAsync(150); });
    await act(async () => { lookup.resolve({ order: row('99', 'Morgan') }); });
    expect(state.bridge.orders.getById).toHaveBeenCalledTimes(1);
    expect(screen.getByText('payment-99')).toBeTruthy();
    expect(window.sessionStorage.getItem('pos-recovery-order-payment-target')).toBeNull();
  });

  it('clears both input and event timers on exit', async () => {
    const view = await renderPage();
    search('Bru');
    state.listeners.get('order-created')?.();
    view.unmount();
    await act(async () => { await vi.advanceTimersByTimeAsync(400); });
    expect(state.bridge.orders.getAll).toHaveBeenCalledTimes(1);
    expect(state.listeners.size).toBe(0);
  });
});
