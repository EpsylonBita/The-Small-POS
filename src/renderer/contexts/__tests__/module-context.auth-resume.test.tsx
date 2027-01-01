import React from 'react';
import { act, cleanup, render, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { ModuleProvider } from '../module-context';
import {
  currentAiReceptionistAssignment, currentCustomerMessagingAssignment, forgetStore, hasAssignedTwintSticker,
} from '../../services/store-acquisitions';

const till = vi.hoisted(() => ({
  identity: { organizationId: 'org', branchId: 'branch', terminalId: 'till' },
  listeners: new Map<string, (data: unknown) => void>(),
  integrations: vi.fn(), modules: vi.fn(),
}));
vi.mock('../../../lib', () => ({
  getBridge: () => ({
    terminalConfig: { getOrganizationId: async () => 'org', getBusinessType: async () => 'restaurant' },
    modules: { fetchFromAdmin: till.modules },
    adminApi: { fetchFromAdmin: till.integrations },
    invoke: async () => null,
  }),
  onEvent: (name: string, listener: (data: unknown) => void) => till.listeners.set(name, listener),
  offEvent: (name: string) => till.listeners.delete(name),
}));
vi.mock('../../services/terminal-credentials', () => ({ getCachedTerminalCredentials: () => till.identity }));

const rows = ['twint', 'customer_messaging', 'ai_receptionist'].map(plugin_id => ({
  plugin_id, provider: plugin_id, organization_id: 'org', branch_id: 'branch', assigned_terminal_id: 'till',
  is_active: true, is_purchased: true, is_enabled: true, purchase_status: 'active', status: 'pending',
  settings: { target_terminal_id: 'till', environment: 'production' },
  customer_messaging_assigned: true, ai_receptionist_assigned: true, ai_receptionist_inbox_revision: 0,
  payment_setup: { integration_mode: 'shop_sticker', record_only_ready: true, transport_ready: false,
    manual_confirmation_ready: false, currency: 'CHF', configuration_state: 'manual_ready',
    reason_code: 'TWINT_SHOP_STICKER_READY', setup_href: '/dashboard/plugins' },
}));
const answer = (integrations: unknown[]) => ({ success: true, meta: { source: 'remote' }, data: { success: true, integrations } });
const emit = (name: string, payload: unknown = {}) => act(async () => { till.listeners.get(name)?.(payload); });
const assignments = () => [
  hasAssignedTwintSticker(), currentCustomerMessagingAssignment() !== null, currentAiReceptionistAssignment() !== null,
];
beforeEach(() => {
  localStorage.setItem('admin_dashboard_url', 'https://admin.test');
  till.modules.mockResolvedValue({ success: true, modules: {
    organization_id: 'org', timestamp: 'now',
    modules: [{ module_id: 'plugin_integrations', display_name: 'Plugins', pos_enabled: true, is_purchased: true }],
  } });
  till.integrations.mockResolvedValue(answer(rows));
});
afterEach(() => { cleanup(); forgetStore(); localStorage.clear(); till.listeners.clear(); });

it.each(['sync:status', 'terminal-auth-resumed', 'terminal-credentials-updated'])(
  'relearns withdrawn assignments once after %s', async (event) => {
    render(<ModuleProvider><div /></ModuleProvider>);
    await waitFor(() => expect(assignments()).toEqual([true, true, true]));
    await emit('terminal-auth-paused');
    await emit('sync:status', { remoteAuthPaused: true });
    expect(assignments()).toEqual([false, false, false]);
    expect(till.integrations).toHaveBeenCalledOnce();
    await emit(event, { success: true, remoteAuthPaused: false });
    expect(assignments()).toEqual([true, true, true]);
    await emit('sync:status', { remoteAuthPaused: false });
    await emit('terminal-auth-resumed', { remoteAuthPaused: false });
    expect(till.integrations).toHaveBeenCalledTimes(2);
  },
);

it('asks nothing on resume when no assignment was withdrawn', async () => {
  till.integrations.mockResolvedValue(answer(rows.map(row => ({ ...row, is_purchased: false }))));
  render(<ModuleProvider><div /></ModuleProvider>);
  await waitFor(() => expect(till.integrations).toHaveBeenCalledOnce());
  await emit('terminal-auth-paused');
  await emit('sync:status', { remoteAuthPaused: false });
  expect(assignments()).toEqual([false, false, false]);
  expect(till.modules).toHaveBeenCalledOnce();
  expect(till.integrations).toHaveBeenCalledOnce();
});

it('waits for the new credential event when sync resumes during the same-store update', async () => {
  render(<ModuleProvider><div /></ModuleProvider>);
  await waitFor(() => expect(assignments()).toEqual([true, true, true]));
  await emit('terminal-auth-paused');
  await emit('terminal-credentials-updating', true);
  await emit('sync:status', { remoteAuthPaused: false });
  expect(till.integrations).toHaveBeenCalledOnce();
  await emit('terminal-credentials-updated', { success: true });
  await emit('terminal-credentials-updating', false);
  await emit('sync:status', { remoteAuthPaused: false });
  expect(assignments()).toEqual([true, true, true]);
  expect(till.integrations).toHaveBeenCalledTimes(2);
});

it.each(['terminal-disabled', 'plugins:revoked'])('does not undo %s when the pause ends', async event => {
  render(<ModuleProvider><div /></ModuleProvider>);
  await waitFor(() => expect(assignments()).toEqual([true, true, true]));
  await emit('terminal-auth-paused');
  await emit(event);
  await emit('sync:status', { remoteAuthPaused: false });
  expect(assignments()).toEqual([false, false, false]);
  expect(till.integrations).toHaveBeenCalledOnce();
});

it.each([{ branch_id: 'other' }, { admin_dashboard_url: 'https://other.test' }])(
  'never carries a pause refresh into another pairing before the cache changes (%j)', async next => {
    render(<ModuleProvider><div /></ModuleProvider>);
    await waitFor(() => expect(assignments()).toEqual([true, true, true]));
    await emit('terminal-auth-paused');
    await emit('terminal-credentials-updated', next);
    await emit('sync:status', { remoteAuthPaused: false });
    expect(assignments()).toEqual([false, false, false]);
    expect(till.integrations).toHaveBeenCalledOnce();
  },
);

it('uses the changed plugin revision only once when the heartbeat also ends a pause', async () => {
  const scope = 'org|branch|till';
  render(<ModuleProvider><div /></ModuleProvider>);
  await waitFor(() => expect(assignments()).toEqual([true, true, true]));
  await emit('plugins:observed', { scope, revision: 'before' });
  // The first revision replaces the unversioned startup answer.
  expect(till.integrations).toHaveBeenCalledTimes(2);
  till.integrations.mockClear();
  await emit('terminal-auth-paused');
  await emit('plugins:observed', { scope, revision: 'after' });
  await emit('sync:status', { remoteAuthPaused: false });
  expect(assignments()).toEqual([true, true, true]);
  expect(till.integrations).toHaveBeenCalledOnce();
});
