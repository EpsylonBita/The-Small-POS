import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { Toaster, toast } from 'react-hot-toast';
import type { ComponentProps } from 'react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import en from '../../../../locales/en.json';
import { useOrderStore } from '../../../hooks/useOrderStore';
import { translateEn } from '../../../test/en-translate';
import type { Order } from '../../../types/orders';
import { DispatchOfferStrip } from '../DispatchOfferStrip';
import { DispatchPlanHost } from '../DispatchPlanHost';
import { DispatchReadyLine } from '../DispatchReadyLine';
import { assignDeliveryOrders } from '../driver-assignment-action';
import {
  resetDispatchPlan, setDispatchRead, setDispatchReadyState, useDispatchPlan,
  type DispatchRead, type ReadyState,
} from '../dispatch-plan-store';
import { notifyPlatformReadyWithDispatch } from '../dispatch-ready';

const native = vi.hoisted(() => ({
  invoke: vi.fn(), listen: vi.fn(), drivers: vi.fn(), lacks: false,
  assign: vi.fn(), reload: vi.fn(async () => {}),
}));
vi.mock('@tauri-apps/api/core', () => ({ invoke: native.invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: native.listen }));
vi.mock('../../../../lib', () => ({ getBridge: () => ({ drivers: { getActive: native.drivers } }) }));
vi.mock('../../../services/store-acquisitions', () => ({
  useStoreLacks: (get: () => boolean) => get(), storeLacksModule: () => native.lacks,
}));
vi.mock('../../../hooks/useResolvedPosIdentity', () => ({
  useResolvedPosIdentity: () => ({ organizationId: 'org', branchId: 'branch', terminalId: 'till', isReady: true }),
}));
vi.mock('../../../hooks/useOrderStore', async () => {
  const { create } = await import('zustand');
  return { useOrderStore: create(() => ({ orders: [] as Order[], loadOrders: native.reload, assignDriver: native.assign })) };
});
vi.mock('../../../components/modals/DriverAssignmentModal', () => ({
  DriverAssignmentModal: () => <div role="dialog">Driver picker</div>,
}));
vi.mock('react-i18next', async () => ({
  useTranslation: (await import('../../../test/en-translate')).useTranslationEn,
}));

const first = { id: 'local-1', supabase_id: 'server-1', orderNumber: '21', status: 'preparing',
  order_type: 'delivery', delivery_address: 'High Street 10, Zurich' } as Order;
const second = { ...first, id: 'local-2', supabase_id: 'server-2', orderNumber: '22' };
const platform = { ...first, plugin: 'efood', external_plugin_order_id: 'ep-1' };
const ownPlatform = { ...platform, ghost_metadata: { food_delivery: { delivery_provider: 'vendor_delivery' } } } as Order;
const instant = new Date('2026-12-16T12:25:00Z');
const copy = en.driverDispatch;
const events = new Map<string, (payload: unknown) => void>();
const emit = (name: string, payload: unknown) => act(() => events.get(name)?.(payload));
const flush = () => act(async () => {});
const advance = (ms: number) => act(() => vi.advanceTimersByTime(ms));
const noAction = async () => {};

function plan(mode: DispatchRead['mode'], orders = [first], accepted: string | null = null): DispatchRead {
  return {
    mode, received_at_ms: Date.now(), server_time: new Date().toISOString(),
    offers: [{ driver_staff_id: 'staff', reason: 'longest_waiting',
      orders: orders.map(order => ({ order_id: order.supabase_id!, accepted_at: accepted })) }],
    ready: orders.map((order, index) => ({
      order_id: order.supabase_id!, ready_at: new Date(instant.getTime() - (index ? 3 : 25) * 60_000).toISOString(), late: index === 0,
    })),
    waiting: [],
    queue: [{ staff_id: 'staff', since: new Date(instant.getTime() - 14 * 60_000).toISOString(), held: 0 }],
  };
}

function readyState(mode: ReadyState['mode'], ...orders: Order[]): ReadyState {
  return { mode, skipped: [], marks: orders.map(order => ({ order_id: order.id, ready_at: instant.toISOString(), source: 'button' })) };
}

function mountStrip(
  orders: Order[],
  onGive: ComponentProps<typeof DispatchOfferStrip>['onGive'] = vi.fn(noAction),
  onChooseDriver: ComponentProps<typeof DispatchOfferStrip>['onChooseDriver'] = vi.fn(),
) {
  return render(<><Toaster /><DispatchPlanHost enabled />
    <DispatchOfferStrip orders={orders} onGive={onGive} onChooseDriver={onChooseDriver} /></>);
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.setSystemTime(instant);
  vi.clearAllMocks();
  vi.stubGlobal('matchMedia', () => ({ matches: true }));
  native.lacks = false;
  native.invoke.mockResolvedValue(readyState('manual'));
  native.drivers.mockResolvedValue({ success: true, data: [{ id: 'staff', name: 'Nikos' }] });
  native.listen.mockImplementation(async (name: string, receive: (event: { payload: unknown }) => void) => {
    events.set(name, payload => receive({ payload }));
    return () => events.delete(name);
  });
  useOrderStore.setState({ orders: [first, second] });
});

