import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { Toaster, toast } from 'react-hot-toast';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { ComponentProps, ReactNode } from 'react';
import { DriverAcceptanceNoticeManager } from '../DriverAcceptanceNoticeManager';
import { useOrderStore } from '../../../hooks/useOrderStore';
import type { Order } from '../../../types/orders';
import type { AssignmentRead, DriverAssignment } from '../../../features/delivery-dispatch/driver-acceptance';
import { useDriverAcceptance } from '../../../features/delivery-dispatch/driver-acceptance-store';
import el from '../../../../locales/el.json';

const mocks = vi.hoisted(() => ({
  listen: vi.fn(),
  unlisten: vi.fn(),
  loadOrders: vi.fn(async () => {}),
  changeDriver: vi.fn(async () => ({ success: true, data: { driverName: 'Νίκος Π.' } })),
  confirm: vi.fn(async ({ action }: { action: () => Promise<unknown> }) => action()),
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: mocks.listen }));
vi.mock('../../../hooks/useOrderStore', async () => {
  const { create } = await import('zustand');
  return { useOrderStore: create(() => ({ orders: [], loadOrders: mocks.loadOrders })) };
});
vi.mock('../../../hooks/usePrivilegedActionConfirmation', () => ({
  usePrivilegedActionConfirmation: () => ({ runWithPrivilegedConfirmation: mocks.confirm, confirmationModal: null }),
}));
vi.mock('../../../../lib', () => ({
  getBridge: () => ({
    orders: { changeDriver: mocks.changeDriver },
    terminalConfig: { getBranchId: async () => 'branch' },
    drivers: { getActive: async () => [{ id: 'driver', name: 'Στέλιος Δ.' }, { id: 'other', name: 'Νίκος Π.' }] },
  }),
}));
vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ isOpen, title, children }: { isOpen: boolean; title: string; children: ReactNode }) =>
    isOpen ? <div role="dialog" aria-label={title}>{children}</div> : null,
}));
vi.mock('react-i18next', async () => {
  const { default: i18next } = await import('i18next');
  const instance = i18next.createInstance();
  await instance.init({ lng: 'el', resources: { el: { translation: (await import('../../../../locales/el.json')).default } } });
  return { useTranslation: () => ({ t: instance.t, i18n: instance }) };
});

const order = {
  id: 'local-order', supabase_id: 'remote-order', order_number: '53', order_type: 'delivery',
  driver_id: 'driver', driver_name: 'Στέλιος Δ.', status: 'delivered',
} as Order;
const assignment: DriverAssignment = {
  order_id: 'remote-order', earning_id: 'earning', driver_staff_id: 'driver', staff_shift_id: 'shift',
  assigned_at: '2026-12-03T15:03:00Z', accepted_at: null, has_live_device: true,
};
const copy = el.driverAcceptance;
const message = 'Ο Στέλιος Δ. δεν έχει αποδεχτεί την #53 εδώ και 2 λεπτά. Πάρτε τον τηλέφωνο ή δώστε την σε άλλον.';
const mount = (props: ComponentProps<typeof DriverAcceptanceNoticeManager> = { enabled: true }) =>
  render(<><Toaster /><DriverAcceptanceNoticeManager {...props} /></>);
const publish = (assignments: DriverAssignment[] | null = [assignment]) => {
  const receive = mocks.listen.mock.calls[0][1] as (event: { payload: AssignmentRead | null }) => void;
  act(() => receive({ payload: assignments && {
    server_time: new Date(Date.now() - 3_600_000).toISOString(), received_at_ms: Date.now(), assignments,
  } }));
};
const advance = (ms: number) => act(() => vi.advanceTimersByTime(ms));
const approachNotice = () => {
  publish();
  advance(50_000);
  publish();
  advance(49_000);
};
const showNotice = () => {
  approachNotice();
  advance(1000);
};

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal('matchMedia', vi.fn(() => ({ matches: true })));
  vi.setSystemTime(new Date('2026-12-03T15:03:20Z'));
  mocks.listen.mockResolvedValue(mocks.unlisten);
  useOrderStore.setState({ orders: [order] });
});
afterEach(() => {
  cleanup();
  toast.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it('shows the notice once at the two-minute mark and remembers OK for the assignment pair', () => {
  mount();
  expect(mocks.listen).toHaveBeenCalledWith('driver_assignments_read', expect.any(Function));
  approachNotice();
  expect(screen.queryByText(message)).toBeNull();
  advance(1000);
  expect(screen.getByText(message)).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: copy.dismiss }));
  expect(screen.queryByText(message)).toBeNull();
  publish();
  expect(screen.queryByText(message)).toBeNull();
  expect(mocks.changeDriver).not.toHaveBeenCalled();
});

