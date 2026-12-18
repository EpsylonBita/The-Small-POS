import React from 'react';
import i18n, { i18nReady } from '../../../lib/i18n';
import { act, cleanup, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { menuService } from '../MenuService';
import { observeMenuSync, resetMenuSnapshot, subscribeToMenuSnapshot } from '../menuSnapshot';
import { updateTerminalCredentialCache } from '../terminal-credentials';
import { useMenuVersionPolling } from '../../hooks/useMenuVersionPolling';

type Listener = (payload: unknown) => void;
const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  from: vi.fn(),
  toast: vi.fn(),
  listeners: new Map<string, Set<Listener>>(),
}));
vi.mock('../../../lib', () => ({
  isBrowser: () => false,
  isTauri: () => true,
  getBridge: () => ({ invoke: mocks.invoke }),
  onEvent: (name: string, listener: Listener) => {
    if (!mocks.listeners.has(name)) mocks.listeners.set(name, new Set());
    mocks.listeners.get(name)!.add(listener);
  },
  offEvent: (name: string, listener: Listener) => mocks.listeners.get(name)?.delete(listener),
}));
vi.mock('react-hot-toast', () => ({ toast: { success: mocks.toast } }));
vi.mock('../../../shared/supabase', () => ({
  isSupabaseConfigured: () => true, supabase: { from: mocks.from },
}));
vi.mock('../../utils/api-helpers', () => ({ posApiGet: vi.fn() }));

const row = { id: 'coffee', category_id: 'drinks', name: 'Coffee', is_customizable: true, price: 3 };
function emit(name: string, payload: unknown) {
  mocks.listeners.get(name)?.forEach(listener => listener(payload));
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}

beforeEach(() => {
  resetMenuSnapshot();
  updateTerminalCredentialCache({ terminalId: 't1', organizationId: 'o1', branchId: 'b1' });
  mocks.invoke.mockReset();
});
afterEach(() => {
  cleanup();
  mocks.listeners.clear();
  vi.useRealTimers();
});

