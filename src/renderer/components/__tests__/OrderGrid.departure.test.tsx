import React from 'react';
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { Order } from '../../types/orders';
import OrderGrid from '../OrderGrid';

const store = vi.hoisted(() => ({
  orders: [] as Order[],
  filter: { status: 'all', orderType: 'all', searchTerm: '' },
  isLoading: false,
}));

vi.mock('../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'dark' }) }));
vi.mock('../../hooks/useOrderStore', () => ({ useOrderStore: () => store }));
vi.mock('../../utils/format', () => ({ formatCurrency: (value: number) => value + ' €' }));
vi.mock('../../hooks/useAcquiredModules', () => ({ useAcquiredModules: () => ({ hasTablesModule: true }) }));
vi.mock('../../hooks/useLocalPreparation', () => ({ useLocalPreparationSnapshot: () => null }));
vi.mock('../order/KitchenStageBadge', () => ({ selectActiveKitchenStage: () => null }));
vi.mock('../order/OrderCard', () => ({
  default: ({ order }: { order: Order }) => <div>{order.orderNumber}</div>,
}));
vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (_key: string, fallback: string) => fallback }),
}));

const originalAnimate = Object.getOwnPropertyDescriptor(Element.prototype, 'animate');
const animate = vi.fn((_frames: Keyframe[], _options: KeyframeAnimationOptions) =>
  Object.assign(new EventTarget(), { cancel: vi.fn(), finished: new Promise<void>(() => {}) }),
);
const falls = () => document.querySelectorAll<HTMLElement>('[data-order-fall]');
const order = (id: string, status: Order['status'] = 'ready') =>
  ({ id, orderNumber: id, status, orderType: 'pickup' } as Order);

function grid(orders: Order[], activeTab: 'orders' | 'delivered' = 'orders') {
  return (
    <OrderGrid
      activeTab={activeTab}
      orders={orders}
      selectedOrders={orders.filter(row => row.id !== 'Keep').map(row => row.id)}
      onToggleOrderSelection={vi.fn()}
    />
  );
}

beforeEach(() => {
  store.orders = [order('First'), order('Keep')];
  store.filter.searchTerm = '';
  store.isLoading = false;
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  Object.defineProperty(Element.prototype, 'animate', { configurable: true, value: animate });
  // Use the actual sibling order at measurement time, before and after React removes a row.
  vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
    const row = this.closest('.pos-enter');
    if (!row?.parentElement) return new DOMRect(24, 80, 720, 448);
    const index = Array.from(row.parentElement.children).indexOf(row);
    return new DOMRect(24, 80 + index * 90, 720, 78);
  });
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  if (originalAnimate) Object.defineProperty(Element.prototype, 'animate', originalAnimate);
  else Reflect.deleteProperty(Element.prototype, 'animate');
});

