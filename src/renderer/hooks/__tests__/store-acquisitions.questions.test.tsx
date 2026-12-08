/**
 * Founder, 07/12/2026: a till asks about a module or plugin only where its store
 * has acquired it. What it does not know yet, it asks as it always did.
 */
import { act, cleanup, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const { asked, identity } = vi.hoisted(() => ({ asked: vi.fn(), identity: { organizationId: 'org', branchId: 'branch', terminalId: '' } }));
vi.mock('../../../lib', () => {
  const bridge = { tables: { list: async () => { asked('tables'); return { success: true, data: { tables: [] } }; } } };
  return { getBridge: () => bridge, isBrowser: () => false, onEvent: vi.fn(), offEvent: vi.fn(), emitCompatEvent: vi.fn() };
});
vi.mock('../../services/terminal-credentials', () => ({
  getCachedTerminalCredentials: () => identity, getResolvedTerminalIdentity: async () => identity,
}));
vi.mock('../../utils/api-helpers', () => {
  const answer = async (path: string) => { asked(path); return { success: false }; };
  return { posApiGet: answer, posApiPost: answer, posApiPatch: answer, posApiFetch: answer };
});
vi.mock('../../services/server-reachability', () => ({ isTillKnownOffline: () => false, subscribeConnectivityRestored: () => () => {} }));
vi.mock('../../services/ReservationsService', () => ({ reservationsService: {} }));
vi.mock('../../contexts/shift-context', () => ({ useShift: () => ({ staff: null, activeShift: null }) }));
vi.mock('../../contexts/module-context', () => ({ useModules: () => ({ isModuleEnabled: () => true }) }));
vi.mock('../../lib/secure-session-cache', () => ({ getSecureSessionSync: () => null }));
vi.mock('../useAcquiredModules', () => ({ useAcquiredModules: () => ({ hasModule: () => false }) }));
vi.mock('../useTerminalSettings', () => ({ default: () => ({ getSetting: (_: string, key: string) => key }) }));

import { rememberStoreModules, rememberStorePlugins } from '../../services/store-acquisitions';
import { loadFiscalOrderReportingEntitlement } from '../../utils/fiscal-integration-entitlement';
import { useCancellationNotices } from '../useCancellationNotices';
import { resetEfoodPartnerAvailabilityForTests, useEfoodPartner } from '../useEfoodPartner';
import { useMissedPlatformOrdersNotice } from '../useMissedPlatformOrdersNotice';
import { useTables } from '../useTables';
import { useWaiterServiceInbox } from '../useWaiterServiceInbox';
import { useWorkCardStatus } from '../useWorkCardStatus';

const EVERYTHING = ['orders', 'tables', 'staff_schedule', 'plugin_integrations', 'efood', 'mydata', 'ergani_digital_schedule'];
const CATALOGUE = [['efood', 'delivery'], ['mydata', 'compliance'], ['ergani_digital_schedule', 'government']];
/** The till has learned that its store has exactly these modules and plugins. */
const storeHas = (...acquired: string[]) => act(() => {
  rememberStoreModules(acquired.map((module_id) => ({ module_id })));
  rememberStorePlugins(CATALOGUE.map(([id, category]) =>
    ({ plugin_id: id, provider: id, category, branch_id: 'branch', is_purchased: acquired.includes(id), is_enabled: true })));
});
const wait = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const tables = () => useTables({ branchId: 'branch', organizationId: 'org' });
const noop = () => {};

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  asked.mockClear();
  identity.terminalId += 'till';
  resetEfoodPartnerAvailabilityForTests();
  Object.defineProperty(navigator, 'onLine', { configurable: true, value: true });
});
afterEach(() => {
  cleanup();
  vi.clearAllTimers();
  vi.useRealTimers();
});

describe.each<[string, () => unknown, string]>([
  ['tables', tables, 'tables'],
  ['waiter calls', () => useWaiterServiceInbox(true), 'tables'],
  ['platform cancellations', () => useCancellationNotices(true), 'efood'],
  ['missed platform orders', () => useMissedPlatformOrdersNotice(true, noop), 'efood'],
  ['efood management', () => useEfoodPartner(), 'efood'],
  ['the work card', () => useWorkCardStatus(true), 'ergani_digital_schedule'],
  ['the tax connection', () => { void loadFiscalOrderReportingEntitlement(); }, 'mydata'],
])('the question about %s', (_, ask, needs) => {
  it('is asked, as it always was, while the till does not know its store', async () => {
    renderHook(ask);
    await wait(200);
    expect(asked).toHaveBeenCalled();
  });

  it('is asked in a store that has it', async () => {
    storeHas(...EVERYTHING);
    renderHook(ask);
    await wait(200);
    expect(asked).toHaveBeenCalled();
  });

  it('is never asked in a store that does not have it', async () => {
    storeHas(...EVERYTHING.filter((id) => id !== needs));
    renderHook(ask);
    await wait(10 * 60_000);
    window.dispatchEvent(new Event('online'));
    window.dispatchEvent(new Event('focus'));
    await wait(200);
    expect(asked).not.toHaveBeenCalled();
  });
});

it('an efood the store no longer has is not shown as managed here', () => {
  localStorage.setItem('pos-efood-partner-controllable', '1');
  storeHas(...EVERYTHING);
  const view = renderHook(() => useEfoodPartner());
  expect(view.result.current.efoodControllable).toBe(true);
  storeHas(...EVERYTHING.filter((id) => id !== 'efood'));
  expect(view.result.current.efoodControllable).toBe(false);
});

it('a purchase learned while the till runs starts its question', async () => {
  storeHas('orders');
  renderHook(tables);
  await wait(200);
  expect(asked).not.toHaveBeenCalled();
  storeHas('orders', 'tables');
  await wait(200);
  expect(asked).toHaveBeenCalledWith('tables');
});
