/**
 * Founder, 07/12/2026: a till keeps in its memory which modules and plugins its
 * store has acquired, and asks only about those. At start it checks whether one
 * was added or removed.
 *
 * The memory outlives a restart, does not expire, and takes only the server's own
 * fresh answer. Only what the till KNOWS is missing stops a question: before its
 * first answer ever, everything is asked as it always was, so a live plugin never
 * falls silent. Nothing here admits or refuses an action. A module is learned when
 * the module list comes; a plugin at the next start, or when the plugins page
 * opens. Whoever builds the plugin change notification must feed rememberStorePlugins.
 */
import { useSyncExternalStore } from 'react';
import { getBridge } from '../../lib';
import { getCachedTerminalCredentials } from './terminal-credentials';

export type PluginRow = Record<string, unknown>;

/** Null is not known. The plugins are the bought ones only, so an empty list is a store without any. */
interface Acquisitions { modules: readonly string[] | null; plugins: readonly PluginRow[] | null }
const UNKNOWN: Acquisitions = { modules: null, plugins: null };
const MEMORY_KEY = 'store-acquisitions';
const PLUGIN_FIELDS = ['id', 'plugin_id', 'provider', 'category', 'branch_id', 'is_purchased', 'is_enabled'];
const RETRY_DELAYS_MS = [60_000, 120_000, 240_000, 300_000];

let known: Acquisitions & { scope: string } = { scope: '', ...UNKNOWN };
let checkedFor = '';
let failures = 0;
let retry: ReturnType<typeof setTimeout> | undefined;
const listeners = new Set<() => void>();
const publish = () => listeners.forEach((listener) => listener());

export function storeScope(): string {
  const { organizationId, branchId, terminalId } = getCachedTerminalCredentials();
  return organizationId && branchId && terminalId ? `${organizationId}|${branchId}|${terminalId}` : '';
}

const stored = (key: string): string | null => {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
};

function recall(scope: string): typeof known {
  try {
    const saved = JSON.parse(stored(MEMORY_KEY) ?? 'null');
    if (saved?.scope === scope) {
      return {
        scope,
        modules: Array.isArray(saved.modules) ? saved.modules : null,
        plugins: Array.isArray(saved.plugins) ? saved.plugins : null,
      };
    }
  } catch { /* An unreadable memory is not known. */ }
  return { scope, ...UNKNOWN };
}

function acquisitions(): Acquisitions {
  const store = storeScope();
  if (!store) return UNKNOWN;
  const scope = `${store}|${(stored('admin_dashboard_url') ?? '').trim()}`;
  if (known.scope !== scope) known = recall(scope);
  return known;
}

function remember(change: Partial<Acquisitions>): void {
  if (acquisitions() !== known) return;
  known = { ...known, ...change };
  try {
    localStorage.setItem(MEMORY_KEY, JSON.stringify(known));
  } catch { /* It serves this run. */ }
  publish();
}

/** The server says this till is another store's. */
export const forgetStore = (): void => remember(UNKNOWN);

/** The module list fresh from the server, never a saved copy. An empty one says nothing: every store has core modules. */
export const rememberStoreModules = (list: ReadonlyArray<{ module_id: string }>): void =>
  remember({ modules: list.length ? list.map((module) => module.module_id) : null });

/** The whole plugin list of this branch, bought or not, fresh from the server. An empty one, or another branch's, says nothing. */
export function rememberStorePlugins(list: unknown): void {
  if (!Array.isArray(list)) return;
  const { branchId } = getCachedTerminalCredentials();
  const ours = list.length > 0 && list.every((row) => row && typeof row === 'object' && row.branch_id === branchId);
  remember({ plugins: ours ? list.filter((row) => row.is_purchased === true)
    .map((row) => Object.fromEntries(PLUGIN_FIELDS.map((field) => [field, row[field]]))) : null });
}

/** The server's own no: asking again in this run changes nothing. A 401 is a till to sign in again, not an answer. */
const refused = (status: unknown): boolean =>
  typeof status === 'number' && status >= 400 && status < 500 && ![401, 408, 429].includes(status);

/** The check at start, once the module list has come: one read in a run, tried again until the server itself answers. */
export async function learnStorePlugins(): Promise<void> {
  const scope = storeScope();
  if (!scope || checkedFor === scope) return;
  checkedFor = scope;
  clearTimeout(retry);
  let answered = false;
  try {
    const answer = await getBridge().adminApi.fetchFromAdmin('/api/pos/integrations', { method: 'GET' }) as
      { success?: boolean; status?: number; data?: { integrations?: unknown }; meta?: { source?: string } } | null;
    answered = answer?.success === false && refused(answer.status);
    if (answer?.success && answer.meta?.source === 'remote' && storeScope() === scope) {
      rememberStorePlugins(answer.data?.integrations);
      answered = Array.isArray(answer.data?.integrations);
    }
  } catch { /* The till keeps what it knew. */ }
  if (checkedFor !== scope) return;
  if (answered) {
    failures = 0;
    return;
  }
  checkedFor = '';
  retry = setTimeout(() => {
    if (storeScope() === scope && !storeLacksModule('plugin_integrations')) void learnStorePlugins();
  }, RETRY_DELAYS_MS[Math.min(failures, RETRY_DELAYS_MS.length - 1)]);
  failures += 1;
}

/** The plugins this store has bought; null until the till has learned them. */
export const storePlugins = (): readonly PluginRow[] | null => acquisitions().plugins;

export const storeLacksModule = (id: string): boolean => acquisitions().modules?.includes(id) === false;

export const storeLacksPlugin = (matches: (row: PluginRow) => boolean): boolean => {
  if (storeLacksModule('plugin_integrations')) return true;
  return storePlugins()?.some(matches) === false;
};

export const storeLacksTables = (): boolean => storeLacksModule('tables');
export const storeLacksRepairs = (): boolean => storeLacksModule('repairs');
/** Every service that can cancel an order of its own: efood, Wolt, BOX and the like, the online shops, and any of no known kind. */
export const storeLacksPlatforms = (): boolean =>
  storeLacksPlugin(({ category }) => category === 'delivery' || category === 'ecommerce' || !category);
const named = (id: string) => (row: PluginRow) => [row.plugin_id, row.provider, row.id].includes(id);
export const storeLacksEfood = (): boolean => storeLacksPlugin(named('efood'));
export const storeLacksErgani = (): boolean => storeLacksPlugin(named('ergani_digital_schedule'));
export const storeLacksWorkCard = (): boolean => storeLacksModule('staff_schedule') || storeLacksErgani();

const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
};
export const useStoreLacks = (lacks: () => boolean): boolean => useSyncExternalStore(subscribe, lacks);