it('opens the existing change-driver picker for the order and uses its existing approval flow', async () => {
  mount();
  showNotice();
  await act(async () => { fireEvent.click(screen.getByRole('button', { name: copy.changeDriver })); });
  expect(screen.queryByText(message)).toBeNull();
  expect(screen.getByRole('dialog', { name: el.modals.driverAssignment.changeTitle })).toBeInTheDocument();
  expect(screen.getByTestId('driver-option-driver')).toBeDisabled();
  expect(mocks.changeDriver).not.toHaveBeenCalled();
  await act(async () => { fireEvent.click(screen.getByTestId('driver-option-other')); });
  expect(mocks.confirm).toHaveBeenCalledWith(expect.objectContaining({ scope: 'cash_drawer_control' }));
  expect(mocks.changeDriver).toHaveBeenCalledExactlyOnceWith({ orderId: 'local-order', driverId: 'other' });
  expect(mocks.loadOrders).toHaveBeenCalledOnce();
});

it.each([
  ['acceptance', [{ ...assignment, accepted_at: '2026-12-03T14:05:01Z' }]],
  ['delivery or return', []],
  ['a failed read', null],
] as const)('removes an open notice on %s', (_, next) => {
  mount();
  showNotice();
  expect(screen.getByText(message)).toBeInTheDocument();
  publish(next === null ? null : [...next]);
  expect(screen.queryByText(message)).toBeNull();
});

it('removes an open notice as soon as the local order names a different driver', () => {
  mount();
  showNotice();
  expect(screen.getByText(message)).toBeInTheDocument();
  act(() => useOrderStore.setState({ orders: [{ ...order, driver_id: 'other' }] }));
  expect(screen.queryByText(message)).toBeNull();
});

it('waits 90 seconds from the first post-restart read of a late assignment', () => {
  mount();
  const old = { ...assignment, assigned_at: '2026-12-03T14:45:00Z' };
  publish([old]);
  expect(screen.queryByText(message)).toBeNull();
  advance(45_000);
  publish(null);
  publish([old]);
  advance(44_999);
  expect(screen.queryByText(message)).toBeNull();
  advance(1);
  expect(screen.getByText(message)).toBeInTheDocument();
});

it.each([false, true])('starts a fresh notice on the same earning for a new driver (prior dismissal: %s)', dismissed => {
  mount();
  showNotice();
  expect(screen.getByText(message)).toBeInTheDocument();
  if (dismissed) fireEvent.click(screen.getByRole('button', { name: copy.dismiss }));

  const reassigned = { ...assignment, driver_staff_id: 'other', staff_shift_id: 'other-shift' };
  const newName = 'Νίκος Π.';
  const newMessage = message.replace(order.driver_name!, newName);
  act(() => useOrderStore.setState({ orders: [{ ...order, driver_id: 'other', driver_name: newName }] }));
  publish([reassigned]);
  expect(screen.queryByText(message)).toBeNull();
  expect(screen.queryByText(newMessage)).toBeNull();
  advance(45_000);
  publish([reassigned]);
  advance(44_999);
  expect(screen.queryByText(newMessage)).toBeNull();
  advance(1);
  expect(screen.getByText(newMessage)).toBeInTheDocument();
});

it('clears the visible state and open notice when the last successful read gets too old', () => {
  mount();
  showNotice();
  publish();
  advance(60_000);
  expect(useDriverAcceptance.getState().states.byAssignment.size).toBe(1);
  expect(screen.getByText(message)).toBeInTheDocument();
  advance(1);
  expect(useDriverAcceptance.getState().states.byAssignment.size).toBe(0);
  expect(screen.queryByText(message)).toBeNull();
});

it('does not announce a waiting assignment after its only read expires', () => {
  mount();
  publish([{ ...assignment, assigned_at: '2026-12-03T14:45:00Z' }]);
  advance(90_000);
  expect(useDriverAcceptance.getState().states.byAssignment.size).toBe(0);
  expect(screen.queryByText(message)).toBeNull();
});
