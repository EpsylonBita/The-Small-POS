export const ASSIGNMENT_EVENT = 'driver_assignments_read';
export const ASSIGNMENT_MAX_AGE_MS = 60_000;
const NOTICE_AFTER_MS = 120_000;
const FIRST_SEEN_LOOKBACK_MS = 30_000;

export interface DriverAssignment {
  order_id: string;
  earning_id: string;
  driver_staff_id: string;
  staff_shift_id: string;
  assigned_at: string;
  accepted_at: string | null;
  has_live_device: boolean;
}

export interface AssignmentRead {
  server_time: string;
  received_at_ms: number;
  assignments: DriverAssignment[];
  /** Read by `readDriverDuty`. */
  drivers?: Array<{ staff_id?: unknown; state?: unknown } | null> | null;
}

export interface AcceptanceSnapshot {
  receivedAt: number;
  firstSeenByAssignment: ReadonlyMap<string, number>;
  assignments: TimedAssignment[];
}

interface TimedAssignment {
  key: string;
  assignment: DriverAssignment;
  startAt: number;
}

export interface DriverAcceptance extends TimedAssignment {
  state: 'waiting' | 'accepted' | 'overdue';
  elapsedSeconds: number;
}

export interface AcceptanceStates {
  byAssignment: ReadonlyMap<string, DriverAcceptance>;
  keyByOrder: ReadonlyMap<string, string>;
}

export type AcceptanceOrder = {
  id: string;
  supabase_id?: string | null;
  supabaseId?: string | null;
  status: string;
  order_type?: string;
  orderType?: string;
  driver_id?: string | null;
  driverId?: string | null;
  driver_name?: string | null;
  driverName?: string | null;
};

export const EMPTY_ACCEPTANCE: AcceptanceStates = { byAssignment: new Map(), keyByOrder: new Map() };
const closed = new Set(['cancelled', 'canceled', 'failed', 'refunded']);

export function assignmentKey({ earning_id, driver_staff_id }: DriverAssignment) {
  return JSON.stringify([earning_id, driver_staff_id]);
}

export function acceptanceSnapshot(
  read: AssignmentRead | null, previousFirstSeen?: ReadonlyMap<string, number>,
): AcceptanceSnapshot | null {
  if (!read || !Number.isFinite(read.received_at_ms)) return null;

  const receivedAt = read.received_at_ms;
  const firstSeenByAssignment = new Map<string, number>();
  const latest = new Map<string, TimedAssignment & { assignedAt: number }>();
  for (const assignment of read.assignments) {
    const assignedAt = Date.parse(assignment.assigned_at);
    if (!Number.isFinite(assignedAt)) continue;
    const key = assignmentKey(assignment);
    const firstSeenLocal = previousFirstSeen?.get(key) ?? receivedAt;
    firstSeenByAssignment.set(key, firstSeenLocal);
    const previous = latest.get(assignment.order_id);
    if (previous && assignedAt < previous.assignedAt) continue;
    latest.set(assignment.order_id, {
      key, assignment, assignedAt, startAt: Math.max(assignedAt, firstSeenLocal - FIRST_SEEN_LOOKBACK_MS),
    });
  }

  const assignments = [...latest.values()].filter(({ assignment }) => assignment.has_live_device &&
    (assignment.accepted_at === null || Number.isFinite(Date.parse(assignment.accepted_at))));
  return { receivedAt, firstSeenByAssignment, assignments };
}

export function projectAcceptance(snapshot: AcceptanceSnapshot | null, localNow: number): AcceptanceStates {
  if (!snapshot?.assignments.length) return EMPTY_ACCEPTANCE;
  const age = localNow - snapshot.receivedAt;
  if (age < 0 || age > ASSIGNMENT_MAX_AGE_MS) return EMPTY_ACCEPTANCE;

  const byAssignment = new Map<string, DriverAcceptance>();
  const keyByOrder = new Map<string, string>();
  for (const { key, assignment, startAt } of snapshot.assignments) {
    const elapsed = Math.max(0, localNow - startAt);
    keyByOrder.set(assignment.order_id, key);
    byAssignment.set(key, {
      key, assignment, startAt,
      state: assignment.accepted_at !== null ? 'accepted' : elapsed >= NOTICE_AFTER_MS ? 'overdue' : 'waiting',
      elapsedSeconds: Math.floor(elapsed / 1000),
    });
  }
  return { byAssignment, keyByOrder };
}

export function assignmentOrderId(order: AcceptanceOrder) {
  return order.supabase_id || order.supabaseId || order.id;
}

export function acceptanceForOrder(states: AcceptanceStates, order: AcceptanceOrder) {
  const type = (order.order_type || order.orderType)?.toLowerCase();
  if (type !== 'delivery' || closed.has(order.status.toLowerCase())) return undefined;
  // Windows labels assignment as delivered. The open server earning tells us
  // whether the driver is still out with the order.
  const key = states.keyByOrder.get(assignmentOrderId(order));
  const row = key === undefined ? undefined : states.byAssignment.get(key);
  return row?.assignment.driver_staff_id === (order.driver_id || order.driverId) ? row : undefined;
}

export function acceptanceElapsed(seconds: number) {
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
}

export interface AcceptanceNotice<T extends AcceptanceOrder = AcceptanceOrder> {
  assignment: DriverAssignment;
  order: T;
}

export interface AcceptanceNotices<T extends AcceptanceOrder = AcceptanceOrder> {
  shown: ReadonlySet<string>;
  active: ReadonlyMap<string, AcceptanceNotice<T>>;
}

export function reconcileAcceptanceNotices<T extends AcceptanceOrder>(
  previous: AcceptanceNotices<T>, overdue: AcceptanceNotice<T>[],
) {
  const eligible = new Map(overdue.map(notice => [assignmentKey(notice.assignment), notice]));
  const active = new Map(previous.active);
  const shown = new Set(previous.shown);
  const remove: string[] = [];
  const show: AcceptanceNotice<T>[] = [];

  for (const id of active.keys()) {
    if (eligible.has(id)) continue;
    active.delete(id);
    remove.push(id);
  }

  for (const [id, notice] of eligible) {
    if (shown.has(id)) continue;
    shown.add(id);
    active.set(id, notice);
    show.push(notice);
  }
  return { next: { active, shown }, remove, show };
}
