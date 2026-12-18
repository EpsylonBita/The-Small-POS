import React from 'react';
import { act, cleanup, render } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  resolvedTheme: 'dark' as 'dark' | 'light',
}));

vi.mock('react-i18next', async () => {
  const { useTranslationEn } = await import('../../../test/en-translate');
  const { default: i18next } = await import('i18next');
  const { Trans } = await vi.importActual<typeof import('react-i18next')>('react-i18next');
  const instance = i18next.createInstance();
  await instance.init({ lng: 'en', resources: { en: { translation: (await import('../../../../locales/en.json')).default } } });
  return {
    useTranslation: useTranslationEn,
    Trans: (props: React.ComponentProps<typeof Trans>) => <Trans {...props} i18n={instance} />,
    // `src/lib/i18n.ts` (pulled in via utils/format) registers this plugin at
    // import time; a no-op 3rd-party plugin keeps that side effect harmless.
    initReactI18next: { type: '3rdParty', init: () => {} },
  };
});

vi.mock('../../../contexts/theme-context', () => ({
  useTheme: () => ({
    theme: mocks.resolvedTheme,
    resolvedTheme: mocks.resolvedTheme,
    setTheme: () => {},
  }),
}));

vi.mock('../../../../lib', () => ({
  getBridge: () => ({
    customers: { lookupByPhone: vi.fn(async () => null) },
  }),
}));

vi.mock('../OrderStatusControls', () => ({
  OrderStatusControls: () => null,
}));

import OrderCard from '../OrderCard';
import { driverReturnTime } from '../../../types/driverReturn';
import { resetDriverAcceptance, setDriverAssignmentRead, tickDriverAcceptance } from '../../../features/delivery-dispatch/driver-acceptance-store';

it('shows live acceptance under the active order and colours the state words only', () => {
  vi.useFakeTimers();
  const received = new Date('2026-12-03T15:04:59Z');
  const order = makeOrder({
    status: 'out_for_delivery', supabase_id: 'remote-order', driver_id: 'driver', driver_name: 'Stelios',
  });
  const assignment = {
    order_id: 'remote-order', earning_id: 'earning', driver_staff_id: 'driver', staff_shift_id: 'shift',
    assigned_at: '2026-12-03T15:03:00Z', accepted_at: null, has_live_device: true,
  };
  const snapshot = {
    server_time: '2026-12-03T14:04:59Z', received_at_ms: received.getTime(), assignments: [assignment],
  };
  const firstSeen = new Date('2026-12-03T15:03:20Z');
  vi.setSystemTime(firstSeen);
  setDriverAssignmentRead({ ...snapshot, server_time: '2026-12-03T14:03:20Z', received_at_ms: firstSeen.getTime() });
  vi.setSystemTime(received);
  setDriverAssignmentRead(snapshot);
  const view = render(<OrderCard order={order} isSelected={false} onSelect={() => {}} />);
  expect(view.getByText('Waiting for acceptance · 1:59').parentElement?.textContent).toContain('Stelios');

  act(() => {
    vi.advanceTimersByTime(1000);
    tickDriverAcceptance();
  });
  const overdue = view.getByText('Not accepted');
  expect(overdue).toHaveClass('text-amber-800');
  expect(overdue.parentElement).not.toHaveClass('text-amber-800');
  expect(overdue.parentElement?.textContent).toBe('Not accepted · 2:00');

  const acceptedAt = '2026-12-03T14:05:00Z';
  act(() => setDriverAssignmentRead({ ...snapshot, assignments: [{ ...assignment, accepted_at: acceptedAt }] }));
  const accepted = view.getByText('Accepted');
  expect(accepted).toHaveClass('text-green-800');
  expect(accepted.parentElement?.textContent).toBe(`Accepted ${driverReturnTime(acceptedAt)}`);

  act(() => setDriverAssignmentRead({ ...snapshot, assignments: [{ ...assignment, has_live_device: false }] }));
  expect(view.queryByText('Accepted')).toBeNull();
  expect(view.queryByText('Stelios')).toBeNull();
});

