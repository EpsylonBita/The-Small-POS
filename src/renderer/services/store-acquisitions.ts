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
 * opens. Changed heartbeat revisions refresh these answers in the background.
 */
import { assignedAiReceptionist, assignedCustomerMessaging, assignedTwintSticker } from '../../../../shared/pos/terminal-plugin-assignment';
import { useSyncExternalStore } from 'react';
import { readTwintManualQr } from '../../../../shared/payments/twint-qr';
import { getBridge } from '../../lib';
import { getCachedTerminalCredentials } from './terminal-credentials';

export type PluginRow = Record<string, unknown>;

/** Null is not known. The plugins are the bought ones only, so an empty list is a store without any. */
interface Acquisitions { modules: readonly string[] | null; plugins: readonly PluginRow[] | null }
const UNKNOWN: Acquisitions = { modules: null, plugins: null };
const MEMORY_KEY = 'store-acquisitions';
const PLUGIN_FIELDS = ['id', 'plugin_id', 'provider', 'category', 'branch_id', 'is_purchased', 'is_enabled', 'twint_sticker_only'];
const RETRY_DELAYS_MS = [60_000, 120_000, 240_000, 300_000];

let known: Acquisitions & { scope: string } = { scope: '', ...UNKNOWN };
let checkedFor = '';
let failures = 0;
let pluginGeneration = 0;
let observed: { destination: string; revision: string | null; due: boolean; reading: boolean } | null = null;
type QrAnswer = { destination: string; image: string | null };
let qrAnswer: QrAnswer | undefined;

export const pluginReadScope = () => ({ destination: destination(), generation: pluginGeneration });
const destination = () => JSON.stringify([storeScope(), stored('admin_dashboard_url')]);
export const currentQrAnswer = () => qrAnswer && observed?.destination === qrAnswer.destination
  && qrAnswer.destination === destination() ? qrAnswer : undefined;
export const useQrAnswer = () => useSyncExternalStore(subscribe, currentQrAnswer);

function rememberQr(list: unknown[]): void {
  const image = list.map(readTwintManualQr).find(Boolean)?.qrImageData ?? null;
  const target = destination();
  if (qrAnswer?.destination !== target || qrAnswer.image !== image) qrAnswer = { destination: target, image };
}

export async function observePluginRevision(scope: string, revision: string | null): Promise<void> {
  if (!scope || scope !== storeScope()) return;
  const target = destination();
  if (observed?.destination !== target) {
    // A startup answer (even one still in flight) predates the first known revision.
    observed = { destination: target, revision: null, due: false, reading: false };
    if (revision === null || (qrAnswer?.destination !== target && checkedFor !== scope && assignmentsCheckedFor !== scope)) {
      observed.revision = revision;
      if (revision !== null) pluginGeneration++;
      if (currentQrAnswer()) publish();
      return;
    }
  }
  if (observed.revision !== revision) {
    observed = { destination: target, revision, due: true, reading: false };
    pluginGeneration++;
    qrAnswer = { destination: target, image: null };
    clearTimeout(retry);
    revokeSessionAssignments();
    publish();
  }
  if (!observed.due || observed.reading || freshModuleScope !== scope) return;
  const attempt = observed;
  attempt.reading = true;
  checkedFor = '';
  assignmentsCheckedFor = '';
  try {
    await learnStorePlugins(false, true);
  } finally {
    attempt.reading = false;
  }
}
// Operational assignments last for this session. A restored shopping list never enables them.
let stickerScope = '';
let stickerRevision = 0;
let assignmentsCheckedFor = '';
let freshModuleScope = '';

let messagingRevision = 0;
let messagingGrant: { scope: string; route: string | null; revision: number } | null = null;

export function revokeCustomerMessaging(): void {
  messagingRevision++;
  if (!messagingGrant) return;
  messagingGrant = null;
  publish();
}

export function currentCustomerMessagingAssignment(): number | null {
  if (messagingGrant && (messagingGrant.scope !== storeScope() || messagingGrant.route !== stored('admin_dashboard_url'))) {
    messagingGrant = null;
    messagingRevision++;
  }
  return messagingGrant?.revision ?? null;
}

export const useCustomerMessagingAssignment = () => useSyncExternalStore(subscribe, currentCustomerMessagingAssignment);

