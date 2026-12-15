import React from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { rememberStorePlugins, storePlugins } from '../../services/store-acquisitions';
import MenuManagementPage from '../MenuManagementPage';

const { get, update, getItems, identity } = vi.hoisted(() => ({
  get: vi.fn(), update: vi.fn(), getItems: vi.fn(),
  identity: { organizationId: 'org', branchId: 'branch', terminalId: 'till' },
}));
vi.mock('../../utils/api-helpers', () => ({ posApiGet: get }));
vi.mock('../../services/terminal-credentials', () => ({ getCachedTerminalCredentials: () => identity }));
vi.mock('../../../lib', () => ({
  getBridge: () => ({ menu: { getCategories: async () => [], getSubcategories: getItems, updateSubcategory: update } }),
  onEvent: vi.fn(), offEvent: vi.fn(),
}));
vi.mock('react-i18next', async importOriginal => ({
  ...await importOriginal<typeof import('react-i18next')>(),
  useTranslation: () => ({
    t: (key: string, options?: string | { platform?: string }) =>
      typeof options === 'string' ? options : options?.platform ? `${key} ${options.platform}` : key,
    i18n: { language: 'en' },
  }),
}));

const id = '00000000-0000-4000-8000-000000000001';
const item = { id, name: 'Coffee', is_available: true, base_price: 2 };
const unlinked = { item_id: id, state: 'not_linked' };
const row = (state: string, enabled = true, revision = 1) => ({
  item_id: id, state, enabled, updated_at: `2026-12-01T08:00:0${revision}Z`,
});
const platform = (plugin: string, ...items: unknown[]) => ({ plugin, items });
const response = (...platforms: ReturnType<typeof platform>[]) => ({
  success: true, data: { success: true, platforms },
});
const line = (key: string, name = 'Wolt') => `platformItemAvailability.${key} ${name}`;
const advance = (ms: number) => act(async () => { await vi.advanceTimersByTimeAsync(ms); });
const press = (name: string) => act(async () => { fireEvent.click(screen.getByRole('button', { name })); });

async function openItems() {
  await act(async () => { render(<MenuManagementPage />); });
  expect(get).not.toHaveBeenCalled();
  await press('Menu Items');
  expect(screen.getByText('Coffee')).toBeInTheDocument();
  await advance(200);
}