it('shows the returned driver, reason and local time below the address until assigned or closed', () => {
  const returnedAt = '2026-11-26T14:24:00Z';
  const order = makeOrder({
    status: 'preparing',
    driver_return: { driver: 'Nikos', reason: 'wrong_assignment', returnedAt },
  });
  const card = (extra: Record<string, unknown> = {}) => (
    <OrderCard order={{ ...order, ...extra }} isSelected={false} onSelect={() => {}} />
  );
  const display = render(card());
  const text = `Returned · Nikos · Wrong assignment · ${driverReturnTime(returnedAt)}`;
  const line = display.getByText(text);
  expect(line.previousElementSibling?.textContent).toContain('Iliados 10');
  expect(line.className).toContain('text-amber-800');
  expect(line.className).not.toContain('rounded');

  display.rerender(card({ driver_id: 'another-driver' }));
  expect(display.queryByText(text)).toBeNull();
  display.rerender(card({ status: 'completed' }));
  expect(display.queryByText(text)).toBeNull();
});

describe('BOX sandbox order badge', () => {
  it.each([
    { plugin: 'box', is_test: true, integration_environment: 'production' },
    { plugin: 'box_gr', is_test: 1 },
    { platform: 'boxgr', integration_environment: 'sandbox' },
  ])('labels test orders explicitly: %j', (flags) => {
    const view = render(<OrderCard order={makeOrder(flags)} isSelected={false} onSelect={() => {}} />);
    expect(view.getByTestId('box-test-order-badge').textContent).toBe('TEST · SANDBOX');
  });

  it.each([{ plugin: 'box', is_test: false, integration_environment: 'production' }, { plugin: 'efood', is_test: true }])('does not label normal BOX production or other providers: %j', (flags) => {
    const view = render(<OrderCard order={makeOrder(flags)} isSelected={false} onSelect={() => {}} />);
    expect(view.queryByTestId('box-test-order-badge')).toBeNull();
  });
});

function minutesAgo(minutes: number): string {
  return new Date(Date.now() - minutes * 60_000).toISOString();
}

function makeOrder(overrides: Record<string, unknown> = {}) {
  return {
    id: 'ord-1',
    order_number: 'POS-20260818-0042',
    status: 'pending',
    order_type: 'delivery',
    customer_name: 'Maria',
    customer_phone: '',
    delivery_address: 'Iliados 10, Athens',
    total_amount_cents: 1250,
    created_at: minutesAgo(5),
    ...overrides,
  };
}

/** Render one card and hand back the root element's class string. */
function renderCardClasses(order: Record<string, unknown>): string {
  const { container } = render(
    <OrderCard order={order} isSelected={false} onSelect={() => {}} />,
  );
  const card = container.firstElementChild as HTMLElement | null;
  expect(card).not.toBeNull();
  return card!.className;
}

// RTL auto-cleanup is OFF in this repo's vitest setup (no `globals: true`) —
// clean up explicitly so cards don't pile up across tests.
afterEach(() => {
  cleanup();
  resetDriverAcceptance();
  vi.useRealTimers();
  mocks.resolvedTheme = 'dark';
});

