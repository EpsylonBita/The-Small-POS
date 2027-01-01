import { beforeEach, expect, it, vi } from 'vitest';
const config = { organization_id: 'org', branch_id: 'branch', terminal_id: 'till' };
const scope = JSON.stringify(Object.values(config));
const key = 'pos-complete-snapshot-v1:product_catalog';
const invoke = vi.fn();
const fetchFromAdmin = vi.fn();
let browser = false;
vi.mock('../../utils/api-helpers', () => ({ posApiGet: (path: string) => fetchFromAdmin(path) }));
vi.mock('../../../lib', () => ({ isBrowser: () => browser, getBridge: () => ({
  terminalConfig: { getFullConfig: async () => config }, invoke, adminApi: { fetchFromAdmin },
}) }));
vi.mock('../pos-module-warmup-access', () => ({ getOptionalWarmupModules: async () => new Set(['product_catalog']) }));

beforeEach(() => { browser = false; localStorage.clear(); vi.resetModules(); });

async function catalogue() {
  let stored: string | null = null;
  const server = {
    version: '1', content: '7' as string | undefined, price: 12, quantity: 9, variant: 4,
    mismatch: false, fail: false, move: false, diskFull: false, editOnSecondPage: false, pending: false,
  };
  const saves = vi.fn();
  invoke.mockImplementation(async (command, args) => {
    if (command === 'inventory_snapshot_overlays') return server.pending
      ? [{ table: 'products', id: 'a', data: { quantity: 6 } }] : [];
    if (command === 'product_catalog_snapshot_read') return stored;
    if (command === 'product_catalog_snapshot_save' && server.diskFull) throw new Error('disk full');
    if (command === 'product_catalog_snapshot_save') { stored = args.snapshot; saves(); }
  });
  fetchFromAdmin.mockImplementation(async (path: string) => {
    if (path.includes('sync-version')) return { success: true, data: { version: server.version, content_version: server.content } };
    const last = { hasMore: false, nextOffset: null };
    if (path.includes('product-categories')) return { success: true, data: { categories: [{ id: 'c' }], pagination: last } };
    const stock = path.includes('stock_only=true');
    const second = path.includes('offset=200');
    if (second && server.editOnSecondPage) server.pending = true;
    if (second && stock && server.fail) throw new Error('offline');
    if (second && stock && server.move) server.version = '3';
    const product = second
      ? { id: stock && server.mismatch ? 'unexpected' : 'b', quantity: 8, variants: [] }
      : { id: 'a', quantity: server.quantity, variants: [{ id: 'v', quantity: server.variant, ...(!stock && { sku: 'blue' }) }],
          ...(!stock && { price: server.price }) };
    return { success: true, data: { products: [product], ...(!stock && { scale_barcode_rules: [{ id: 'rule' }] }),
      pagination: second ? last : { hasMore: true, nextOffset: 200 } } };
  });
  const read = async (force = false, cached = false) =>
    (await import('../module-snapshots')).readModuleSnapshot('product_catalog', force, cached);
  await read();
  fetchFromAdmin.mockClear();
  saves.mockClear();
  return { server, read, saves, paths: () => fetchFromAdmin.mock.calls.map(([path]) => path) };
}

it.each(['2', '3'])('retries an unsaved price on stable revision %s before an offline restart', async version => {
  const { server, read, saves } = await catalogue();
  Object.assign(server, { version: '2', content: '8', price: 14, diskFull: true });
  expect((await read()).rows[0].price).toBe(14);
  Object.assign(server, { version, diskFull: false });
  await read();
  vi.resetModules();
  fetchFromAdmin.mockRejectedValue(new Error('offline'));
  expect((await read(false, true)).rows[0].price * 3).toBe(42);
  expect(saves).toHaveBeenCalledOnce();
});

it.each(['organization_inactive', 'organization_pending_deletion'])('keeps the scoped catalogue offline after %s', async code => {
  const { read, saves } = await catalogue();
  fetchFromAdmin.mockResolvedValueOnce({ success: false, status: 401, code });
  expect((await read()).rows[0].price).toBe(12);
  expect(saves).not.toHaveBeenCalled();
  vi.resetModules();
  fetchFromAdmin.mockRejectedValue(new Error('offline'));
  expect((await read(false, true)).rows[0].price).toBe(12);
});

it.each([401, 403])('still revokes the catalogue for a genuine access denial (%s)', async status => {
  const { read, saves } = await catalogue();
  fetchFromAdmin.mockResolvedValueOnce({ success: false, status, code: 'terminal_inactive' });
  await expect(read()).rejects.toThrow('Module access denied');
  expect(saves).toHaveBeenCalledOnce();
  vi.resetModules();
  fetchFromAdmin.mockRejectedValue(new Error('offline'));
  await expect(read(false, true)).rejects.toThrow('offline');
});

it('keeps the last complete prices when the opening version fails', async () => {
  const { server, read, saves, paths } = await catalogue();
  Object.assign(server, { version: '2', price: 20 });
  fetchFromAdmin.mockResolvedValueOnce({ success: false, status: 503 });
  expect((await read()).rows[0].price).toBe(12);
  expect(paths()).toHaveLength(1);
  expect(saves).not.toHaveBeenCalled();
});

it.each([false, true])('freezes stock when a local edit arrives during paging (forced %s)', async force => {
  const { server, read, saves } = await catalogue();
  Object.assign(server, { version: '2', quantity: 8, editOnSecondPage: true });
  expect((await read(force)).rows[0].quantity).toBe(6);
  expect(saves).not.toHaveBeenCalled();
  Object.assign(server, { pending: false, editOnSecondPage: false });
  expect((await read(false, true)).rows[0].quantity).toBe(9);
  expect((await read()).rows[0].quantity).toBe(8);
});