describe('desktop menu snapshot reads', () => {
  it('reads each section once across parallel consumers and never retains derived lists across invalidation', async () => {
    const large = Array.from({ length: 1500 }, (_, i) => ({ ...row, id: String(i) }));
    mocks.invoke.mockImplementation(async channel => channel === 'menu:get-subcategories' ? large : []);
    const load = () => Promise.all([
      menuService.getMenuItems(), menuService.getMenuCategories(), menuService.getMenuCombos(),
      menuService.getIngredients(), menuService.getMenuItemsByCategory('drinks'),
      menuService.getCustomizableItems(), menuService.getMenuItemIngredients('coffee'),
    ]);
    const [a, b] = await Promise.all([load(), load(), load()]);
    expect(mocks.invoke).toHaveBeenCalledTimes(5);
    expect(a[0]).toBe(b[0]);
    expect(a[0]).toHaveLength(1500);
    expect(a[4]).toHaveLength(1500);
    expect(a[5]).toHaveLength(1500);
    menuService.clearCacheEntry('menu_items');
    mocks.invoke.mockResolvedValue([]);
    expect(await menuService.getMenuItemsByCategory('drinks')).toEqual([]);
    expect(await menuService.getCustomizableItems()).toEqual([]);
    // Sequential native reads still consult SQLite for the current menu epoch.
    expect(mocks.invoke).toHaveBeenCalledTimes(7);
  });

  it('retries a failed IPC read without leaking the previous native menu epoch', async () => {
    vi.useFakeTimers();
    mocks.invoke.mockResolvedValueOnce([row]).mockRejectedValueOnce(new Error('IPC unavailable')).mockResolvedValue([]);
    const initial = await menuService.getMenuItems();
    vi.advanceTimersByTime(301000);
    expect(initial[0].id).toBe('coffee');
    expect(await menuService.getMenuItems()).toEqual([]);
    expect(menuService.getLoadingStatus().menuItems).toBe('error');
    expect(await menuService.getMenuItems()).toEqual([]);
    expect(await menuService.getMenuItems()).toEqual([]);
    expect(menuService.getLoadingStatus().menuItems).toBe('loaded');
    expect(mocks.from).not.toHaveBeenCalled();
    expect(mocks.invoke).toHaveBeenCalledTimes(4);
  });

  it.each(['terminalId', 'organizationId', 'branchId'])('drops both cached and pending data when %s changes', async field => {
    const old = deferred<unknown[]>();
    mocks.invoke.mockResolvedValueOnce([{ id: 'old' }]).mockReturnValueOnce(old.promise).mockResolvedValue([]);
    await menuService.getMenuCategories();
    const pending = menuService.getMenuItems();
    updateTerminalCredentialCache({ [field]: 'replacement' });
    expect(await menuService.getMenuCategories()).toEqual([]);
    old.resolve([row]);
    expect(await pending).toEqual([]);
    expect(await menuService.getMenuItems()).toEqual([]);
    expect(mocks.invoke).toHaveBeenCalledTimes(4);
  });

  it('cannot put an obsolete read back after a new version has finished', async () => {
    const old = deferred<unknown[]>();
    mocks.invoke.mockReturnValueOnce(old.promise).mockResolvedValue([{ ...row, name: 'New' }]);
    const pending = menuService.getMenuItems();
    observeMenuSync({ updated: true, version: 'new' });
    const fresh = await menuService.getMenuItems();
    old.resolve([row]);
    expect(await pending).toBe(fresh);
    expect(await menuService.getMenuItems()).toEqual(fresh);
    expect(fresh[0].name).toBe('New');
    expect(mocks.invoke).toHaveBeenCalledTimes(3);
  });

  it('does not join or apply a sync from a previous terminal', async () => {
    const first = deferred<unknown>();
    const second = deferred<unknown>();
    mocks.invoke.mockReturnValueOnce(first.promise).mockReturnValueOnce(second.promise);
    const earlier = menuService.syncMenu();
    updateTerminalCredentialCache({ terminalId: 'alternative' });
    const current = menuService.syncMenu();
    first.resolve({ success: true, updated: true, version: 'old' });
    expect((await earlier).errorCode).toBe('menu_scope_changed');
    expect(menuService.syncMenu()).toBe(current);
    second.resolve({ success: true, updated: true, version: 'new' });
    expect((await current).version).toBe('new');
    expect(mocks.invoke).toHaveBeenCalledTimes(2);
  });

  it('shares a manual sync, preserves failures, and avoids eager reads after offline or unchanged responses', async () => {
    observeMenuSync({ updated: true, version: 'same' });
    mocks.invoke.mockResolvedValueOnce([row])
      .mockResolvedValueOnce({ success: true, updated: false, offline: true })
      .mockResolvedValueOnce({ success: true, updated: false, version: 'same' })
      .mockResolvedValueOnce({ success: false, errorCode: 'invalid_terminal_credentials' })
      .mockResolvedValueOnce({ success: true, updated: true, version: 'new' })
      .mockResolvedValueOnce([]);
    const initial = await menuService.getMenuItems();
    const [a, b] = await Promise.all([menuService.syncMenu(), menuService.syncMenu()]);
    expect(a).toBe(b);
    expect(a.offline).toBe(true);
    expect((await menuService.syncMenu()).updated).toBe(false);
    expect((await menuService.syncMenu()).errorCode).toBe('invalid_terminal_credentials');
    expect(initial[0].id).toBe('coffee');
    expect(mocks.invoke).toHaveBeenCalledTimes(4);
    expect((await menuService.syncMenu()).updated).toBe(true);
    expect(mocks.invoke).toHaveBeenCalledTimes(5);
    expect(await menuService.getMenuItems()).toEqual([]);
    expect(mocks.invoke).toHaveBeenCalledTimes(6);
  });
});