describe('Platform item availability on Windows Menu Management', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(document, 'hasFocus').mockReturnValue(true);
    identity.terminalId += '-new';
    get.mockReset().mockResolvedValue(response());
    getItems.mockReset().mockResolvedValue([item]);
    update.mockReset().mockResolvedValue({ success: true, queued: true });
  });
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it('reads an unknown store and tracks a product switch in both directions', async () => {
    expect(storePlugins()).toBeNull();
    get.mockResolvedValue(response(platform('wolt', row('sent'))));
    await openItems();
    expect(get).toHaveBeenCalledWith(`/pos/platform-item-availability?ids=${id}`);
    expect(screen.getByText(line('sent.available'))).toBeInTheDocument();

    await press('Disable');
    expect(update).toHaveBeenCalledWith(id, { is_available: false });
    expect(screen.getByText(line('awaitingSync'))).toBeInTheDocument();
    expect(screen.queryByText(line('sent.available'))).toBeNull();

    get.mockResolvedValue(response(platform('wolt', row('pending', false, 2))));
    await advance(30_000);
    expect(screen.getByText(line('pending.soldOut'))).toBeInTheDocument();
    get.mockResolvedValue(response(platform('wolt', row('sent', false, 3))));
    await advance(30_000);
    expect(screen.getByText(line('sent.soldOut'))).toBeInTheDocument();

    get.mockResolvedValue(response(platform('wolt', row('pending', true, 4))));
    await press('Enable');
    expect(update).toHaveBeenLastCalledWith(id, { is_available: true });
    expect(screen.getByText(line('pending.available'))).toBeInTheDocument();
    get.mockResolvedValue(response(platform('wolt', row('sent', true, 5))));
    await advance(30_000);
    expect(screen.getByText(line('sent.available'))).toBeInTheDocument();
  });

  it('waits for a new receipt after a rapid undo and acknowledges each platform independently', async () => {
    const initial = response(platform('wolt', row('sent')), platform('box', row('sent')));
    get.mockResolvedValue(initial);
    await openItems();
    expect(screen.getByText(line('sent.available'))).toBeInTheDocument();
    expect(screen.getByText(line('sent.available', 'BOX'))).toBeInTheDocument();

    await press('Disable');
    await press('Enable');
    expect(screen.getByText(line('awaitingSync'))).toBeInTheDocument();
    expect(screen.getByText(line('awaitingSync', 'BOX'))).toBeInTheDocument();
    expect(screen.queryByText(line('sent.available'))).toBeNull();

    get.mockResolvedValue(response(platform('wolt', row('sent', true, 2)), platform('box', row('sent'))));
    await advance(30_000);
    expect(screen.getByText(line('sent.available'))).toBeInTheDocument();
    expect(screen.getByText(line('awaitingSync', 'BOX'))).toBeInTheDocument();
    get.mockResolvedValue(response(platform('wolt', row('sent', true, 2)), platform('box', row('sent', true, 3))));
    await advance(30_000);
    expect(screen.getByText(line('sent.available', 'BOX'))).toBeInTheDocument();
  });

  it('shows unpaired rows for either switch value and ignores unknown platforms and states', async () => {
    get.mockResolvedValue(response(
      platform('wolt', unlinked), platform('efood', row('future_state')),
      platform('box', row('sent', false)), platform('future_provider', unlinked),
    ));
    await openItems();
    expect(screen.getAllByText(/platformItemAvailability/)).toHaveLength(1);
    expect(screen.getByText(line('notLinked'))).toBeInTheDocument();
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(1);

    await press('Disable');
    expect(screen.getAllByText(/platformItemAvailability/)).toHaveLength(2);
    expect(screen.getByText(line('notLinked'))).toBeInTheDocument();
    expect(screen.getByText(line('awaitingSync', 'BOX'))).toBeInTheDocument();
  });

  it('shows a paired product that has sent nothing and waits for the server after it is switched off', async () => {
    get.mockResolvedValue(response(platform('wolt', { item_id: id, state: 'linked' })));
    await openItems();
    expect(screen.getByText(line('linked'))).toBeInTheDocument();
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(1);

    await press('Disable');
    expect(update).toHaveBeenCalledWith(id, { is_available: false });
    expect(screen.getByText(line('awaitingSync'))).toBeInTheDocument();
    expect(screen.queryByText(line('linked'))).toBeNull();
    await advance(30_000);
    expect(screen.getByText(line('awaitingSync'))).toBeInTheDocument();

    get.mockResolvedValue(response(platform('wolt', row('pending', false, 2))));
    await advance(30_000);
    expect(screen.getByText(line('pending.soldOut'))).toBeInTheDocument();
  });

  it('returns to paired after a rapid undo on a product that has sent nothing', async () => {
    get.mockResolvedValue(response(platform('wolt', { item_id: id, state: 'linked' })));
    await openItems();
    await press('Disable');
    await press('Enable');
    expect(screen.getByText(line('linked'))).toBeInTheDocument();
    expect(screen.queryByText(line('awaitingSync'))).toBeNull();
    const reads = get.mock.calls.length;
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(reads);
  });

  it('skips requests and status lines when the known store has no platform plugin', async () => {
    rememberStorePlugins([{ plugin_id: 'wolt', category: 'delivery', branch_id: identity.branchId, is_purchased: false }]);
    expect(storePlugins()).toEqual([]);
    await openItems();
    await press('Disable');
    await press('Refresh menu');
    await advance(60_000);
    expect(update).toHaveBeenCalledWith(id, { is_available: false });
    expect(get).not.toHaveBeenCalled();
    expect(screen.queryByText(/platformItemAvailability/)).toBeNull();
  });

  it('leaves an omitted product out of the platform status display', async () => {
    get.mockResolvedValue(response(platform('wolt')));
    await openItems();
    await press('Disable');
    expect(update).toHaveBeenCalledWith(id, { is_available: false });
    expect(screen.queryByText(/platformItemAvailability/)).toBeNull();
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(2);
  });

  it('stops reads on an empty platform list until focus or manual refresh', async () => {
    await openItems();
    expect(get).toHaveBeenCalledTimes(1);
    await press('Disable');
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(1);
    expect(screen.queryByText(/platformItemAvailability/)).toBeNull();

    act(() => { window.dispatchEvent(new Event('focus')); });
    await advance(200);
    expect(get).toHaveBeenCalledTimes(2);
    await press('Refresh menu');
    await advance(200);
    expect(get).toHaveBeenCalledTimes(3);
  });

  it.each([401, 403, 404])('hides unavailable status after a %s and leaves the switch usable', async status => {
    get.mockResolvedValue({ success: false, status });
    await openItems();
    await press('Disable');
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(1);
    expect(update).toHaveBeenCalledWith(id, { is_available: false });
    expect(screen.queryByText(/platformItemAvailability/)).toBeNull();
  });

  it('leaves the product toggle usable when a status read fails', async () => {
    get.mockRejectedValue(new Error('network'));
    await openItems();
    expect(screen.queryByText(/platformItemAvailability/)).toBeNull();
    expect(screen.getByRole('button', { name: 'Disable' })).toBeEnabled();
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(1);
    await press('Disable');
    expect(update).toHaveBeenCalledWith(id, { is_available: false });
    expect(screen.getByRole('button', { name: 'Enable' })).toBeEnabled();
  });

  it('ignores superseded responses and hides status while offline', async () => {
    let releaseOld!: (body: ReturnType<typeof response>) => void;
    get.mockImplementationOnce(() => new Promise(resolve => { releaseOld = resolve; }));
    get.mockResolvedValue(response(platform('wolt', row('sent', false))));
    await openItems();
    await press('Disable');
    expect(screen.getByText(line('sent.soldOut'))).toBeInTheDocument();
    await act(async () => { releaseOld(response(platform('wolt', row('pending', false)))); });
    expect(screen.queryByText(line('pending.soldOut'))).toBeNull();
    expect(screen.getByText(line('sent.soldOut'))).toBeInTheDocument();
    act(() => { window.dispatchEvent(new Event('offline')); });
    expect(screen.queryByText(/platformItemAvailability/)).toBeNull();
    await advance(60_000);
    expect(get).toHaveBeenCalledTimes(2);
  });

  it('requests only valid visible product IDs in batches of at most 100', async () => {
    const items = Array.from({ length: 101 }, (_, index) => ({
      ...item, id: `00000000-0000-4000-8000-${String(index + 1).padStart(12, '0')}`, name: index ? `Dish ${index}` : 'Coffee',
    }));
    getItems.mockResolvedValue([...items, { ...item, id: 'old-local-id', name: 'Old dish' }]);
    get.mockResolvedValue(response(platform('wolt')));
    await openItems();
    expect(get).toHaveBeenCalledTimes(2);
    const batches = get.mock.calls.map(([path]) => new URL(path, 'https://pos.test').searchParams.get('ids')!.split(','));
    expect(batches.map(batch => batch.length)).toEqual([100, 1]);
    expect(batches.flat()).toEqual(items.map(row => row.id));
  });
});
