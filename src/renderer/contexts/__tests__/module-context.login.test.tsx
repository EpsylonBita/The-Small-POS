import React from 'react';
import { act, cleanup, render, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useAcquiredModules } from '../../hooks/useAcquiredModules';
import { clearTerminalCredentialCache, updateTerminalCredentialCache } from '../../services/terminal-credentials';
import { ModuleProvider, useModules } from '../module-context';

const native = vi.hoisted(() => ({
  bridge: {
    terminalConfig: { getOrganizationId: async () => 'org', getBusinessType: async () => 'restaurant' },
    modules: { fetchFromAdmin: vi.fn() },
  },
  listeners: new Map<string, (payload: unknown) => void>(),
}));

vi.mock('../../../lib', () => ({
  getBridge: () => native.bridge,
  onEvent: (name: string, listener: (payload: unknown) => void) => native.listeners.set(name, listener),
  offEvent: (name: string) => native.listeners.delete(name),
}));

const identity = { organizationId: 'org', branchId: 'branch', terminalId: 'till' };
const adminDashboardUrl = 'https://admin.test';
const snapshot = {
  scopeVersion: 3,
  ...identity,
  adminDashboardUrl,
  businessType: 'restaurant',
  enabledModuleIds: ['tables'],
  lockedModuleIds: [],
  lockedModulePlans: {},
};
const snapshotKey = `pos-store-modules-v3:${JSON.stringify([3, 'org', 'branch', 'till', adminDashboardUrl])}`;

function rememberModules(timestamp = Date.now(), overrides: Partial<typeof snapshot> = {}) {
  localStorage.setItem(snapshotKey, JSON.stringify({ ...snapshot, timestamp, ...overrides }));
}

function reply(ids: string[]) {
  return { success: true, identityMatch: true, modules: {
    organization_id: identity.organizationId,
    timestamp: 'now',
    modules: ids.map(module_id => ({
      module_id, display_name: module_id, pos_enabled: true, is_purchased: true,
      show_in_navigation: true, category: 'vertical', route: `/${module_id}`, sort_order: 1,
    })),
  } };
}

function holdServerReply() {
  let respond!: (value: ReturnType<typeof reply>) => void;
  const pending = new Promise<ReturnType<typeof reply>>(resolve => { respond = resolve; });
  native.bridge.modules.fetchFromAdmin.mockReturnValue(pending);
  return (ids: string[]) => act(async () => respond(reply(ids)));
}

function observeLogin() {
  const renders: boolean[] = [];
  function ActiveLane() {
    renders.push(useAcquiredModules().hasTablesModule);
    return null;
  }
  const tree = (signedIn: boolean) => (
    <ModuleProvider>{signedIn ? <ActiveLane /> : null}</ModuleProvider>
  );
  const view = render(tree(false));
  return { renders, signIn: () => view.rerender(tree(true)) };
}

function observeScope() {
  const renders: { known: boolean; ids: string[]; loading: boolean }[] = [];
  function Probe() {
    const { enabledModules, isLoading, modulesKnownForScope } = useModules();
    renders.push({
      known: modulesKnownForScope,
      ids: enabledModules.map(entry => entry.module.id),
      loading: isLoading,
    });
    return null;
  }
  render(<ModuleProvider><Probe /></ModuleProvider>);
  return renders;
}

beforeEach(() => {
  native.bridge.modules.fetchFromAdmin.mockReset();
  localStorage.setItem('admin_dashboard_url', adminDashboardUrl);
});

afterEach(() => {
  cleanup();
  clearTerminalCredentialCache();
  localStorage.clear();
  native.listeners.clear();
});

it('shows cached tables on the first signed-in render when PIN login completes the scope', async () => {
  rememberModules();
  const finish = holdServerReply();
  const till = observeLogin();
  await act(async () => {});

  updateTerminalCredentialCache(identity);
  till.signIn();
  await act(async () => native.listeners.get('modules:refresh-needed')?.({ reason: 'sync_complete' }));
  await finish(['tables']);

  expect(till.renders.at(-1)).toBe(true);
  expect(till.renders).not.toContain(false);
});