describe('active order departures', () => {
  it('uses the yellow selection and dark foreground for a selected repair', () => {
    render(<OrderGrid activeTab="orders" orders={[]} selectedOrders={[]} selectedRepairId="ticket"
      onToggleOrderSelection={vi.fn()} repairs={[{
        id: 'ticket', reference: '#1028', status: 'received', version: 1, updatedAt: '2026-12-10',
      }]} />);
    const card = screen.getByRole('button', { pressed: true });
    expect(card).toHaveClass('bg-(--pos-s-sel-bg)!', 'text-(--pos-s-sel-fg)!');
    expect(card.className).not.toMatch(/amber|orange|brown/);
  });

  it('selects a repair alongside a retail sale without routing it to the sale controls', () => {
    const selectSale = vi.fn();
    const selectRepair = vi.fn();
    render(<OrderGrid activeTab="orders" orders={[order('Retail')]} selectedOrders={[]}
      onToggleOrderSelection={selectSale} onSelectRepair={selectRepair}
      repairs={[{
        id: 'ticket', reference: '#1028', status: 'ready', version: 4,
        device: 'Samsung Galaxy A54', updatedAt: '2026-12-10',
      }]} />);
    expect(screen.getByText('Retail')).toBeInTheDocument();
    screen.getByText('Samsung Galaxy A54').click();
    expect(selectRepair).toHaveBeenCalledExactlyOnceWith('ticket');
    expect(selectSale).not.toHaveBeenCalled();
  });

  it('keeps a repair alone in Active and opens its ID directly, without a sale selection', () => {
    const select = vi.fn();
    const navigate = vi.fn();
    window.addEventListener('pos:navigate-view', navigate);
    try {
      const { container } = render(<OrderGrid activeTab="orders" orders={[]} selectedOrders={[]}
        onToggleOrderSelection={select} repairs={[{
          id: 'ticket', reference: '#1028', status: 'waiting_customer_approval', version: 3,
          device: 'Samsung Galaxy A54', updatedAt: '2026-12-21', price: { total: 100, currency: 'EUR' },
        }]} />);
      expect(container.querySelector('[data-empty-orders-pip]')).toBeNull();
      expect(screen.getByText('100 €')).toBeInTheDocument();
      screen.getByText('Samsung Galaxy A54').click();
      expect(navigate.mock.calls[0][0].detail).toEqual({ view: 'repairs', repairId: 'ticket' });
      expect(select).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener('pos:navigate-view', navigate);
    }
  });

  it('preserves an empty lane through refresh but waits for the first result before showing Pip', () => {
    store.orders = [];
    store.isLoading = true;
    const { container, rerender } = render(grid([]));
    const actor = () => container.querySelector('[data-empty-orders-pip]');
    expect(actor()).toBeNull();

    store.isLoading = false;
    rerender(grid([]));
    const waiting = actor();
    expect(waiting).toBeInTheDocument();
    store.isLoading = true;
    rerender(grid([]));
    expect(actor()).toBe(waiting);

    store.orders = [order('Just arrived')];
    rerender(grid(store.orders));
    expect(screen.getByText('Just arrived')).toBeInTheDocument();
    expect(container.querySelector('[data-orders-empty]')).toBeNull();
  });

  it('preserves populated rows while a status request is loading, then lifts the same survivor', () => {
    const { rerender, unmount } = render(grid(store.orders));
    const survivor = screen.getByText('Keep').closest('.pos-enter');
    const first = screen.getByText('First');
    store.isLoading = true;
    rerender(grid([...store.orders]));
    expect(screen.getByText('First')).toBe(first);
    expect(falls()).toHaveLength(0);

    store.isLoading = false;
    store.orders = [order('First', 'completed'), order('Keep')];
    rerender(grid(store.orders.slice(1)));
    expect(falls()).toHaveLength(1);
    expect(falls()[0]).toHaveTextContent('First');
    expect(screen.getByText('Keep').closest('.pos-enter')).toBe(survivor);
    expect(animate.mock.contexts).toContain(survivor);
    unmount();
    expect(falls()).toHaveLength(0);
  });

  it('drops only visible departures, including when the last active rows leave', () => {
    const statuses = ['completed', 'delivered', 'out_for_delivery', 'cancelled', 'completed', 'delivered'] as const;
    store.orders = statuses.map((_, index) => order('Ticket ' + index));
    const { rerender } = render(grid(store.orders));
    store.orders = statuses.map((status, index) => order('Ticket ' + index, status));
    rerender(grid([]));
    expect(document.querySelector('[data-orders-empty]')).toBeInTheDocument();
    expect(Array.from(falls(), el => el.textContent).sort()).toEqual([
      'Ticket 0', 'Ticket 1', 'Ticket 2', 'Ticket 3', 'Ticket 4',
    ]);
  });

  it('does not dismiss an order hidden by a text filter while its status is still ready', () => {
    const { rerender } = render(grid(store.orders));
    store.filter.searchTerm = 'Keep';
    rerender(grid(store.orders.slice(1)));
    expect(screen.queryByText('First')).not.toBeInTheDocument();
    expect(falls()).toHaveLength(0);
  });

  it('leaves a tab switch to the panel transition', () => {
    const { rerender } = render(grid(store.orders));
    store.orders = [order('First', 'completed'), order('Keep')];
    rerender(grid([order('History', 'delivered')], 'delivered'));
    expect(screen.getByText('History')).toBeInTheDocument();
    expect(falls()).toHaveLength(0);
  });

  it('ignores history rows retained for one render on returning to the active tab', () => {
    const history = [order('History', 'delivered')];
    store.orders = [...history, order('Keep')];
    const { rerender } = render(grid(history, 'delivered'));
    rerender(grid(history));
    rerender(grid(store.orders.slice(1)));
    expect(falls()).toHaveLength(0);
    expect(animate).not.toHaveBeenCalled();
  });

  it('lifts rows from below the fold and retains the selected order that stayed ready', () => {
    store.orders = Array.from({ length: 7 }, (_, i) => order('Ticket ' + i));
    const { rerender } = render(grid(store.orders));
    const entering = screen.getByText('Ticket 5').closest('.pos-enter');
    store.orders = [order('Ticket 0', 'cancelled'), ...store.orders.slice(1)];
    rerender(grid(store.orders.slice(1)));
    expect(falls()).toHaveLength(1);
    expect(falls()[0]).toHaveTextContent('Ticket 0');
    expect(screen.getByText('Ticket 1')).toBeInTheDocument();
    expect(animate.mock.contexts).toContain(entering);
  });

  it('updates the active lane without a fall or lift when reduced motion is requested', () => {
    vi.stubGlobal('matchMedia', () => ({ matches: true }));
    const { rerender } = render(grid(store.orders));
    store.orders = [order('First', 'delivered'), order('Keep')];
    rerender(grid(store.orders.slice(1)));
    expect(screen.queryByText('First')).not.toBeInTheDocument();
    expect(screen.getByText('Keep')).toBeInTheDocument();
    expect(falls()).toHaveLength(0);
    expect(animate).not.toHaveBeenCalled();
  });
});
