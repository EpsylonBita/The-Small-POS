import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const till = vi.hoisted(() => ({ organizationId: 'org', branchId: 'branch', terminalId: 'till', fetch: vi.fn(), invoke: vi.fn() }));
vi.mock('../../../lib', () => ({ getBridge: () => ({ adminApi: { fetchFromAdmin: till.fetch }, invoke: till.invoke }) }));
vi.mock('../terminal-credentials', () => ({ getCachedTerminalCredentials: () => till }));

let store: typeof import('../store-acquisitions');
const row = (plugin_id: string, change: object = {}) =>
  ({ plugin_id, provider: plugin_id, category: 'delivery', branch_id: 'branch', is_purchased: true, is_enabled: true, ...change });
const mydata = () => row('mydata', { category: 'compliance' });
const modules = (...ids: string[]) => store.rememberStoreModules(ids.map((module_id) => ({ module_id })));
const answer = (integrations: unknown, source = 'remote') => ({ success: true, meta: { source }, data: { integrations } });
const sticker = (extra: object = {}) => row('twint', {
  organization_id: 'org', assigned_terminal_id: 'till', purchase_status: 'active',
  status: 'pending', is_active: true, settings: { environment: 'production', target_terminal_id: 'till' },
  payment_setup: { integration_mode: 'shop_sticker', record_only_ready: true, transport_ready: false,
    manual_confirmation_ready: false, currency: 'CHF', configuration_state: 'manual_ready',
    reason_code: 'TWINT_SHOP_STICKER_READY', setup_href: '/dashboard/plugins' },
  ...extra,
});
const stickerResponse = (entry = sticker()) => ({
  ...answer([entry]), data: { success: true, integrations: [entry] },
});
const messaging = (extra: object = {}) => row('customer_messaging', {
  organization_id: 'org', assigned_terminal_id: 'till', is_active: true, customer_messaging_assigned: true,
  settings: { target_terminal_id: 'till' }, ...extra,
});
const messagingResponse = (...rows: object[]) => ({
  ...answer(rows), data: { success: true, integrations: rows },
});
const all = () => [store.storeLacksTables(), store.storeLacksPlatforms(), store.storeLacksErgani(), store.storeLacksWorkCard()];

const restart = async () => {
  vi.resetModules();
  store = await import('../store-acquisitions');
};

beforeEach(async () => {
  vi.useFakeTimers();
  localStorage.clear();
  Object.assign(till, { organizationId: 'org', branchId: 'branch', terminalId: 'till' });
  till.fetch.mockReset();
  till.invoke.mockReset().mockResolvedValue(null);
  await restart();
});
afterEach(() => { vi.clearAllTimers(); vi.useRealTimers(); });

