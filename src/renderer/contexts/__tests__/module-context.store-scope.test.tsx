import React from 'react';
import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

const fixture = vi.hoisted(() => ({
  identity: { organizationId: 'org', branchId: 'A', terminalId: 'till' },
  listeners: new Map<string, (payload: unknown) => void>(),
  fetch: vi.fn(),
  learnPlugins: vi.fn(async () => {}),
  revoked: vi.fn(),
}));
vi.mock('../../../lib', () => ({
  getBridge: () => ({
    terminalConfig: { getOrganizationId: async () => 'org', getBusinessType: async () => 'restaurant' },
    modules: { fetchFromAdmin: fixture.fetch },
  }),
  onEvent: (name: string, fn: (payload: unknown) => void) => fixture.listeners.set(name, fn),
  offEvent: (name: string) => fixture.listeners.delete(name),
}));
vi.mock('../../services/terminal-credentials', () => ({ getCachedTerminalCredentials: () => fixture.identity }));
vi.mock('../../services/store-acquisitions', async (original) => ({
  ...(await original<typeof import('../../services/store-acquisitions')>()), learnStorePlugins: fixture.learnPlugins,
  revokeSessionAssignments: fixture.revoked,
}));
import { ModuleProvider, useModules } from '../module-context';
import { rememberStoreModules, storeLacksModule } from '../../services/store-acquisitions';

const reply = (ids: string[]) => ({ success: true, identityMatch: true, modules: {
  organization_id: 'org', timestamp: 'now', modules: ids.map(module_id => ({
    module_id, display_name: module_id, pos_enabled: true, is_purchased: true,
    show_in_navigation: true, category: 'vertical', route: `/${module_id}`, sort_order: 1,
  })),
} });
function State() {
  const state = useModules();
  return <output>{JSON.stringify({ tables: state.isModuleEnabled('tables'), ids: state.enabledModules.map(m => m.module.id) })}</output>;
}
beforeEach(() => {
  fixture.identity.branchId = 'A';
  rememberStoreModules([]);
  fixture.fetch.mockReset();
  fixture.fetch.mockResolvedValue(reply(['tables']));
  localStorage.setItem('admin_dashboard_url', 'https://admin.test');
});
afterEach(() => { cleanup(); localStorage.clear(); fixture.listeners.clear(); vi.useRealTimers(); });
const emit = (name: string, payload: unknown = {}) => act(async () => { fixture.listeners.get(name)?.(payload); });
const settings = (payload: unknown) => emit('terminal-settings-updated', payload);
/** What the till says while it works: it saves a setting with every sync of its orders. */
const WORKING = [
  { updated: ['diagnostics.last_parity_sync'] }, { updated: ['menu_configuration.version'] }, { key: 'general.language' },
  { source: 'terminal_config_sync_from_admin', organization_id: 'org', branch_id: 'A', terminal_id: 'till', sync_health: 'polling' },
];
async function move(store: string) {
  await act(async () => {
    fixture.identity.branchId = store;
    fixture.listeners.get('terminal-settings-updated')?.({ updated: ['terminal.branch_id'] });
  });
}
it('shows A modules, resyncs on a store move, and treats B empty as core only', async () => {
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  fixture.fetch.mockResolvedValue(reply([]));
  await move('B');
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(2));
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
  expect(screen.getByRole('status').textContent).toContain('dashboard');
});
// Founder, 07/12/2026: the till checks at start which plugins and modules its store has.
it('looks for the plugins once the module list has come, only in a store with plugins', async () => {
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  expect(fixture.learnPlugins).not.toHaveBeenCalled();
  fixture.fetch.mockResolvedValue(reply(['plugin_integrations']));
  await move('B');
  await waitFor(() => expect(fixture.learnPlugins).toHaveBeenCalledOnce());
});
it('revokes session assignments immediately without fetching on a plugin revocation', async () => {
  fixture.fetch.mockResolvedValue(reply(['plugin_integrations']));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.learnPlugins).toHaveBeenCalledOnce());
  fixture.revoked.mockClear();
  await emit('plugins:revoked');
  expect(fixture.revoked).toHaveBeenCalledOnce();
  expect(fixture.learnPlugins).toHaveBeenCalledOnce();
});

it('only forces session assignment refresh on explicit Sync Now', async () => {
  fixture.fetch.mockResolvedValue(reply(['plugin_integrations']));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.learnPlugins).toHaveBeenCalledOnce());
  await emit('modules:refresh-needed', { reason: 'manual' });
  await waitFor(() => expect(fixture.learnPlugins).toHaveBeenCalledWith(true));
  await emit('modules:refresh-needed');
  await waitFor(() => expect(fixture.learnPlugins).toHaveBeenCalledTimes(3));
  expect(fixture.learnPlugins.mock.calls[2]).toEqual([]);
});

