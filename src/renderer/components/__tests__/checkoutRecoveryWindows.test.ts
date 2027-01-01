import { readFileSync } from 'node:fs';
import ts from 'typescript';
import { expect, it, vi } from 'vitest';

const source = (file: string) => readFileSync('src/renderer/' + file + '.tsx', 'utf8');
const dashboard = source('components/OrderDashboard');
const run = (code: string, deps: Record<string, unknown>) =>
  new Function(...Object.keys(deps), ts.transpile(code, { target: ts.ScriptTarget.ES2022 }))(...Object.values(deps));

it('drops the table when Add items cannot find the linked order', () => {
  const code = dashboard.slice(dashboard.indexOf('const handleTableCheckAddItems'), dashboard.indexOf('// Handle menu modal close', dashboard.indexOf('const handleTableCheckAddItems')));
  let selected: unknown = { id: 't' };
  run(code + 'handleTableCheckAddItems({id: "t"}, 1, {active_order_id: "remote"});', {
    orders: [], useCallback: (cb: unknown) => cb, silentRefresh: vi.fn(), t: vi.fn(), handleTableNewOrder: vi.fn(),
    setSelectedTable: (value: unknown) => { selected = value; }, setShowTableCheckManager: vi.fn(),
    setTableGuestCount: vi.fn(), toast: { error: vi.fn() },
  });
  expect(selected).toBeNull();
});

it('clears the initial housekeeping error after a successful silent refresh', async () => {
  const view = source('pages/verticals/hotel/HousekeepingView');
  const code = view.slice(view.indexOf('const fetchTasks ='), view.indexOf('  useEffect(', view.indexOf('const fetchTasks =')));
  let error: unknown;
  const setTasks = vi.fn();
  const fetchTasks = run(code + 'return fetchTasks;', {
    useCallback: (cb: unknown) => cb, setIsLoading: vi.fn(), setError: (e: unknown) => { error = e; },
    setTasks, t: vi.fn(() => 'offline'), toast: { error: vi.fn() }, isBrowser: () => true,
    posApiGet: vi.fn().mockResolvedValueOnce({ success: false, error: 'offline' })
      .mockResolvedValueOnce({ success: true, data: { success: true, tasks: [{ id: 'task' }] } }),
    applyHousekeepingStatusOverrides: (tasks: unknown) => ({ tasks, resolved: [] }),
    statusOverridesRef: {}, tasksRef: {},
  });
  await fetchTasks();
  expect(error).toBeTruthy();
  await fetchTasks({ silent: true });
  expect(setTasks).toHaveBeenCalledWith([{ id: 'task' }]);
  expect(error).toBeNull();
});

it.each([
  ['ORDER_VERSION_CONFLICT', 'checkoutRecovery.editRefused'],
  ['ORDER_HEADER_SYNC_REQUIRED', 'giftCardCheckout.refusal.unsynced'],
])('gives localized customer correction guidance for %s', async (codeName, key) => {
  const code = dashboard.slice(dashboard.indexOf('const handleCustomerInfoSave ='), dashboard.indexOf('const handleEditCustomerClose ='));
  const error = vi.fn();
  await run(code + 'return handleCustomerInfoSave({});', {
    editCustomerOrderIds: ['a'], editCustomerOriginals: { current: { a: {} } }, editCustomerSnapshot: {},
    customerInfoEditUpdate: () => ({ deliveryNotes: 'Call' }), t: (key: string) => key, toast: { error }, loadOrders: vi.fn(),
    bridge: { orders: { updateCustomerInfo: async () => { throw new Error(codeName); } } },
    editRefusalMessageKey: () => 'editFailed',
  });
  expect(error).toHaveBeenCalledWith(key);
});

it('gathers every customer patch before one native save', async () => {
  const code = dashboard.slice(dashboard.indexOf('const handleCustomerInfoSave ='), dashboard.indexOf('const handleEditCustomerClose ='));
  const updateCustomerInfo = vi.fn(async () => ({ success: false }));
  await run(code + 'return handleCustomerInfoSave({});', {
    editCustomerOrderIds: ['a', 'b'], editCustomerOriginals: { current: { a: {}, b: {} } }, editCustomerSnapshot: {},
    customerInfoEditUpdate: () => ({ deliveryNotes: 'Call' }), t: (key: string) => key, toast: { error: vi.fn() },
    loadOrders: vi.fn(), bridge: { orders: { updateCustomerInfo } }, editRefusalMessageKey: () => 'editFailed',
  });
  expect(updateCustomerInfo).toHaveBeenCalledWith({ updates: [
    { orderId: 'a', deliveryNotes: 'Call' }, { orderId: 'b', deliveryNotes: 'Call' },
  ] });
});

it('skips a target that already has the new destination', async () => {
  const code = dashboard.slice(dashboard.indexOf('const handleCustomerInfoSave ='), dashboard.indexOf('const handleEditCustomerClose ='));
  const updateCustomerInfo = vi.fn(async () => ({ success: false }));
  await run(code + 'return handleCustomerInfoSave({});', {
    editCustomerOrderIds: ['a', 'b'], editCustomerOriginals: { current: { a: { changed: true }, b: {} } }, editCustomerSnapshot: {},
    customerInfoEditUpdate: (_info: unknown, row: any) => row.changed ? { deliveryPostalCode: '101' } : { expectedVersion: 5 },
    t: (key: string) => key, toast: { error: vi.fn() }, loadOrders: vi.fn(),
    bridge: { orders: { updateCustomerInfo } }, editRefusalMessageKey: () => 'editFailed',
  });
  expect(updateCustomerInfo).toHaveBeenCalledWith({ orderId: 'a', deliveryPostalCode: '101' });
});

it('starts the intent before any post-create dashboard refresh', () => {
  const success = dashboard.slice(dashboard.indexOf('createdOrderId = result.orderId;'), dashboard.indexOf('if (isTableOrder && result.orderId && selectedTable)'));
  expect(success.indexOf('.redeemOrQueue(')).toBeGreaterThan(0);
  expect(success.indexOf('.redeemOrQueue(')).toBeLessThan(success.indexOf('await silentRefresh('));
});

it('retries coupons from the app on completed sync and reconnect without the dashboard', () => {
  const app = source('App');
  const start = app.lastIndexOf('useEffect(() => {', app.indexOf('couponRedemptionService.processQueue()'));
  expect(start).toBeGreaterThan(app.indexOf('function AppContent()'));
  const code = app.slice(start, app.indexOf('}, []);', start) + 7);
  const retry = vi.fn(async () => {});
  const events = new Map();
  const cleanup = run('return ' + code, {
    useEffect: (setup: () => unknown) => setup(), couponRedemptionService: { processQueue: retry },
    onEvent: (key: string, cb: unknown) => events.set(key, cb), offEvent: (key: string) => events.delete(key),
  });
  expect(retry).toHaveBeenCalledOnce();
  events.get('sync:status')({ inProgress: true });
  events.get('sync:status')({ inProgress: false });
  window.dispatchEvent(new Event('online'));
  cleanup();
  window.dispatchEvent(new Event('online'));
  expect(retry).toHaveBeenCalledTimes(3);
});

it('keeps the administrator reset visible after a staff PIN edit', () => {
  const settings = source('components/modals/ConnectionSettingsModal');
  const saved = settings.slice(settings.indexOf('staffPin: pin'), settings.indexOf('const handleReceiptPrintPromptToggle'));
  expect(saved).toContain('setEditingPin(false)');
  expect(saved).not.toContain('setPinResetRequired(false)');
});