// Founder, 07/12/2026: a till asks about a module or plugin only where its store has acquired it.
describe('what a till knows its store has not acquired', () => {
  it('claims nothing while it does not know', () => {
    expect(all()).toEqual([false, false, false, false]);
    modules();
    store.rememberStorePlugins([]);
    store.rememberStorePlugins(undefined);
    expect(all()).toEqual([false, false, false, false]);
    expect(store.storePlugins()).toBeNull();
  });

  it('knows from the modules alone in a store with no plugins', () => {
    modules('orders', 'delivery');
    expect(all()).toEqual([true, true, true, true]);
  });

  it('a store that has everything loses no question', () => {
    modules('orders', 'tables', 'staff_schedule', 'plugin_integrations');
    expect(all()).toEqual([false, false, false, false]);
    store.rememberStorePlugins([row('efood'), row('box'), row('wolt'), row('ergani_digital_schedule', { category: 'government' })]);
    expect(all()).toEqual([false, false, false, false]);
  });

  it.each(['efood', 'box', 'wolt'])('keeps asking about platform orders with only %s, also while it is switched off', (id) => {
    modules('plugin_integrations');
    store.rememberStorePlugins([row(id, { is_enabled: false }), row('ergani_digital_schedule', { category: 'government', is_purchased: false })]);
    expect(store.storeLacksPlatforms()).toBe(false);
    expect(store.storeLacksErgani()).toBe(true);
  });

  it('keeps asking about platform orders with an online shop', () => {
    modules('plugin_integrations');
    store.rememberStorePlugins([row('efood', { is_purchased: false }), row('shopify', { category: 'ecommerce' })]);
    expect(store.storeLacksPlatforms()).toBe(false);
  });

  it('keeps asking about platform orders while a bought plugin is of no known kind', () => {
    modules('plugin_integrations');
    store.rememberStorePlugins([row('efood', { category: undefined })]);
    expect(store.storeLacksPlatforms()).toBe(false);
  });

  it('asks nothing about the plugins it has not bought', () => {
    modules('plugin_integrations', 'staff_schedule');
    store.rememberStorePlugins([row('efood', { is_purchased: false }), mydata()]);
    expect(all()).toEqual([true, true, true, true]);
    expect(store.storeLacksPlugin((plugin) => plugin.plugin_id === 'mydata')).toBe(false);
  });

  it('the work card needs the staff schedule and ERGANI', () => {
    modules('plugin_integrations', 'staff_schedule');
    store.rememberStorePlugins([row('ergani_digital_schedule', { category: 'government' })]);
    expect(store.storeLacksWorkCard()).toBe(false);
    modules('plugin_integrations');
    expect(store.storeLacksWorkCard()).toBe(true);
    expect(store.storeLacksErgani()).toBe(false);
  });

  it.each(['organizationId', 'branchId', 'terminalId'] as const)('carries nothing over when the %s changes', (key) => {
    modules('orders');
    store.rememberStorePlugins([mydata()]);
    for (const other of ['another', '']) {
      till[key] = other;
      expect(all()).toEqual([false, false, false, false]);
      expect(store.storePlugins()).toBeNull();
    }
  });

  it('does not trust a plugin list with a row of another store', () => {
    modules('plugin_integrations');
    store.rememberStorePlugins([mydata(), row('efood', { branch_id: 'another', is_purchased: false })]);
    expect(store.storePlugins()).toBeNull();
    expect(store.storeLacksPlatforms()).toBe(false);
  });
});

describe('AI Receptionist terminal assignment', () => {
  const receptionist = (extra: object = {}) => row('ai_receptionist', {
    organization_id: 'org', assigned_terminal_id: 'till', is_active: true,
    ai_receptionist_assigned: true, ai_receptionist_inbox_revision: 0,
    settings: { target_terminal_id: 'till' }, ...extra,
  });

  it('shares one startup request and allows a new session only on manual sync', async () => {
    const rows = [receptionist(), messaging(), sticker()];
    modules('plugin_integrations');
    store.rememberStorePlugins(rows);
    expect(store.currentAiReceptionistAssignment()).toBeNull();
    till.fetch.mockResolvedValue(messagingResponse(...rows));
    await store.learnStorePlugins();
    const session = store.currentAiReceptionistAssignment();
    expect(session).toBeTruthy();
    expect(till.fetch).toHaveBeenCalledExactlyOnceWith('/api/pos/integrations', {
      method: 'GET', receptionistSession: session,
    });
    expect(localStorage.getItem('store-acquisitions')).not.toMatch(/ai_receptionist_assigned|receptionistSession/);
    store.rememberStorePlugins([receptionist({ ai_receptionist_assigned: false }), messaging(), sticker()]);
    expect(store.currentAiReceptionistAssignment()).toBeNull();
    expect(store.currentCustomerMessagingAssignment()).not.toBeNull();
    expect(store.hasAssignedTwintSticker()).toBe(true);
    expect(till.invoke).toHaveBeenCalledWith('ai_receptionist_state', { token: session, forget: true });
    store.rememberStorePlugins(rows);
    await store.learnStorePlugins();
    expect(store.currentAiReceptionistAssignment()).toBeNull();
    await store.learnStorePlugins(true);
    expect(store.currentAiReceptionistAssignment()).not.toBeNull();
    expect(store.currentAiReceptionistAssignment()).not.toBe(session);
    await restart();
    expect(store.currentAiReceptionistAssignment()).toBeNull();
    await store.learnStorePlugins();
    expect(store.currentAiReceptionistAssignment()).toBeNull();
  });

  it('keeps a store without a valid assignment silent, even on a delayed retry', async () => {
    modules('plugin_integrations');
    till.fetch.mockResolvedValueOnce(null).mockResolvedValue(messagingResponse(receptionist()));
    await store.learnStorePlugins();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(store.currentAiReceptionistAssignment()).toBeNull();
    expect(till.fetch).toHaveBeenLastCalledWith('/api/pos/integrations', { method: 'GET' });
    for (const answer of [
      { ...messagingResponse(receptionist()), meta: { source: 'cache' } },
      { ...messagingResponse(receptionist()), meta: { source: 'remote', offlineFallback: true } },
      messagingResponse(receptionist({ assigned_terminal_id: 'other' })),
      messagingResponse(receptionist({ is_active: false })),
      messagingResponse(receptionist({ ai_receptionist_inbox_revision: -1 })),
      messagingResponse(receptionist(), receptionist()), messagingResponse(messaging()), messagingResponse(),
    ]) {
      till.fetch.mockResolvedValueOnce(answer);
      await store.learnStorePlugins(true);
      expect(store.currentAiReceptionistAssignment()).toBeNull();
    }
    expect(till.invoke).not.toHaveBeenCalled();
  });

  it('invalidates on logout, pairing, route and module changes and discards stale replies', async () => {
    modules('plugin_integrations');
    let release!: (result: unknown) => void;
    till.fetch.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }))
      .mockResolvedValue(messagingResponse(receptionist()));
    const startup = store.learnStorePlugins();
    store.revokeAiReceptionist();
    release(messagingResponse(receptionist()));
    await startup;
    expect(store.currentAiReceptionistAssignment()).toBeNull();
    for (const change of [
      () => { till.terminalId = 'other'; },
      () => localStorage.setItem('admin_dashboard_url', 'https://other.test'),
      () => store.revokeSessionAssignments(),
      () => modules('orders'),
    ]) {
      await store.learnStorePlugins(true);
      expect(store.currentAiReceptionistAssignment()).not.toBeNull();
      change();
      expect(store.currentAiReceptionistAssignment()).toBeNull();
      till.terminalId = 'till';
      localStorage.clear();
    }
  });
});

