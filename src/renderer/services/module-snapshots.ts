import { getBridge, isBrowser } from '../../lib';
import { posApiGet } from '../utils/api-helpers';
import { getOptionalWarmupModules } from './pos-module-warmup-access';
import { fetchAllPages, SnapshotAccessError, VersionedSnapshot, type Snapshot } from './versioned-snapshot';
import type { ScaleBarcodeRule } from '../../../../shared/services/BarcodeService';

type Row = Record<string, any>;
type Module = 'inventory' | 'product_catalog';
type Data = { rows: Row[]; categories: Row[]; scaleBarcodeRules?: ScaleBarcodeRule[] };
type Overlay = { table: string; id: string; data: Row };
const engines = new Map<Module, VersionedSnapshot<Data>>();
const storageKey = (module: Module) => `pos-complete-snapshot-v1:${module}`;
async function request(path: string): Promise<Row> {
  const result: any = isBrowser() ? await posApiGet(path) : await getBridge().adminApi.fetchFromAdmin(path, { method: 'GET' });
  if (result?.status === 401 && (result.code === 'organization_inactive' || result.code === 'organization_pending_deletion')) {
    throw new Error('Business account unavailable');
  }
  if ([401, 403].includes(result?.status)) throw new SnapshotAccessError('Module access denied');
  if (!result?.success || result.data?.success === false || result.meta?.source === 'cache') throw new Error(result?.error || 'Fresh snapshot unavailable');
  return result.data;
}
function mergeStock(current: Data, stock: Row[]): Data | null {
  const products = new Map(stock.map(row => [row.id, row]));
  if (stock.length !== current.rows.length || products.size !== stock.length) return null;
  let changed = false;
  const rows: Row[] = [];
  for (const product of current.rows) {
    const update = products.get(product.id);
    if (!update || update.quantity === undefined || !Array.isArray(update.variants)) return null;
    let productChanged = product.quantity !== update.quantity;
    products.delete(product.id);
    const variants: Row[] = product.variants ?? [];
    const quantities = new Map<string, number | null>();
    for (const variant of update.variants) quantities.set(variant.id, variant.quantity);
    if (quantities.size !== variants.length || quantities.size !== update.variants.length) return null;
    const nextVariants: Row[] = [];
    for (const variant of variants) {
      const quantity = quantities.get(variant.id);
      if (quantity === undefined) return null;
      quantities.delete(variant.id);
      if (quantity !== variant.quantity) productChanged = true;
      nextVariants.push(quantity === variant.quantity ? variant : { ...variant, quantity });
    }
    if (productChanged) changed = true;
    rows.push(productChanged ? { ...product, quantity: update.quantity, variants: nextVariants } : product);
  }
  return changed ? { ...current, rows } : current;
}

async function hasPending(module: Module): Promise<boolean> {
  if (isBrowser()) return false;
  const overlays = await getBridge().invoke('inventory_snapshot_overlays') as Overlay[];
  return overlays.some(item => item.table === (module === 'inventory' ? 'inventory_adjustments' : 'products'));
}