it('keeps the sticker revoked when Sync Now only returns cached modules', async () => {
  fixture.fetch.mockResolvedValue(reply(['plugin_integrations']));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.learnPlugins).toHaveBeenCalledOnce());
  fixture.fetch.mockResolvedValue({ ...reply(['plugin_integrations']), fromCache: true });
  await emit('modules:refresh-needed', { reason: 'manual' });
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(2));
  expect(fixture.learnPlugins).toHaveBeenCalledOnce();
});

it('remembers what the store has from the server itself, never from a saved copy', async () => {
  fixture.fetch.mockResolvedValue({ ...reply(['orders']), fromCache: true });
  const view = render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(Object.keys(localStorage).some(key => key.startsWith('pos-store-modules-v3:'))).toBe(true));
  expect(storeLacksModule('tables')).toBe(false);
  view.unmount();
  fixture.fetch.mockResolvedValue(reply(['tables']));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(storeLacksModule('kitchen')).toBe(true));
  expect(storeLacksModule('tables')).toBe(false);
});
it('after a start without internet, checks once it is back, and then no more', async () => {
  fixture.fetch.mockResolvedValue({ ...reply(['tables']), fromCache: true });
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  fixture.fetch.mockResolvedValue(reply(['orders']));
  await act(async () => { window.dispatchEvent(new Event('online')); });
  await waitFor(() => expect(storeLacksModule('tables')).toBe(true));
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
  await act(async () => { window.dispatchEvent(new Event('online')); });
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
});
it('claims nothing about a store while its list has not come, or is another till\'s', async () => {
  fixture.fetch.mockResolvedValue({ success: false, error: 'offline' });
  const view = render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalled());
  expect(storeLacksModule('tables')).toBe(false);
  view.unmount();
  rememberStoreModules([{ module_id: 'orders' }]);
  expect(storeLacksModule('tables')).toBe(true);
  fixture.fetch.mockResolvedValue({ ...reply(['orders']), identityMatch: false });
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(storeLacksModule('tables')).toBe(false));
});
it('fences A late response and fetches B after the old request settles', async () => {
  let finish!: (value: ReturnType<typeof reply>) => void;
  fixture.fetch.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(1));
  fixture.fetch.mockResolvedValue(reply([]));
  await move('B');
  await act(async () => finish(reply(['tables'])));
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(2));
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
});
it('rejects the old organization cache on the first updated start', async () => {
  localStorage.setItem('pos-modules-cache', JSON.stringify({ enabledModuleIds: ['tables'], organizationId: 'org', timestamp: Date.now() }));
  fixture.fetch.mockResolvedValue(reply([]));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(1));
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
});
it('keeps a single store entitlement across a restart and ordinary refresh', async () => {
  const view = render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  await waitFor(() => expect(Object.keys(localStorage).some(key => key.startsWith('pos-store-modules-v3:'))).toBe(true));
  view.unmount();
  fixture.fetch.mockResolvedValue({ success: false, error: 'offline' });
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
});
// Founder, 07/12/2026: the till's lists do not expire. The read at start may take as long as the connection does.
it('opens with what the store has however old its saved copy is, before the server answers', async () => {
  const view = render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  view.unmount();
  vi.setSystemTime(Date.now() + 30 * 24 * 3600_000);
  let finish!: (value: ReturnType<typeof reply>) => void;
  fixture.fetch.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(2));
  expect(screen.getByRole('status').textContent).toContain('"tables":true');
  // What was removed while the till was closed goes with the answer.
  await act(async () => finish(reply(['orders'])));
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":false'));
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
});
it.each(['organizationId', 'branchId', 'terminalId', 'adminDashboardUrl'])('never opens with a saved copy of another %s', async (field) => {
  const view = render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  view.unmount();
  const key = Object.keys(localStorage).find(name => name.startsWith('pos-store-modules-v3:'))!;
  localStorage.setItem(key, JSON.stringify({ ...JSON.parse(localStorage.getItem(key)!), [field]: 'other' }));
  fixture.fetch.mockImplementation(() => new Promise(() => {}));
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(2));
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
});