describe('native menu updates', () => {
  it('uses the current language at delivery, once per confirmed menu version', async () => {
    await i18nReady;
    const previous = i18n.language;
    try {
      await i18n.changeLanguage('el');
      renderHook(() => useMenuVersionPolling({ trackStatus: false }));
      const event = { success: true, updated: true, source: 'menu_version_monitor', version: 'a' };
      emit('menu:version-checked', event);
      await i18n.changeLanguage('en');
      emit('menu:version-checked', event);
      emit('menu:version-checked', { ...event, version: 'b' });
      expect(mocks.toast.mock.calls).toEqual([['Το μενού συγχρονίστηκε'], ['Menu synced successfully']]);
    } finally {
      await i18n.changeLanguage(previous);
    }
  });

  it('detects an unseen native hash, branch changes and admin host replacement while mounted', async () => {
    renderHook(() => useMenuVersionPolling({ trackStatus: false }));
    observeMenuSync({ updated: true, version: 'old' });
    const refresh = vi.fn();
    const unsubscribe = subscribeToMenuSnapshot(refresh);
    emit('menu:sync', { updated: false, version: 'new' });
    emit('menu:sync', { updated: false, version: 'new' });
    expect(refresh).toHaveBeenCalledTimes(1);
    emit('terminal-config-updated', {});
    updateTerminalCredentialCache({ branchId: 'next' });
    await Promise.resolve();
    expect(refresh).toHaveBeenCalledTimes(2);
    emit('terminal-credentials-updated', {});
    emit('terminal-config-updated', {});
    await Promise.resolve();
    expect(refresh).toHaveBeenCalledTimes(3);
    unsubscribe();
  });

  it.each([true, false])('refreshes all listeners once for paired signals, monitor first = %s', async monitorFirst => {
    mocks.invoke.mockResolvedValue([row]);
    let renders = 0;
    const hook = renderHook(() => {
      renders++;
      return useMenuVersionPolling({ trackStatus: false });
    }, { wrapper: React.StrictMode });
    const initialRenders = renders;
    const load = vi.fn(() => menuService.getMenuItems());
    const unsubscribeA = subscribeToMenuSnapshot(load);
    const unsubscribeB = subscribeToMenuSnapshot(load);
    const payload = { success: true, source: 'menu_version_monitor', version: 'hash', updated: true };
    const channels = ['menu:version-checked', 'menu:sync'];
    for (const channel of monitorFirst ? channels : channels.reverse()) {
      await act(async () => emit(channel, { ...payload }));
    }
    expect(load).toHaveBeenCalledTimes(2);
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
    expect(mocks.toast).toHaveBeenCalledTimes(1);
    expect(renders).toBe(initialRenders);
    await act(async () => emit('menu:version-checked', { success: false, updated: true, version: 'bad' }));
    await act(async () => emit('menu:sync', { updated: false }));
    expect(load).toHaveBeenCalledTimes(2);
    for (let i = 0; i < 2; i++) {
      await act(async () => emit('menu:sync', { table: 'subcategories', id: 'coffee', action: 'update' }));
    }
    expect(load).toHaveBeenCalledTimes(6);
    expect(mocks.invoke).toHaveBeenCalledTimes(3);
    unsubscribeA();
    unsubscribeB();
    hook.unmount();
    expect(mocks.listeners.get('menu:sync')?.size).toBe(0);
    expect(mocks.listeners.get('menu:version-checked')?.size).toBe(0);
  });

  it('invalidates changes while all menu screens are closed and on sign-out', async () => {
    const hook = renderHook((enabled: boolean) => useMenuVersionPolling({ enabled }), { initialProps: true });
    mocks.invoke.mockResolvedValueOnce([row]).mockResolvedValueOnce([{ ...row, name: 'New' }]).mockResolvedValue([]);
    await menuService.getMenuItems();
    act(() => emit('menu:sync', { table: 'subcategories', action: 'update' }));
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
    expect((await menuService.getMenuItems())[0].name).toBe('New');
    hook.rerender(false);
    expect(await menuService.getMenuItems()).toEqual([]);
  });
});