// A live integrations read owns the inbox token. Neither a remembered row
// nor a heartbeat can issue one. Invalidate in-flight work on every revoke.
let receptionistGrant: { scope: string; route: string | null; token: string } | null = null;
let receptionistPending: string | null = null;

function forgetReceptionist(token: string): void {
  try {
    void getBridge().invoke('ai_receptionist_state', { token, forget: true }).catch(() => undefined);
  } catch { /* The renderer has already dropped the session. */ }
}

export function revokeAiReceptionist(): void {
  const token = receptionistGrant?.token ?? receptionistPending;
  const published = receptionistGrant !== null;
  receptionistGrant = null;
  receptionistPending = null;
  if (token) forgetReceptionist(token);
  if (published) publish();
}

export function currentAiReceptionistAssignment(): string | null {
  if (receptionistGrant && (receptionistGrant.scope !== storeScope() || receptionistGrant.route !== stored('admin_dashboard_url'))) {
    const { token } = receptionistGrant;
    receptionistGrant = null;
    forgetReceptionist(token);
  }
  return receptionistGrant?.token ?? null;
}

export const useAiReceptionistAssignment = () => useSyncExternalStore(subscribe, currentAiReceptionistAssignment);

let pausedAssignmentsFor = '';

export function pauseSessionAssignments(): void {
  const target = destination();
  const withdrawn = pausedAssignmentsFor === target || hasAssignedTwintSticker() ||
    currentCustomerMessagingAssignment() !== null || currentAiReceptionistAssignment() !== null;
  revokeSessionAssignments();
  if (withdrawn) pausedAssignmentsFor = target;
}

export function resumeSessionAssignments(): boolean {
  const paused = pausedAssignmentsFor;
  pausedAssignmentsFor = '';
  if (!paused || paused !== destination() || !freshModuleScope || freshModuleScope !== storeScope()) return false;
  void learnStorePlugins(true);
  return true;
}

export function revokeSessionAssignments(): void {
  pausedAssignmentsFor = '';
  revokeAiReceptionist();
  revokeCustomerMessaging();
  revokeTwintSticker();
}

export function revokeTwintSticker(): void {
  stickerRevision++;
  if (!stickerScope) return;
  stickerScope = '';
  publish();
}

export function hasAssignedTwintSticker(): boolean {
  if (!stickerScope) return false;
  if (stickerScope !== storeScope()) {
    stickerScope = '';
    return false;
  }
  return true;
}

export const useAssignedTwintSticker = (): boolean => useSyncExternalStore(subscribe, hasAssignedTwintSticker);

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
export const forgetStore = (): void => {
  revokeSessionAssignments();
  freshModuleScope = '';
  observed = null;
  qrAnswer = undefined;
  pluginGeneration++;
  checkedFor = assignmentsCheckedFor = '';
  clearTimeout(retry);
  remember(UNKNOWN);
};

/** The module list fresh from the server, never a saved copy. An empty one says nothing: every store has core modules. */
export const rememberStoreModules = (list: ReadonlyArray<{ module_id: string }>, hasCompletion = false): void => {
  freshModuleScope = list.some(item => item.module_id === 'plugin_integrations') ? storeScope() : '';
  if (!freshModuleScope) revokeSessionAssignments();
  remember({ modules: list.length || hasCompletion ? list.map((module) => module.module_id) : null });
};

/** The whole plugin list of this branch, bought or not, fresh from the server. An empty one, or another branch's, says nothing. */
export function rememberStorePlugins(list: unknown, snapshot?: { destination: string; generation: number }): void {
  if (snapshot && (snapshot.generation !== pluginGeneration || snapshot.destination !== destination())) return;
  // A newly observed list may revoke an assignment, never create one.
  const identity = getCachedTerminalCredentials();
  if (!Array.isArray(list) || !assignedTwintSticker(list, identity)) revokeTwintSticker();
  if (!Array.isArray(list) || !list.every(row => row?.branch_id === identity.branchId)
    || !assignedCustomerMessaging(list, identity)) revokeCustomerMessaging();
  if (!Array.isArray(list) || !list.every(row => row?.branch_id === identity.branchId)
    || !assignedAiReceptionist(list, identity)) revokeAiReceptionist();
  if (Array.isArray(list) && list.every(row => row?.branch_id === identity.branchId)) rememberQr(list);
  rememberPurchasedRows(list);
}