afterEach(() => {
  cleanup();
  toast.remove();
  resetDispatchPlan();
  events.clear();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

it('gives one suggestion with the order, street, driver wait and lateness', async () => {
  const give = vi.fn(noAction);
  mountStrip([first], give); await flush();
  emit('driver_dispatch_read', plan('suggest')); await flush();
  expect(screen.getByText('Nikos')).toBeInTheDocument();
  expect(screen.getByText('waiting 14 minutes')).toBeInTheDocument();
  expect(screen.getByText('ready for 25 minutes')).toBeInTheDocument();
  expect(screen.getByText(/High Street 10/)).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: copy.give }));
  expect(give).toHaveBeenCalledExactlyOnceWith(['local-1'], 'staff');
  await flush();
});

it('names the driver only after every assignment is saved', async () => {
  let finish!: (success: boolean) => void;
  const pending = new Promise<boolean>(resolve => { finish = resolve; });
  const success = vi.spyOn(toast, 'success');
  const action = assignDeliveryOrders(['one'], 'staff', () => pending, native.reload, translateEn, undefined, 'Assigned to Nikos');
  expect(success).not.toHaveBeenCalled();
  finish(true);
  await action;
  expect(success).toHaveBeenCalledExactlyOnceWith('Assigned to Nikos');
  await assignDeliveryOrders(['two'], 'staff', async () => false, native.reload, translateEn, undefined, 'Assigned to Nikos');
  expect(success).toHaveBeenCalledTimes(1);
});

it('gives both once while the assignment is running and leaves the row available on failure', async () => {
  let finish!: (success: boolean) => void;
  const assignment = vi.fn<(orderId: string, staffId: string) => Promise<boolean>>()
    .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }))
    .mockResolvedValue(false);
  const give = vi.fn((ids: readonly string[], driver: string) =>
    assignDeliveryOrders(ids, driver, assignment, native.reload, translateEn));
  mountStrip([first, second], give); await flush();
  emit('driver_dispatch_read', plan('suggest', [first, second])); await flush();
  expect(screen.getByText(new RegExp(copy.nearby))).toBeInTheDocument();
  const button = screen.getByRole('button', { name: copy.giveBoth });
  act(() => { button.click(); button.click(); });
  expect(give).toHaveBeenCalledExactlyOnceWith(['local-1', 'local-2'], 'staff');
  expect(button).toBeDisabled();
  await act(async () => finish(false));
  expect(assignment.mock.calls).toEqual([['local-1', 'staff'], ['local-2', 'staff']]);
  expect(screen.getByText(en.orderDashboard.driverAssignFailed)).toBeInTheDocument();
  expect(button).toBeEnabled();
});