it('clears visible optional access when native identity validation refuses the server store', async () => {
  render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  fixture.fetch.mockResolvedValue({ success: false, identityMatch: false });
  await emit('modules:refresh-needed');
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":false'));
});
// Founder, 07/12/2026: at start, then only on a change.
const started = async () => {
  const view = render(<ModuleProvider><State /></ModuleProvider>);
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('"tables":true'));
  expect(fixture.fetch).toHaveBeenCalledTimes(1);
  return view;
};
it('rechecks a due list once after a sent heartbeat and only the answer removes access', async () => {
  const now = vi.spyOn(performance, 'now').mockReturnValue(5000);
  const first = reply(['tables']);
  fixture.fetch.mockResolvedValue({ ...first, modules: { ...first.modules, next_change_in_seconds: 10 } });
  await started();
  now.mockReturnValue(14999);
  await emit('terminal:heartbeat-sent');
  expect(fixture.fetch).toHaveBeenCalledOnce();
  now.mockReturnValue(15000);
  let finish!: (value: ReturnType<typeof reply>) => void;
  fixture.fetch.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await emit('terminal:heartbeat-sent');
  await emit('terminal:heartbeat-sent');
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
  expect(screen.getByRole('status').textContent).toContain('"tables":true');
  await act(async () => finish(reply([])));
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
  await emit('terminal:heartbeat-sent');
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
});

it('keeps a future deadline through a legacy reply and consumes it once when due', async () => {
  const now = vi.spyOn(performance, 'now').mockReturnValue(1000);
  const first = reply(['tables']);
  fixture.fetch.mockResolvedValueOnce({ ...first, modules: { ...first.modules, next_change_in_seconds: 10 } });
  await started();
  now.mockReturnValue(6000);
  fixture.fetch.mockResolvedValueOnce(first).mockResolvedValue(reply([]));
  await emit('modules:refresh-needed');
  await emit('terminal:heartbeat-sent');
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
  now.mockReturnValue(12000);
  await emit('terminal:heartbeat-sent');
  await emit('terminal:heartbeat-sent');
  expect(fixture.fetch).toHaveBeenCalledTimes(3);
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
});

it('replaces a pending deadline on a live answer and forgets it on a store change', async () => {
  const first = reply(['tables']);
  const due = { ...first, modules: { ...first.modules, next_change_in_seconds: 0 } };
  fixture.fetch.mockResolvedValueOnce(due);
  await started();
  fixture.fetch.mockResolvedValueOnce({ ...first, modules: { ...first.modules, next_change_in_seconds: null } });
  await emit('modules:refresh-needed');
  await emit('terminal:heartbeat-sent');
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
  fixture.fetch.mockResolvedValueOnce(due);
  await emit('modules:refresh-needed');
  await move('B');
  await emit('terminal:heartbeat-sent');
  expect(fixture.fetch).toHaveBeenCalledTimes(4);
});

it('keeps a due list through cached and failed replies until a later heartbeat', async () => {
  const first = reply(['tables']);
  fixture.fetch.mockResolvedValueOnce({ ...first, modules: { ...first.modules, next_change_in_seconds: 0 } });
  await started();
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
  fixture.fetch.mockResolvedValueOnce({ ...reply([]), fromCache: true })
    .mockResolvedValueOnce({ success: false }).mockResolvedValue(reply([]));
  await emit('terminal:heartbeat-sent');
  await emit('terminal:heartbeat-sent');
  await act(async () => { await vi.advanceTimersByTimeAsync(180_000); });
  await settings(WORKING[0]);
  expect(fixture.fetch).toHaveBeenCalledTimes(3);
  expect(screen.getByRole('status').textContent).toContain('"tables":true');
  await emit('terminal:heartbeat-sent');
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
});
// Founder, 08/12/2026: repairs are a module like the others. Their right is asked for when somebody works on them.
it.each([[['tables']], [['tables', 'repairs']]])('does not ask for the modules again while the till works: %j', async (ids) => {
  fixture.fetch.mockResolvedValue(reply(ids));
  await started();
  for (let round = 0; round < 3; round++) for (const payload of WORKING) await settings(payload);
  expect(fixture.fetch).toHaveBeenCalledTimes(1);
});
it('asks when the till is given to another store, and once the store is checked, no more', async () => {
  await started();
  fixture.fetch.mockResolvedValue(reply([]));
  fixture.identity.branchId = 'B';
  // Native names no changed key here.
  for (const payload of WORKING.slice(3)) await settings({ ...payload, branch_id: 'B' });
  await waitFor(() => expect(fixture.fetch).toHaveBeenCalledTimes(2));
  expect(screen.getByRole('status').textContent).toContain('"tables":false');
  for (const payload of WORKING) await settings(payload);
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
});
it('asks on a live change, and once more when the change came during a read', async () => {
  await started();
  let finish!: (value: ReturnType<typeof reply>) => void;
  fixture.fetch.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await emit('modules:refresh-needed');
  fixture.fetch.mockResolvedValue(reply(['tables', 'kitchen']));
  await emit('modules:refresh-needed');
  await act(async () => finish(reply(['tables'])));
  await waitFor(() => expect(screen.getByRole('status').textContent).toContain('kitchen'));
  expect(fixture.fetch).toHaveBeenCalledTimes(3);
});
it('a change the server did not answer about is asked again', async () => {
  await started();
  fixture.fetch.mockResolvedValueOnce({ success: false, error: 'offline' });
  await emit('modules:refresh-needed');
  await settings(WORKING[0]);
  expect(fixture.fetch).toHaveBeenCalledTimes(3);
  await settings(WORKING[0]);
  expect(fixture.fetch).toHaveBeenCalledTimes(3);
});
it('is tried again until the server answers, and then no more', async () => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  fixture.fetch.mockResolvedValue({ success: false, error: 'HTTP 500' });
  render(<ModuleProvider><State /></ModuleProvider>);
  await act(async () => { await vi.advanceTimersByTimeAsync(59_000); });
  expect(fixture.fetch).toHaveBeenCalledTimes(1);
  await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
  expect(fixture.fetch).toHaveBeenCalledTimes(2);
  fixture.fetch.mockResolvedValue(reply(['tables']));
  await act(async () => { await vi.advanceTimersByTimeAsync(121_000); });
  expect(fixture.fetch).toHaveBeenCalledTimes(3);
  await act(async () => { await vi.advanceTimersByTimeAsync(24 * 3600_000); });
  expect(fixture.fetch).toHaveBeenCalledTimes(3);
});
it.each([{ errorCode: 'terminal_auth_paused' }, { identityMatch: false }])('leaves a till that must be connected again alone: %o', async (refusal) => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  fixture.fetch.mockResolvedValue({ success: false, ...refusal });
  render(<ModuleProvider><State /></ModuleProvider>);
  await act(async () => { await vi.advanceTimersByTimeAsync(3600_000); });
  expect(fixture.fetch).toHaveBeenCalledTimes(1);
});