describe('Customer Messaging terminal assignment', () => {
  it('shares the startup read, never restores a grant, and only re-enables on Sync Now', async () => {
    modules('plugin_integrations');
    const rows = [messaging(), sticker()];
    store.rememberStorePlugins(rows);
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    till.fetch.mockResolvedValue(messagingResponse(...rows));
    await store.learnStorePlugins();
    const assignment = store.currentCustomerMessagingAssignment();
    expect(assignment).not.toBeNull();
    expect(store.hasAssignedTwintSticker()).toBe(true);
    expect(localStorage.getItem('store-acquisitions')).not.toContain('customer_messaging_assigned');
    store.rememberStorePlugins([messaging({ is_enabled: false }), sticker()]);
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    expect(store.hasAssignedTwintSticker()).toBe(true);
    store.rememberStorePlugins(rows);
    await store.learnStorePlugins();
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    expect(till.fetch).toHaveBeenCalledTimes(1);
    await store.learnStorePlugins(true);
    expect(store.currentCustomerMessagingAssignment()).not.toBeNull();
    expect(store.currentCustomerMessagingAssignment()).not.toEqual(assignment);
    expect(till.fetch).toHaveBeenCalledTimes(2);
    await restart();
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    await store.learnStorePlugins();
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
  });

  it('requires one active assignment for the exact branch and terminal on a live response', async () => {
    modules('plugin_integrations');
    for (const response of [
      { ...messagingResponse(messaging()), meta: { source: 'cache' } },
      { ...messagingResponse(messaging()), meta: { source: 'remote', offlineFallback: true } },
      messagingResponse(messaging({ organization_id: 'other' })),
      messagingResponse(messaging({ branch_id: 'other' })),
      messagingResponse(messaging({ assigned_terminal_id: 'other' })),
      messagingResponse(messaging({ settings: { target_terminal_id: 'other' } })),
      messagingResponse(messaging({ is_purchased: false })),
      messagingResponse(messaging({ is_enabled: false })),
      messagingResponse(messaging({ is_active: false })),
      messagingResponse(messaging({ customer_messaging_assigned: false })),
      messagingResponse(messaging(), messaging()),
    ]) {
      till.fetch.mockResolvedValueOnce(response);
      await store.learnStorePlugins(true);
      expect(store.currentCustomerMessagingAssignment()).toBeNull();
    }
  });

  it('drops revoked, delayed or cross-scope responses and does not grant on a background retry', async () => {
    modules('plugin_integrations');
    let release!: (result: unknown) => void;
    const approved = messagingResponse(messaging());
    till.fetch.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    const pending = store.learnStorePlugins();
    store.revokeSessionAssignments();
    release(approved);
    await pending;
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    till.fetch.mockResolvedValue(approved);
    await store.learnStorePlugins(true);
    expect(store.currentCustomerMessagingAssignment()).not.toBeNull();
    modules('orders');
    modules('plugin_integrations');
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    await store.learnStorePlugins(true);
    till.terminalId = 'another';
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    till.terminalId = 'till';
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    await store.learnStorePlugins(true);
    localStorage.setItem('admin_dashboard_url', 'https://another.test');
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
    await restart();
    modules('plugin_integrations');
    till.fetch.mockRejectedValueOnce(new Error('offline'));
    await store.learnStorePlugins();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(store.currentCustomerMessagingAssignment()).toBeNull();
  });
});