it('retries an unchanged full browser read after a quota failure', async () => {
  browser = true;
  const { server, read } = await catalogue();
  const set = vi.spyOn(Storage.prototype, 'setItem').mockImplementationOnce(() => { throw new Error('quota'); });
  try {
    Object.assign(server, { version: '2', content: undefined, price: 15 });
    expect((await read()).rows[0].price).toBe(15);
    expect(JSON.parse(localStorage.getItem(key)!).value.rows[0].price).toBe(12);
    server.version = '3';
    await read();
    expect(JSON.parse(localStorage.getItem(key)!).value.rows[0].price).toBe(15);
    expect(set).toHaveBeenCalledTimes(2);
  } finally { set.mockRestore(); }
});

it.each([false, true])('skips identical full browser writes (forced %s) but keeps price changes', async force => {
  browser = true;
  const { server, read } = await catalogue();
  const set = vi.spyOn(Storage.prototype, 'setItem');
  try {
    if (!force) Object.assign(server, { version: '2', content: undefined });
    await read(force);
    expect(set).not.toHaveBeenCalled();
    Object.assign(server, { version: '3', content: undefined, price: 15 });
    await read();
    expect(JSON.parse(localStorage.getItem(key)!).value.rows[0].price).toBe(15);
    expect(set).toHaveBeenCalledOnce();
  } finally { set.mockRestore(); }
});

it('merges stock pages by id, keeps product details and skips identical writes', async () => {
  const { server, read, saves, paths } = await catalogue();
  Object.assign(server, { version: '2', quantity: 7, variant: 0 });
  expect(await read()).toMatchObject({
    rows: [{ id: 'a', price: 12, quantity: 7, variants: [{ id: 'v', sku: 'blue', quantity: 0 }] }, { id: 'b' }],
    categories: [{ id: 'c' }], scaleBarcodeRules: [{ id: 'rule' }],
  });
  expect(paths().slice(1, -1)).toEqual(['/api/pos/products?limit=200&offset=0&stock_only=true',
    '/api/pos/products?limit=200&offset=200&stock_only=true']);
  server.version = '3';
  await read();
  expect(saves).toHaveBeenCalledTimes(1);
  fetchFromAdmin.mockClear();
  await read();
  expect(paths()).toEqual(['/api/pos/sync-version?module=product_catalog']);
});

it('reads in full after restart, content changes, missing content revision or a mismatched list', async () => {
  const { server, read, paths } = await catalogue();
  vi.resetModules();
  await read();
  for (const content of ['7', '8', undefined, '8']) {
    fetchFromAdmin.mockClear();
    Object.assign(server, { version: String(+server.version + 1), content, price: server.price + 1 });
    expect((await read()).rows[0].price).toBe(server.price);
    expect(paths().some(path => path.includes('stock_only'))).toBe(false);
  }
  Object.assign(server, { version: '6', mismatch: true, price: 99 });
  expect((await read()).rows[0].price).toBe(99);
  expect(paths().some(path => path.includes('stock_only'))).toBe(true);
});

it('discards failed and mixed stock pages without advancing the baseline', async () => {
  const { server, read, saves } = await catalogue();
  Object.assign(server, { version: '2', quantity: 1, variant: 0, fail: true });
  expect((await read()).rows[0].quantity).toBe(9);
  Object.assign(server, { fail: false, move: true });
  expect((await read()).rows[0].variants[0].quantity).toBe(4);
  expect(saves).not.toHaveBeenCalled();
  server.move = false;
  expect((await read()).rows[0].quantity).toBe(1);
});

it('moves the scoped legacy catalogue to SQLite once, even on an offline start', async () => {
  const legacy = { scope, version: '1', value: { rows: [{ id: 'old' }], categories: [] } };
  localStorage.setItem(key, JSON.stringify(legacy));
  let stored: string | null = null;
  invoke.mockImplementation(async (command, args) => {
    if (command === 'inventory_snapshot_overlays') return [];
    if (command === 'product_catalog_snapshot_read') return stored;
    if (command === 'product_catalog_snapshot_save') stored = args.snapshot;
  });
  const { readModuleSnapshot } = await import('../module-snapshots');
  expect(await readModuleSnapshot('product_catalog', false, true)).toEqual(legacy.value);
  expect(JSON.parse(stored!)).toEqual(legacy);
  expect(localStorage.getItem(key)).toBeNull();
  vi.resetModules();
  const restarted = await import('../module-snapshots');
  expect(await restarted.readModuleSnapshot('product_catalog', false, true)).toEqual(legacy.value);
});

it('displays the new price after a failed save and persists the next revision', async () => {
  const { server, read, saves } = await catalogue();
  Object.assign(server, { version: '2', content: '8', price: 13, diskFull: true });
  expect((await read()).rows[0].price).toBe(13);
  expect((await read()).rows[0].price).toBe(13);
  expect(saves).not.toHaveBeenCalled();
  Object.assign(server, { version: '3', content: '9', price: 14, diskFull: false });
  expect((await read()).rows[0].price).toBe(14);
  expect(saves).toHaveBeenCalledOnce();
  vi.resetModules();
  const restarted = await import('../module-snapshots');
  expect((await restarted.readModuleSnapshot('product_catalog', false, true)).rows[0].price).toBe(14);
});