it.each([['delivery', 'delivery_dispatch'], ['rooms', 'guest_billing']])(
  'keeps a purchased child in completion when %s ends', async (parent, child) => {
    const answer = reply([child]);
    fixture.fetch.mockResolvedValue({ ...answer, modules: { ...answer.modules, finish_only: [parent] } });
    render(<ModuleProvider><Completion /></ModuleProvider>);
    const current = () => JSON.parse(screen.getByRole('status').textContent!);
    await waitFor(() => expect(current().finish).toContain(parent));
    expect(current().finish).toContain(child);
    expect(current().active).not.toContain(child);
    expect(storeLacksModule(child)).toBe(true);
  },
);

function Completion() {
  const state = useModules();
  return <output>{JSON.stringify({
    finish: state.finishOnly,
    navigation: state.navigationModules.map(m => m.module.id),
    active: state.enabledModules.map(m => m.module.id),
  })}</output>;
}

it('does not mix a newer native module snapshot with an older completion list', async () => {
  const first = reply([]);
  fixture.fetch.mockResolvedValue({ ...first, modules: { ...first.modules, finish_only: ['tables'] } });
  const current = () => JSON.parse(screen.getByRole('status').textContent!);
  const view = render(<ModuleProvider><Completion /></ModuleProvider>);
  await waitFor(() => expect(current().finish).toEqual(['tables']));
  view.unmount();
  const fresh = reply(['tables']);
  fixture.fetch.mockResolvedValue({ ...fresh, fromCache: true, modules: { ...fresh.modules, timestamp: 'later', finish_only: null } });
  await act(async () => { render(<ModuleProvider><Completion /></ModuleProvider>); });
  expect(current().finish).toEqual([]);
  expect(current().active).toContain('tables');
});

it.each(['tables', 'rooms', 'guest_billing', 'repairs', 'delivery', 'gift_cards'])(
  'keeps only completion for %s across restart until the server clears it', async id => {
    const answer = reply([]);
    fixture.fetch.mockResolvedValue({ ...answer, modules: { ...answer.modules, finish_only: [id] } });
    const current = () => JSON.parse(screen.getByRole('status').textContent!);
    const view = render(<ModuleProvider><Completion /></ModuleProvider>);
    await waitFor(() => expect(current().finish).toEqual([id]));
    expect(current().active).not.toContain(id);
    expect(storeLacksModule(id)).toBe(true);
    if (id === 'gift_cards') expect(current().navigation).not.toContain(id);
    else expect(current().navigation).toContain(id);
    view.unmount();
    fixture.fetch.mockResolvedValue({ ...answer, modules: { ...answer.modules, finish_only: [id] }, fromCache: true });
    await act(async () => { render(<ModuleProvider><Completion /></ModuleProvider>); });
    expect(current().finish).toEqual([id]);
    fixture.fetch.mockResolvedValue(reply([]));
    await emit('modules:refresh-needed');
    await waitFor(() => expect(current().finish).toEqual([]));
    expect(current().navigation).not.toContain(id);
  },
);