describe('OrderCard glass layout', () => {
  it.each(['dark', 'light'] as const)('uses a static glass surface in %s mode', theme => {
    mocks.resolvedTheme = theme;
    const { container } = render(<OrderCard order={makeOrder()} isSelected={false} onSelect={() => {}} />);
    const card = container.firstElementChild!;
    expect(card).toHaveClass('order-card-glass');
    expect(card).toHaveAttribute('data-theme', theme);
    expect(card.className).not.toMatch(/backdrop-blur/);
  });

  it.each([
    ['Μυτιλήνης, 4, Περιστέρι, 12132', 'Μυτιλήνης 4'],
    ['Ermou 40, Athens 10563, Floor: Ground · Fl: Ground', 'Ermou 40'],
    ['Av. de la Gare 5, 1003 Lausanne', 'Av. de la Gare 5'],
    ['Αθηνάς 23Α Όροφος: 2', 'Αθηνάς 23Α'],
    ['Ερμού, 10563, Αθήνα', 'Ερμού'],
    [{ street: 'Rue du Lac', street_number: 7, city: 'Lausanne' }, 'Rue du Lac 7'],
  ] as const)('shows only the delivery street for %j', (address, expected) => {
    const order = makeOrder({ delivery_address: address, customer_phone: '123456789' });
    const view = render(<OrderCard order={order} isSelected={false} onSelect={() => {}} />);
    expect(view.getByTestId('order-card-address').textContent).toBe(expected);
    expect(view.container.textContent).not.toMatch(/Maria|123456789/);
    expect(view.queryByRole('button', { name: /maps/i })).toBeNull();
  });

  it.each([['wolt', 'Wolt'], ['efood', 'efood'], ['e_food', 'efood'], ['box', 'BOX']])(
    'places the transparent %s mark directly in the order identity', (plugin, label) => {
      const view = render(<OrderCard order={makeOrder({ plugin })} isSelected={false} onSelect={() => {}} />);
      const logo = view.getByRole('img', { name: label });
      expect(logo).toHaveClass('order-card-brand');
      expect(logo.parentElement).toHaveClass('order-card-identity');
      expect(logo.style.backgroundColor).toBe('');
      expect(view.getByTestId('order-card-address').textContent).toBe('Iliados 10');
    },
  );

  it('fills only the BOX carton, without a background tile or an image wrapper', () => {
    const view = render(<OrderCard order={makeOrder({ plugin: 'box' })} isSelected={false} onSelect={() => {}} />);
    const mark = view.getByRole('img', { name: 'BOX' });
    expect(mark.tagName).toBe('svg');
    expect(mark.parentElement).toHaveClass('order-card-identity');
    expect(mark.querySelector('rect, image')).toBeNull();
    expect(mark.querySelector('path')?.getAttribute('fill')).toMatch(/^url\(#/);
    expect(mark.querySelector('path[stroke]')).toHaveAttribute('fill', 'none');
  });

  it('recognizes web kiosk metadata and kiosk numbers without labelling ordinary web orders', () => {
    const card = (fields = {}) => (
      <OrderCard order={makeOrder({ order_type: 'pickup', platform: 'web', ...fields })} isSelected={false} onSelect={() => {}} />
    );
    const view = render(card({ ghost_metadata: { kiosk: { entryMode: 'pickup' } } }));
    expect(view.getByRole('img', { name: 'Kiosk' })).toHaveClass('order-card-brand');
    view.rerender(card({ order_number: 'K-0012' }));
    expect(view.getByRole('img', { name: 'Kiosk' })).toBeTruthy();
    view.rerender(card({ order_number: 'WEB-0002' }));
    expect(view.queryByRole('img', { name: 'Kiosk' })).toBeNull();
  });

  it.each(['card', 'cash'])('keeps pickup empty and shows the %s icon inline', method => {
    const order = makeOrder({
      order_type: 'pickup', customer_phone: '123456789',
      items: [{ name: 'Cappuccino' }], payment_method: method, payment_status: 'paid',
    });
    const view = render(<OrderCard order={order} isSelected={false} onSelect={() => {}} />);
    expect(view.queryByTestId('order-card-address')).toBeNull();
    expect(view.container.textContent).not.toMatch(/Maria|Iliados|123456789|Cappuccino/);
    const icon = view.getByRole('img', { name: method === 'card' ? 'Card' : 'Cash' });
    expect(icon.tagName).toBe('svg');
    expect(icon.parentElement).toHaveClass('order-card-method');
    expect(icon).toHaveClass(method === 'card' ? 'order-card-credit' : 'order-card-cash');
    expect(icon.parentElement?.textContent?.toLowerCase()).toBe(method);
  });
});

describe('OrderCard delivery urgency', () => {
  it('pulses finitely with a solid red edge and no red wash when a delivery is >40 minutes old', () => {
    const classes = renderCardClasses(
      makeOrder({ created_at: minutesAgo(45) }),
    );
    expect(classes).toContain('order-card-overdue-pulse');
    expect(classes).not.toContain('animate-pulse');
    // Wave ΣΤ2: the overdue meaning is the solid red border and left edge, not a coloured inset wash.
    expect(classes.match(/inset_/g)).toBeNull();
    expect(classes).toContain('border-red-600');
    expect(classes).toContain('border-l-red-500');
  });

  it('gives a fresh delivery no overdue treatment', () => {
    const classes = renderCardClasses(
      makeOrder({ created_at: minutesAgo(10) }),
    );
    expect(classes).not.toContain('order-card-overdue-pulse');
    expect(classes).not.toMatch(/inset_/);
  });

  it('never pulses a terminal (completed) delivery, however old', () => {
    const classes = renderCardClasses(
      makeOrder({ status: 'completed', created_at: minutesAgo(120) }),
    );
    expect(classes).not.toContain('order-card-overdue-pulse');
    expect(classes).not.toMatch(/inset_/);
  });
});