describe('learning the plugins at start', () => {
  it('keeps sticker permission in memory and only learns it at startup or manual sync', async () => {
    modules('plugin_integrations');
    till.fetch.mockResolvedValue(stickerResponse());
    store.rememberStorePlugins([sticker()]);
    expect(store.hasAssignedTwintSticker()).toBe(false);
    await store.learnStorePlugins();
    expect(store.hasAssignedTwintSticker()).toBe(true);
    expect(localStorage.getItem('store-acquisitions')).not.toContain('shop_sticker');
    store.rememberStorePlugins([sticker({ is_enabled: false })]);
    expect(store.hasAssignedTwintSticker()).toBe(false);
    await store.learnStorePlugins();
    expect(store.hasAssignedTwintSticker()).toBe(false);
    await store.learnStorePlugins(true);
    expect(store.hasAssignedTwintSticker()).toBe(true);
    modules('orders');
    modules('plugin_integrations');
    expect(store.hasAssignedTwintSticker()).toBe(false);
    await store.learnStorePlugins(true);
    expect(store.hasAssignedTwintSticker()).toBe(true);
    await restart();
    expect(store.hasAssignedTwintSticker()).toBe(false);
  });

  it('accepts a verified complimentary sticker only for the assigned till', async () => {
    modules('plugin_integrations');
    const setup = sticker().payment_setup;
    till.fetch.mockResolvedValueOnce(stickerResponse(sticker({ purchase_status: 'free' })))
      .mockResolvedValueOnce(stickerResponse(sticker({ purchase_status: 'free', payment_setup: { ...setup, complimentary_license: true } })));
    await store.learnStorePlugins();
    expect(store.hasAssignedTwintSticker()).toBe(false);
    await store.learnStorePlugins(true);
    expect(store.hasAssignedTwintSticker()).toBe(true);
    till.terminalId = 'another';
    expect(store.hasAssignedTwintSticker()).toBe(false);
    till.terminalId = 'till';
    expect(store.hasAssignedTwintSticker()).toBe(false);
  });

  it('does not grant sticker access on a retry or overwrite a newer manual revocation', async () => {
    modules('plugin_integrations');
    till.fetch.mockResolvedValueOnce({ success: false, status: 503 }).mockResolvedValue(stickerResponse());
    await store.learnStorePlugins();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(till.fetch).toHaveBeenCalledTimes(2);
    expect(store.hasAssignedTwintSticker()).toBe(false);
    let release!: (result: unknown) => void;
    till.fetch.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    const pending = store.learnStorePlugins(true);
    till.fetch.mockResolvedValueOnce(stickerResponse(sticker({ is_enabled: false })));
    await store.learnStorePlugins(true);
    release(stickerResponse());
    await pending;
    expect(store.hasAssignedTwintSticker()).toBe(false);
  });

  it.each([true, false])('keeps manual precedence when a retry starts during Sync Now (manual first %s)', async manualFirst => {
    modules('plugin_integrations');
    till.fetch.mockResolvedValueOnce({ success: false, status: 503 });
    await store.learnStorePlugins();
    let finishManual!: (result: unknown) => void, finishRetry!: (result: unknown) => void;
    till.fetch.mockImplementationOnce(() => new Promise(resolve => { finishManual = resolve; }))
      .mockImplementationOnce(() => new Promise(resolve => { finishRetry = resolve; }));
    const manual = store.learnStorePlugins(true);
    const retry = store.learnStorePlugins();
    if (manualFirst) { finishManual(stickerResponse()); await manual; }
    finishRetry(stickerResponse(sticker({ is_enabled: false })));
    await retry;
    if (!manualFirst) { finishManual(stickerResponse()); await manual; }
    expect(store.hasAssignedTwintSticker()).toBe(true);
    expect(till.fetch).toHaveBeenCalledTimes(3);
  });

  it('does not authorize a sticker with the previous run’s saved modules', async () => {
    modules('plugin_integrations');
    await restart();
    till.fetch.mockResolvedValue(stickerResponse());
    await store.learnStorePlugins();
    expect(store.hasAssignedTwintSticker()).toBe(false);
    expect(store.storeLacksModule('plugin_integrations')).toBe(false);
    modules('plugin_integrations');
    await store.learnStorePlugins(true);
    expect(store.hasAssignedTwintSticker()).toBe(true);
  });

  it('discards stale grants and refuses cached, reassigned or revoked sticker setup', async () => {
    modules('plugin_integrations');
    let release!: (result: unknown) => void;
    till.fetch.mockImplementationOnce(() => new Promise(resolve => { release = resolve; }));
    const pending = store.learnStorePlugins();
    store.revokeTwintSticker();
    release(stickerResponse());
    await pending;
    expect(store.hasAssignedTwintSticker()).toBe(false);
    for (const response of [
      { ...stickerResponse(), meta: { source: 'cache' } },
      { ...stickerResponse(), meta: { source: 'remote', offlineFallback: true } },
      stickerResponse(sticker({ assigned_terminal_id: 'other' })),
      stickerResponse(sticker({ purchase_status: 'expired' })),
      stickerResponse(sticker({ is_enabled: false })),
    ]) {
      till.fetch.mockResolvedValueOnce(response);
      await store.learnStorePlugins(true);
      expect(store.hasAssignedTwintSticker()).toBe(false);
    }
  });

  it('asks once in a run', async () => {
    till.fetch.mockResolvedValue(answer([mydata()]));
    await Promise.all([store.learnStorePlugins(), store.learnStorePlugins()]);
    await store.learnStorePlugins();
    expect(till.fetch.mock.calls).toEqual([['/api/pos/integrations', { method: 'GET' }]]);
    expect(store.storeLacksPlatforms()).toBe(true);
  });

  it.each([
    ['a saved copy', answer([mydata()], 'cache')],
    ['an unnamed source', { success: true, data: { integrations: [mydata()] } }],
    ['a refusal', { success: false }],
    ['no answer', null],
    ['an error', new Error('network')],
  ])('%s teaches nothing, and the next module list asks again', async (_, given) => {
    if (given instanceof Error) till.fetch.mockRejectedValueOnce(given);
    else till.fetch.mockResolvedValueOnce(given);
    await store.learnStorePlugins();
    expect(store.storeLacksPlatforms()).toBe(false);
    till.fetch.mockResolvedValue(answer([mydata()]));
    await store.learnStorePlugins();
    expect(till.fetch).toHaveBeenCalledTimes(2);
    expect(store.storeLacksPlatforms()).toBe(true);
  });

  it.each([['empty', []], ['another store\'s', [{ ...mydata(), branch_id: 'another' }]]])('a list that is %s teaches nothing and is not asked for again', async (_, rows) => {
    till.fetch.mockResolvedValue(answer(rows));
    for (let i = 0; i < 3; i += 1) await store.learnStorePlugins();
    expect(till.fetch).toHaveBeenCalledTimes(1);
    expect(store.storePlugins()).toBeNull();
  });

  it.each([[400, 1], [403, 1], [404, 1], [401, 4], [408, 4], [429, 4], [500, 4]])('a refusal of %i is asked %i times in ten minutes', async (status, times) => {
    modules('plugin_integrations');
    till.fetch.mockResolvedValue({ success: false, status });
    await store.learnStorePlugins();
    await store.learnStorePlugins();
    await vi.advanceTimersByTimeAsync(10 * 60_000);
    expect(till.fetch).toHaveBeenCalledTimes(times);
    expect(store.storePlugins()).toBeNull();
  });

  it('drops an answer that comes after the till has moved to another store', async () => {
    till.fetch.mockImplementationOnce(async () => {
      till.branchId = 'another';
      return answer([{ ...mydata(), branch_id: 'another' }]);
    });
    await store.learnStorePlugins();
    expect(store.storePlugins()).toBeNull();
  });

  it('asks nothing before the till knows its own identity', async () => {
    till.branchId = '';
    await store.learnStorePlugins();
    expect(till.fetch).not.toHaveBeenCalled();
  });

  it('tries an unanswered check again by itself, less and less often, and stops at the first answer', async () => {
    modules('plugin_integrations');
    till.fetch.mockRejectedValue(new Error('offline'));
    await store.learnStorePlugins();
    await vi.advanceTimersByTimeAsync(60_000 + 120_000 + 240_000);
    expect(till.fetch).toHaveBeenCalledTimes(4);
    till.fetch.mockResolvedValue(answer([mydata()]));
    await vi.advanceTimersByTimeAsync(300_000);
    expect(till.fetch).toHaveBeenCalledTimes(5);
    await vi.advanceTimersByTimeAsync(24 * 60 * 60_000);
    expect(till.fetch).toHaveBeenCalledTimes(5);
    expect(store.storeLacksPlatforms()).toBe(true);
  });

  it('gives up an unanswered check when the till moves or the store no longer has plugins', async () => {
    modules('plugin_integrations');
    till.fetch.mockResolvedValue(null);
    await store.learnStorePlugins();
    modules('orders');
    await vi.advanceTimersByTimeAsync(60_000);
    await store.learnStorePlugins();
    till.terminalId = 'another';
    await vi.advanceTimersByTimeAsync(24 * 60 * 60_000);
    expect(till.fetch).toHaveBeenCalledTimes(2);
  });
});