function engine(module: Module): VersionedSnapshot<Data> {
  if (!engines.has(module)) engines.set(module, new VersionedSnapshot<Data>({
    hasPending: () => hasPending(module),
    version: async () => {
      const data = await request(`/api/pos/sync-version?module=${module}`);
      if (typeof data?.version !== 'string' || !data.version) throw new Error('Snapshot version unavailable');
      return module === 'product_catalog' && typeof data.content_version === 'string' && data.content_version
        ? { version: data.version, content: data.content_version } : data.version;
    },
    fetch: async baseline => {
      const endpoint = module === 'inventory' ? 'inventory' : 'products';
      let scaleBarcodeRules: ScaleBarcodeRule[] | undefined;
      const readRows = (stockOnly: boolean) => fetchAllPages<Row>(async offset => {
        const data = await request(`/api/pos/${endpoint}?limit=200&offset=${offset}${stockOnly ? '&stock_only=true' : ''}`);
        if (!Array.isArray(data[endpoint]) || typeof data.pagination?.hasMore !== 'boolean') throw new Error('Incomplete snapshot response');
        if (module === 'product_catalog' && offset === 0 && Array.isArray(data.scale_barcode_rules)) scaleBarcodeRules = data.scale_barcode_rules;
        return { rows: data[endpoint], pagination: data.pagination };
      });
      if (baseline) {
        const merged = mergeStock(baseline, await readRows(true));
        if (merged) return merged;
      }
      const rows = await readRows(false);
      const categories = module === 'product_catalog' ? await fetchAllPages<Row>(async offset => {
        const data = await request(`/api/pos/product-categories?limit=200&offset=${offset}`);
        if (!Array.isArray(data.categories) || typeof data.pagination?.hasMore !== 'boolean') throw new Error('Incomplete categories response');
        return { rows: data.categories, pagination: data.pagination };
      }) : [];
      return { rows, categories, ...(scaleBarcodeRules ? { scaleBarcodeRules } : {}) };
    },
    load: async scope => {
      const key = storageKey(module);
      const native = module === 'product_catalog' && !isBrowser();
      if (native) {
        try {
          const raw = await getBridge().invoke('product_catalog_snapshot_read', { scope });
          if (raw) return JSON.parse(raw) as Snapshot<Data>;
        } catch (error) { console.warn('Catalogue cache read failed', error); }
      }
      let legacy: Snapshot<Data> | null;
      try { legacy = JSON.parse(localStorage.getItem(key) || 'null'); } catch { return null; }
      if (legacy?.scope !== scope) return null;
      if (native) {
        try {
          await getBridge().invoke('product_catalog_snapshot_save', { scope, snapshot: JSON.stringify(legacy) });
          localStorage.removeItem(key);
        } catch (error) { console.warn('Catalogue migration deferred', error); }
      }
      return legacy;
    },
    save: async (value, scope, previous) => {
      try {
        if (module === 'product_catalog' && !isBrowser()) {
          await getBridge().invoke('product_catalog_snapshot_save', { scope, snapshot: value && JSON.stringify(value) });
          localStorage.removeItem(storageKey(module));
        } else if (value) {
          if (previous && JSON.stringify(previous.value) === JSON.stringify(value.value)) return;
          localStorage.setItem(storageKey(module), JSON.stringify(value));
        } else localStorage.removeItem(storageKey(module));
      } catch (error) {
        if (module !== 'product_catalog') throw error;
        console.warn('Catalogue cache write failed', error);
        return false as const;
      }
    },
  }));
  return engines.get(module)!;
}

export function overlayPendingRows(rows: Row[], overlays: Overlay[], module: Module): Row[] {
  return rows.map(original => {
    const row = { ...original };
    for (const item of overlays) {
      if (module === 'product_catalog' && item.table === 'products' && item.id === row.id) row.quantity = Number(item.data.quantity);
      if (module === 'inventory' && item.table === 'inventory_adjustments' && item.data.product_id === (row.product_id || row.id)) {
        row.stock_quantity = Number(row.stock_quantity ?? row.quantity ?? 0) + Number(item.data.adjustment || 0);
      }
    }
    return row;
  });
}

export async function readModuleSnapshot(module: Module, force = false, preferCached = false): Promise<Data> {
  const bridge = getBridge();
  const config = await bridge.terminalConfig.getFullConfig() as Record<string, unknown>;
  const scope = JSON.stringify([config?.organization_id, config?.branch_id, config?.terminal_id]);
  const access = await getOptionalWarmupModules(config);
  if (!config?.organization_id || !config?.branch_id || !config?.terminal_id || !access.has(module === 'inventory' ? 'inventory' : 'product_catalog')) {
    await engine(module).revoke(scope);
    throw new SnapshotAccessError('Module unavailable for current terminal');
  }
  const relevantPending = await hasPending(module);
  // Freeze the raw baseline while unresolved deltas exist. A retry may already
  // have reached the server; replacing that baseline could apply it twice.
  const cached = relevantPending || preferCached ? await engine(module).cached(scope) : null;
  const data = cached ?? await engine(module).read(scope, force);
  // Read all unresolved mutations locally, including failed/conflicted entries.
  // Keep the stored snapshot raw so repeated reads never apply a delta twice.
  const overlays = isBrowser() ? [] : await bridge.invoke('inventory_snapshot_overlays') as Overlay[];
  const current = await bridge.terminalConfig.getFullConfig() as Record<string, unknown>;
  if (scope !== JSON.stringify([current?.organization_id, current?.branch_id, current?.terminal_id])) {
    await engine(module).revoke(scope);
    throw new SnapshotAccessError('Terminal changed during snapshot');
  }
  return { ...data, rows: overlayPendingRows(data.rows, overlays, module) };
}