function rememberPurchasedRows(list: unknown): void {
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
export async function learnStorePlugins(manual = false, changed = false): Promise<void> {
  const generation = pluginGeneration;
  const scope = storeScope();
  if (!scope || (!manual && checkedFor === scope)) return;
  const route = stored('admin_dashboard_url');
  const seedAssignments = manual || assignmentsCheckedFor !== scope;
  if (seedAssignments) {
    assignmentsCheckedFor = scope;
    revokeSessionAssignments();
  }
  const revision = stickerRevision;
  const messagingRequest = messagingRevision;
  const checkMessaging = seedAssignments || currentCustomerMessagingAssignment() !== null;
  // A retry can only revoke the grant it started with. A manual refresh
  // clears that grant before it awaits the server.
  const checkSticker = seedAssignments || stickerScope === scope;
  const freshModule = freshModuleScope === scope;
  // Sync Now refreshes only session assignments. Leave other plugins' startup retry
  // policy and stored purchases untouched.
  if (!manual) {
    checkedFor = scope;
    clearTimeout(retry);
  }
  let answered = false;
  const currentInbox = currentAiReceptionistAssignment();
  const session = seedAssignments && freshModule ? globalThis.crypto?.randomUUID?.() ?? null : null;
  if (session) receptionistPending = session;
  try {
    const answer = await getBridge().adminApi.fetchFromAdmin('/api/pos/integrations', {
      method: 'GET', ...(session ? { receptionistSession: session } : {}),
    }) as
      { success?: boolean; status?: number; data?: { success?: boolean; integrations?: unknown }; meta?: { source?: string; offlineFallback?: boolean } } | null;
    // Discard the corresponding native token as well if this route or
    // pairing changed while a successful assignment was in flight.
    if (session && answer?.success && answer.meta?.source === 'remote' &&
      (storeScope() !== scope || stored('admin_dashboard_url') !== route || receptionistPending !== session)) {
      forgetReceptionist(session);
    }
    if (generation !== pluginGeneration || stored('admin_dashboard_url') !== route || storeScope() !== scope) {
      if (generation === pluginGeneration && checkedFor === scope) checkedFor = '';
      return;
    }
    answered = !changed && answer?.success === false && refused(answer.status);
    if (answered && currentInbox && currentInbox === currentAiReceptionistAssignment()) revokeAiReceptionist();
    if (answer?.success && answer.meta?.source === 'remote' && storeScope() === scope) {
      const rows = answer.data?.integrations;
      const identity = getCachedTerminalCredentials();
      const verified = stored('admin_dashboard_url') === route && answer.data?.success === true &&
        !answer.meta.offlineFallback && Array.isArray(rows) &&
        rows.every(row => row?.branch_id === identity.branchId) &&
        freshModule && acquisitions().modules?.includes('plugin_integrations') ? rows : null;
      if (checkSticker && stickerRevision === revision) {
        if (!verified || !assignedTwintSticker(verified, identity)) revokeTwintSticker();
        else if (seedAssignments) {
          stickerScope = scope;
          if (manual) publish();
        }
      }
      if (checkMessaging && messagingRequest === messagingRevision) {
        if (!verified || !assignedCustomerMessaging(verified, identity)) revokeCustomerMessaging();
        else if (seedAssignments) {
          messagingGrant = { scope, route, revision: messagingRequest };
          if (manual) publish();
        }
      }
      if (session && receptionistPending === session && verified && assignedAiReceptionist(verified, identity)) {
        receptionistGrant = { scope, route, token: session };
        receptionistPending = null;
        if (manual) publish();
      } else if (currentInbox && currentInbox === currentAiReceptionistAssignment() &&
        (!verified || !assignedAiReceptionist(verified, identity))) {
        revokeAiReceptionist();
      }
      if (verified) {
        if (changed && observed) observed.due = false;
        rememberQr(verified);
        if (manual) publish();
      }
      if (!manual && (!changed || verified)) rememberPurchasedRows(rows);
      answered = changed ? verified !== null : Array.isArray(rows);
    }
  } catch { /* The till keeps what it knew. */ }
  finally {
    // A store with no assignment issues no receptionist-specific command.
    if (session && receptionistPending === session) receptionistPending = null;
  }
  if (manual || changed || generation !== pluginGeneration || checkedFor !== scope) return;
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
export const storeLacksCoupons = (): boolean => storeLacksModule('coupons');
export const storeLacksCustomers = (): boolean => storeLacksModule('users');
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