// Founder, 07/12/2026: the till has in its memory what was bought, and only checks at start for a change.
describe('the memory of a till that starts again', () => {
  const learned = async (moduleIds: string[], rows: object[]) => {
    modules(...moduleIds);
    store.rememberStorePlugins(rows);
    await restart();
  };

  it('asks nothing it knows is missing, before any answer and however long it was closed', async () => {
    await learned(['orders', 'plugin_integrations'], [row('efood', { is_purchased: false }), mydata()]);
    vi.setSystemTime(Date.now() + 365 * 24 * 60 * 60_000);
    expect(all()).toEqual([true, true, true, true]);
    expect(till.fetch).not.toHaveBeenCalled();
  });

  it('asks from the first moment about everything the store has', async () => {
    await learned(['orders', 'tables', 'plugin_integrations'], [row('efood'), row('box'), row('wolt'), mydata()]);
    expect([store.storeLacksTables(), store.storeLacksPlatforms(), store.storeLacksEfood()]).toEqual([false, false, false]);
  });

  it('knows a store that has bought no plugin at all', async () => {
    await learned(['plugin_integrations'], [row('efood', { is_purchased: false })]);
    expect(store.storePlugins()).toEqual([]);
    expect(store.storeLacksPlatforms()).toBe(true);
  });

  it('learns at start what was added and what was removed while it was closed', async () => {
    await learned(['orders', 'tables', 'plugin_integrations'], [row('efood'), row('wolt', { is_purchased: false })]);
    modules('orders', 'plugin_integrations', 'staff_schedule');
    till.fetch.mockResolvedValue(answer([row('efood', { is_purchased: false }), mydata()]));
    await store.learnStorePlugins();
    expect([store.storeLacksTables(), store.storeLacksModule('staff_schedule'), store.storeLacksPlatforms()]).toEqual([true, false, true]);
    await restart();
    expect(store.storeLacksPlatforms()).toBe(true);
    till.fetch.mockResolvedValue(answer([row('wolt'), mydata()]));
    await store.learnStorePlugins();
    expect(store.storeLacksPlatforms()).toBe(false);
    expect(till.fetch).toHaveBeenCalledTimes(2);
  });

  it.each([['absent', false], ['bought', true]])('keeps a plugin it remembers as %s when the check at start is not answered', async (_, bought) => {
    await learned(['plugin_integrations'], [row('efood', { is_purchased: bought }), mydata()]);
    till.fetch.mockResolvedValue({ success: false });
    await store.learnStorePlugins();
    expect(store.storeLacksPlatforms()).toBe(!bought);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(till.fetch).toHaveBeenCalledTimes(2);
  });

  it.each(['organizationId', 'branchId', 'terminalId'] as const)('is not another till\'s: the %s changed', async (key) => {
    modules('orders');
    till[key] = 'another';
    await restart();
    expect(all()).toEqual([false, false, false, false]);
  });

  it('is not another server\'s, and is dropped when the server says the till is another store\'s', async () => {
    modules('orders');
    localStorage.setItem('admin_dashboard_url', 'https://another.test');
    await restart();
    expect(all()).toEqual([false, false, false, false]);
    modules('orders');
    store.forgetStore();
    await restart();
    expect(all()).toEqual([false, false, false, false]);
  });

  it('keeps nothing of a plugin but its name, its kind and its purchase', async () => {
    store.rememberStorePlugins([row('efood', { settings: { api_key: 'hidden' }, payment_setup: {} })]);
    expect(localStorage.getItem('store-acquisitions')).not.toMatch(/settings|hidden|payment_setup/);
  });

  it.each(['{', '[]', '{"scope":"org|branch|till|","modules":"x","plugins":7}'])('that is damaged (%s) says nothing', async (saved) => {
    localStorage.setItem('store-acquisitions', saved);
    await restart();
    expect(all()).toEqual([false, false, false, false]);
  });
});