it('shows cached tables at login after the paired till was offline for days', async () => {
  updateTerminalCredentialCache(identity);
  rememberModules(Date.now() - 3 * 24 * 60 * 60 * 1000);
  const finish = holdServerReply();
  const till = observeLogin();
  await waitFor(() => expect(native.bridge.modules.fetchFromAdmin).toHaveBeenCalled());

  till.signIn();
  await finish(['tables']);

  expect(till.renders.at(-1)).toBe(true);
  expect(till.renders).not.toContain(false);
});

it('keeps tables visible from the snapshot through an identity settings notification at login', async () => {
  updateTerminalCredentialCache(identity);
  rememberModules();
  const finish = holdServerReply();
  const till = observeLogin();
  await waitFor(() => expect(native.bridge.modules.fetchFromAdmin).toHaveBeenCalled());

  await act(async () => native.listeners.get('terminal-settings-updated')?.({ key: 'terminal.terminal_id' }));
  till.signIn();
  await finish(['tables']);

  await waitFor(() => expect(till.renders.at(-1)).toBe(true));
  expect(till.renders).not.toContain(false);
});

it('publishes a paired till snapshot on the first render before any native reply', async () => {
  updateTerminalCredentialCache(identity);
  rememberModules();
  const finish = holdServerReply();
  const renders = observeScope();

  expect(renders[0]).toEqual({ known: true, ids: ['tables', 'dashboard'], loading: false });
  await finish(['tables']);
});

it.each<Partial<typeof snapshot>>([
  { organizationId: 'other-org' },
  { branchId: 'other-branch' },
  { terminalId: 'other-till' },
  { adminDashboardUrl: 'https://other-admin.test' },
  { scopeVersion: 2 },
])('rejects a snapshot with mismatched metadata %j even at the matching key', async mismatch => {
  updateTerminalCredentialCache(identity);
  rememberModules(Date.now(), mismatch);
  native.bridge.modules.fetchFromAdmin.mockResolvedValue({ success: false, error: 'offline' });
  const renders = observeScope();

  await act(async () => {});
  expect(renders.length).toBeGreaterThan(0);
  expect(renders.every(state => !state.known && state.ids.join(',') === 'dashboard')).toBe(true);
});

it('starts core-only without a snapshot and distinguishes a confirmed core-only scope', async () => {
  updateTerminalCredentialCache(identity);
  const finish = holdServerReply();
  const renders = observeScope();
  await waitFor(() => expect(native.bridge.modules.fetchFromAdmin).toHaveBeenCalled());

  expect(renders.at(-1)).toEqual({ known: false, ids: ['dashboard'], loading: false });
  await finish([]);
  expect(renders.at(-1)).toEqual({ known: true, ids: ['dashboard'], loading: false });
});

it('settles loading when native identity validation invalidates a restored snapshot', async () => {
  updateTerminalCredentialCache(identity);
  rememberModules();
  native.bridge.modules.fetchFromAdmin.mockResolvedValue({ success: false, identityMatch: false });
  const renders = observeScope();

  expect(renders[0]).toEqual({ known: true, ids: ['tables', 'dashboard'], loading: false });
  await waitFor(() => expect(renders.at(-1)).toEqual({ known: false, ids: ['dashboard'], loading: false }));
  expect(localStorage.getItem(snapshotKey)).toBeNull();
});

it('updates a known snapshot when a module refresh reports tables were removed', async () => {
  updateTerminalCredentialCache(identity);
  rememberModules();
  const finish = holdServerReply();
  const renders = observeScope();
  await finish(['tables']);

  native.bridge.modules.fetchFromAdmin.mockResolvedValueOnce(reply([]));
  await act(async () => native.listeners.get('modules:refresh-needed')?.({ reason: 'module_changed' }));

  expect(native.bridge.modules.fetchFromAdmin).toHaveBeenCalledTimes(2);
  expect(renders.at(-1)).toEqual({ known: true, ids: ['dashboard'], loading: false });
  expect(JSON.parse(localStorage.getItem(snapshotKey)!).enabledModuleIds).toEqual(['dashboard']);
});