it('times an automatic offer across fresh reads, warns at two minutes, and shows acceptance', async () => {
  const choose = vi.fn();
  mountStrip([first, second], undefined, choose); await flush();
  emit('driver_dispatch_read', plan('auto', [first, second], instant.toISOString()));
  emit('driver_dispatch_read', { ...plan('auto', [first, second]), offers: [{
    driver_staff_id: 'staff', reason: 'longest_waiting', orders: [
      { order_id: 'server-1', accepted_at: null }, { order_id: 'server-2', accepted_at: instant.toISOString() },
    ],
  }] });
  await flush();
  expect(screen.getByText('at the store')).toBeInTheDocument();
  expect(screen.getByText(/Accepted at/)).toBeInTheDocument();
  expect(screen.getByText('Waiting for acceptance · 0:00')).toBeInTheDocument();
  for (let tick = 0; tick < 2; tick++) {
    advance(45_000);
    emit('driver_dispatch_read', plan('auto'));
  }
  advance(29_000);
  expect(screen.getByText('Waiting for acceptance · 1:59')).toBeInTheDocument();
  expect(screen.queryByText(/hasn.t accepted/)).toBeNull();
  advance(1_000);
  expect(screen.getByText('No acceptance · 2:00')).toHaveClass('bg-[#facc15]');
  expect(screen.getByText(/Nikos.*#21.*2 minutes/)).toBeInTheDocument();
  fireEvent.click(screen.getByRole('list', { name: copy.offers }).querySelector('button')!);
  expect(choose).toHaveBeenCalledExactlyOnceWith('local-1');
  emit('driver_dispatch_read', plan('auto', [first], new Date().toISOString()));
  expect(screen.getByText(/Accepted at/)).toBeInTheDocument();
  expect(screen.queryByText(/Nikos.*#21.*2 minutes/)).toBeNull();
});

it('expires offers after sixty seconds while retaining local marks and hides both in manual', async () => {
  native.invoke.mockResolvedValueOnce(readyState('suggest', first));
  render(<><DispatchPlanHost enabled /><DispatchOfferStrip orders={[first]} onGive={noAction} onChooseDriver={vi.fn()} />
    <DispatchReadyLine order={first} /></>); await flush();
  expect(native.invoke).toHaveBeenCalledExactlyOnceWith('dispatch_ready_state');
  expect(screen.getByText(/^Ready since/)).toBeInTheDocument();
  emit('driver_dispatch_read', plan('suggest')); await flush();
  expect(screen.getByRole('list', { name: copy.offers })).toBeInTheDocument();
  expect(screen.getByText(/Ready since.*Nikos/)).toBeInTheDocument();
  advance(60_000);
  expect(screen.queryByRole('list', { name: copy.offers })).toBeNull();
  expect(screen.getByText(/^Ready since/)).toBeInTheDocument();
  emit('driver_dispatch_read', plan('manual'));
  expect(screen.queryByRole('list', { name: copy.offers })).toBeNull();
  expect(screen.queryByText(/^Ready since/)).toBeNull();
});

it.each([
  platform,
  { ...first, external_platform_order_id: 'legacy-platform-order' },
  { ...platform, ghost_metadata: { food_delivery: { delivery_provider: 'platform_delivery' } } } as Order,
  { ...first, driver_id: 'already-assigned' },
])('leaves ineligible local orders out of the strip and the card line', order => {
  setDispatchReadyState(readyState('auto', order));
  setDispatchRead(plan('auto', [order]));
  render(<><DispatchReadyLine order={order} /><DispatchOfferStrip orders={[order]} onGive={noAction} onChooseDriver={vi.fn()} /></>);
  expect(screen.queryByRole('list', { name: copy.offers })).toBeNull();
  expect(screen.queryByText(/^Ready since/)).toBeNull();
});

it('shows the waiting reason on the card when the plan has no offer', () => {
  setDispatchReadyState(readyState('suggest', first));
  setDispatchRead({ ...plan('suggest'), offers: [], waiting: [{ order_id: 'server-1', reason: 'declined_by_all' }] });
  render(<><DispatchReadyLine order={first} /><DispatchOfferStrip orders={[first]} onGive={noAction} onChooseDriver={vi.fn()} /></>);
  const reason = (text: string) => screen.getByText(text);
  expect(reason('no driver took it').parentElement).toHaveTextContent(/^Ready since \d\d:\d\d · no driver took it$/);
  expect(reason('no driver took it')).toHaveClass('text-(--pos-s-warn-ink)');
  expect(screen.queryByRole('list', { name: copy.offers })).toBeNull();
  act(() => setDispatchRead({ ...plan('suggest'), offers: [], waiting: [{ order_id: 'server-1', reason: 'no_driver' }] }));
  expect(reason('no driver at the store').parentElement).toHaveTextContent(/^Ready since \d\d:\d\d · no driver at the store$/);
  expect(reason('no driver at the store')).toHaveClass('text-(--pos-s-warn-ink)');
  act(() => setDispatchRead({ ...plan('suggest'), offers: [], waiting: [{ order_id: 'server-1', reason: 'drivers_holding' }] }));
  expect(reason('the drivers already have orders')).toHaveClass('text-(--pos-s-warn-ink)');
});

it('does not start the dispatch readers on a till known to lack the module', async () => {
  native.lacks = true;
  mountStrip([first]); await flush();
  expect(native.invoke).not.toHaveBeenCalled();
  expect(native.listen).not.toHaveBeenCalled();
});

it('shows a refused pickup with its reason until staff dismisses it', async () => {
  mountStrip([first]); await flush();
  emit('driver_pickup_refused', { driver_name: 'Nikos', order_number: '#21', reason_code: 'PLATFORM_FLEET' });
  expect(screen.getByText(/Nikos picked up #21.*platform.s courier delivers it/)).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: en.driverAcceptance.dismiss }));
  expect(screen.queryByText(/Nikos picked up #21/)).toBeNull();
  emit('driver_pickup_refused', { driver_name: 'Nikos', order_number: '#21', reason_code: 'ORDER_CANCELLED' });
  expect(screen.queryByText(/Nikos picked up #21/)).toBeNull();
});

it('only marks a platform delivery once its existing Ready action succeeds', async () => {
  setDispatchReadyState(readyState('suggest'));
  native.invoke.mockResolvedValue(readyState('suggest', ownPlatform));
  const target = { order: ownPlatform, id: ownPlatform.id, displayNumber: '#21' };
  let finish!: (answer: { success: boolean }) => void;
  const work = notifyPlatformReadyWithDispatch([target], () => new Promise(resolve => { finish = resolve; }), vi.fn());
  expect(native.invoke).not.toHaveBeenCalled();
  finish({ success: true });
  await work;
  expect(native.invoke).toHaveBeenCalledExactlyOnceWith('dispatch_mark_ready', { orderIds: ['local-1'], ready: true, source: 'button' });
  expect(useDispatchPlan.getState().marks.has('local-1')).toBe(true);
  native.invoke.mockClear();
  setDispatchReadyState(readyState('suggest'));
  const failed = await notifyPlatformReadyWithDispatch([target], vi.fn().mockRejectedValue(new Error('platform error')), vi.fn());
  expect(failed.failedOrderNumber).toBe('#21');
  await notifyPlatformReadyWithDispatch([target], async () => ({ success: false, cancelled: true }), vi.fn());
  expect(native.invoke).not.toHaveBeenCalled();
});