it('refreshes a changed plugin revision once, retrying only after a later heartbeat', async () => {
  modules('plugin_integrations');
  till.fetch.mockResolvedValueOnce(stickerResponse()).mockResolvedValueOnce(stickerResponse());
  await store.learnStorePlugins();
  const observe = (revision: string | null) => store.observePluginRevision('org|branch|till', revision);
  await observe('A');
  expect(store.hasAssignedTwintSticker()).toBe(true);
  till.fetch.mockClear().mockRejectedValueOnce(new Error('offline'));
  await observe('B');
  expect(store.hasAssignedTwintSticker()).toBe(false);
  await vi.advanceTimersByTimeAsync(600000);
  expect(till.fetch).toHaveBeenCalledTimes(1);
  till.fetch.mockResolvedValue(stickerResponse());
  await Promise.all([observe('B'), observe('B')]);
  await observe('B');
  expect(till.fetch).toHaveBeenCalledTimes(2);
  expect(store.hasAssignedTwintSticker()).toBe(true);
  till.fetch.mockResolvedValue(messagingResponse(row('efood')));
  await observe(null);
  await observe(null);
  await store.observePluginRevision('org|other|till', 'C');
  expect(till.fetch).toHaveBeenCalledTimes(3);
  expect(store.hasAssignedTwintSticker()).toBe(false);
  expect(store.storePlugins()?.[0].plugin_id).toBe('efood');
});

it('discards a delayed integrations answer when the dashboard route changes', async () => {
  modules('plugin_integrations');
  localStorage.setItem('admin_dashboard_url', 'original');
  till.fetch.mockImplementation(async () => {
    localStorage.setItem('admin_dashboard_url', 'replacement');
    return stickerResponse();
  });
  await store.learnStorePlugins();
  expect(store.storePlugins()).toBeNull();
});

it('does not publish a Connections list opened before the latest heartbeat change', async () => {
  modules('plugin_integrations');
  await store.observePluginRevision('org|branch|till', 'A');
  const before = store.pluginReadScope();
  till.fetch.mockResolvedValue(messagingResponse(row('efood')));
  await store.observePluginRevision('org|branch|till', 'B');
  store.rememberStorePlugins([row('wolt')], before);
  expect(store.storePlugins()?.[0].plugin_id).toBe('efood');
});
