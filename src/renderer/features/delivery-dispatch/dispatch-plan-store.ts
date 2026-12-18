import { invoke } from '@tauri-apps/api/core';
import { create } from 'zustand';
import { ASSIGNMENT_MAX_AGE_MS } from './driver-acceptance';

export type DispatchMode = 'manual' | 'suggest' | 'auto';
export type ReadySource = 'button' | 'kitchen';
export type ReadyMark = { order_id: string; ready_at: string; source: ReadySource };
export type ReadyState = { mode: DispatchMode; marks: ReadyMark[]; skipped: string[] };
export type OfferOrder = { order_id: string; accepted_at: string | null };
export type DispatchOffer = {
  driver_staff_id: string;
  reason: 'longest_waiting' | 'nearby';
  orders: OfferOrder[];
};
export type DispatchRead = {
  received_at_ms: number;
  server_time: string;
  mode: DispatchMode;
  ready: Array<{ order_id: string; ready_at: string; late: boolean }>;
  offers: DispatchOffer[];
  waiting: Array<{ order_id: string; reason: 'no_driver' | 'declined_by_all' | 'drivers_holding' }>;
  queue: Array<{ staff_id: string; since: string; held: number }>;
};

export const DISPATCH_READ_EVENT = 'driver_dispatch_read';
export const READY_CHANGED_EVENT = 'dispatch_ready_changed';
export const PICKUP_REFUSED_EVENT = 'driver_pickup_refused';
export const OFFER_WARNING_MS = 120_000;

type OfferEntry = { driverId: string; order: OfferOrder; firstSeen: number };
type Plan = DispatchRead & {
  byOrder: ReadonlyMap<string, OfferEntry>;
  readyByOrder: ReadonlyMap<string, DispatchRead['ready'][number]>;
  waitingByOrder: ReadonlyMap<string, DispatchRead['waiting'][number]['reason']>;
};
type PlanState = {
  mode: DispatchMode;
  marks: ReadonlyMap<string, ReadyMark>;
  clearedMarks: ReadonlySet<string>;
  plan: Plan | null;
  driverNames: ReadonlyMap<string, string>;
  now: number;
  overdueCount: number;
};

const initial: PlanState = {
  mode: 'manual', marks: new Map(), clearedMarks: new Set(), plan: null,
  driverNames: new Map(), now: 0, overdueCount: 0,
};
export const useDispatchPlan = create<PlanState>(() => initial);

let generation = 0;
let readyRevision = 0;
let firstSeen = new Map<string, number>();
let markQueue: Promise<unknown> = Promise.resolve();

export function resetDispatchPlan() {
  generation++;
  readyRevision++;
  firstSeen = new Map();
  markQueue = Promise.resolve();
  useDispatchPlan.setState(initial);
}

export function setDispatchReadyState({ mode, marks }: ReadyState) {
  readyRevision++;
  const next = new Map(marks.map(mark => [mark.order_id, mark]));
  const previous = useDispatchPlan.getState();
  const clearedMarks = new Set(previous.clearedMarks);
  for (const id of previous.marks.keys()) {
    if (!next.has(id)) clearedMarks.add(id);
  }
  for (const id of next.keys()) clearedMarks.delete(id);
  useDispatchPlan.setState({
    mode, marks: next, clearedMarks,
    ...(mode === 'manual' || previous.plan?.mode !== mode ? { plan: null, overdueCount: 0 } : {}),
  });
  if (mode === 'manual') firstSeen.clear();
}

export async function readDispatchReadyState() {
  const current = generation;
  const revision = readyRevision;
  const state = await invoke<ReadyState>('dispatch_ready_state');
  if (current === generation && revision === readyRevision) setDispatchReadyState(state);
}

export function markOrdersReady(
  orderIds: readonly string[], ready: boolean, source: ReadySource,
  { onlyIfChanged = false } = {},
): Promise<ReadyState | undefined> {
  const current = generation;
  const task = markQueue.then(async () => {
    const { mode, marks } = useDispatchPlan.getState();
    if (current !== generation || mode === 'manual') return;
    const ids = onlyIfChanged ? orderIds.filter(id => marks.has(id) !== ready) : orderIds;
    if (!ids.length) return;
    const revision = readyRevision;
    const state = await invoke<ReadyState>('dispatch_mark_ready', { orderIds: ids, ready, source });
    if (current === generation && revision === readyRevision) setDispatchReadyState(state);
    return state;
  });
  markQueue = task.catch(() => undefined);
  return task;
}

export function offerKey(driverId: string, orderId: string) {
  return JSON.stringify([driverId, orderId]);
}

export function isFreshDispatchRead(read: DispatchRead, now = Date.now()) {
  const age = now - read.received_at_ms;
  return age >= 0 && age < ASSIGNMENT_MAX_AGE_MS;
}

export function isOfferOverdue(entry: OfferEntry, now: number) {
  return entry.order.accepted_at === null && now - entry.firstSeen >= OFFER_WARNING_MS;
}

function overdueCount(plan: Plan, now: number) {
  return plan.mode === 'auto' ? [...plan.byOrder.values()].filter(entry => isOfferOverdue(entry, now)).length : 0;
}

export function setDispatchRead(read: DispatchRead | null, now = Date.now()) {
  if (!read || !isFreshDispatchRead(read, now)) {
    useDispatchPlan.setState({ plan: null, overdueCount: 0 });
    return;
  }
  const byOrder = new Map<string, OfferEntry>();
  const seen = new Map<string, number>();
  if (read.mode === 'auto' || read.mode === 'suggest') {
    for (const offer of read.offers) {
      for (const order of offer.orders) {
        const key = offerKey(offer.driver_staff_id, order.order_id);
        const started = firstSeen.get(key) ?? read.received_at_ms;
        if (read.mode === 'auto') seen.set(key, started);
        byOrder.set(order.order_id, { driverId: offer.driver_staff_id, order, firstSeen: started });
      }
    }
  }
  firstSeen = seen;
  const plan: Plan = {
    ...read, byOrder,
    readyByOrder: new Map(read.ready.map(row => [row.order_id, row])),
    waitingByOrder: new Map(read.waiting.map(row => [row.order_id, row.reason])),
  };
  useDispatchPlan.setState({
    mode: read.mode, plan: read.mode === 'manual' ? null : plan, now, overdueCount: overdueCount(plan, now),
  });
}

export function tickDispatchPlan(now = Date.now()) {
  const { plan } = useDispatchPlan.getState();
  if (!plan) return;
  if (!isFreshDispatchRead(plan, now)) {
    useDispatchPlan.setState({ plan: null, overdueCount: 0 });
  } else if (plan.offers.length) {
    useDispatchPlan.setState({ now, overdueCount: overdueCount(plan, now) });
  }
}
