import { describe, expect, it } from 'vitest';
import {
  acceptanceElapsed, acceptanceForOrder, acceptanceSnapshot, assignmentKey, projectAcceptance, reconcileAcceptanceNotices,
  type AcceptanceNotices, type DriverAssignment,
} from '../driver-acceptance';

const assignment: DriverAssignment = {
  order_id: 'server-order',
  earning_id: 'earning',
  driver_staff_id: 'driver',
  staff_shift_id: 'shift',
  assigned_at: '2026-12-03T15:03:00Z',
  accepted_at: null,
  has_live_device: true,
};
const order = { id: 'local-order', supabase_id: 'server-order', driver_id: 'driver', order_type: 'delivery', status: 'delivered' };
const received = Date.parse('2026-12-03T15:04:59Z');
const read = (
  assignments: DriverAssignment[] = [assignment], receivedAt = received, previousFirstSeen?: ReadonlyMap<string, number>,
) => acceptanceSnapshot({
  server_time: new Date(receivedAt - 3_600_000).toISOString(),
  received_at_ms: receivedAt,
  assignments,
}, previousFirstSeen);
const empty: AcceptanceNotices = { active: new Map(), shown: new Set() };

describe('driver acceptance on the till', () => {
  it('uses the assigning till clock when the PC is an hour fast and crosses two minutes at exactly 120 seconds', () => {
    const first = read([assignment], Date.parse('2026-12-03T15:03:25Z'));
    const snapshot = read([assignment], received, first?.firstSeenByAssignment);
    const before = acceptanceForOrder(projectAcceptance(snapshot, received + 999), order);
    expect(before?.state).toBe('waiting');
    expect(before?.startAt).toBe(Date.parse(assignment.assigned_at));
    expect(acceptanceElapsed(before!.elapsedSeconds)).toBe('1:59');
    const after = acceptanceForOrder(projectAcceptance(snapshot, received + 1000), order);
    expect(after?.state).toBe('overdue');
    expect(acceptanceElapsed(after!.elapsedSeconds)).toBe('2:00');
  });

  it('clamps a future assignment to zero seconds and prefers acceptance over lateness', () => {
    const future = { ...assignment, assigned_at: '2026-12-03T15:05:00Z' };
    expect(acceptanceForOrder(projectAcceptance(read([future]), received), order)?.elapsedSeconds).toBe(0);
    const accepted = { ...assignment, accepted_at: '2026-12-03T14:04:00Z' };
    expect(acceptanceForOrder(projectAcceptance(read([accepted]), received + 20_000), order)?.state).toBe('accepted');
  });

  it('hides failed, stale, empty and unpaired reads without treating them as late', () => {
    const snapshot = read();
    expect(projectAcceptance(snapshot, received + 60_000).byAssignment.size).toBe(1);
    expect(projectAcceptance(snapshot, received + 60_001).byAssignment.size).toBe(0);
    expect(projectAcceptance(acceptanceSnapshot(null), received).byAssignment.size).toBe(0);
    expect(projectAcceptance(read([]), received).byAssignment.size).toBe(0);
    expect(projectAcceptance(read([{ ...assignment, has_live_device: false }]), received).byAssignment.size).toBe(0);
  });

  it('suppresses older assignments when the new driver is unpaired, returned locally or cancelled', () => {
    const unpaired = { ...assignment, driver_staff_id: 'unpaired', has_live_device: false, assigned_at: '2026-12-03T15:04:00Z' };
    expect(projectAcceptance(read([unpaired, assignment]), received).byAssignment.size).toBe(0);
    const states = projectAcceptance(read(), received);
    expect(acceptanceForOrder(states, { ...order, driver_id: 'new-driver' })).toBeUndefined();
    expect(acceptanceForOrder(states, { ...order, driver_id: null })).toBeUndefined();
    expect(acceptanceForOrder(states, { ...order, status: 'cancelled' })).toBeUndefined();
    expect(acceptanceForOrder(states, { ...order, order_type: 'pickup' })).toBeUndefined();
  });

  it('announces once per assignment pair and removes an ineligible notice', () => {
    const first = reconcileAcceptanceNotices(empty, [{ order, assignment }]);
    expect(first.show).toEqual([{ order, assignment }]);
    expect(reconcileAcceptanceNotices(first.next, [{ order, assignment }]).show).toEqual([]);
    const cleared = reconcileAcceptanceNotices(first.next, []);
    expect(cleared.remove).toEqual([assignmentKey(assignment)]);
    expect(cleared.next.active.size).toBe(0);
    expect(reconcileAcceptanceNotices(cleared.next, [{ order, assignment }]).show).toEqual([]);
  });

  it('uses a new start and notice key when the driver changes on the same earning', () => {
    const original = read([assignment], Date.parse(assignment.assigned_at));
    const first = reconcileAcceptanceNotices(empty, [{ order, assignment }]);
    const reassigned = { ...assignment, driver_staff_id: 'new-driver', staff_shift_id: 'new-shift' };
    const newOrder = { ...order, driver_id: 'new-driver' };
    const snapshot = read([reassigned], received, original?.firstSeenByAssignment);
    const states = projectAcceptance(snapshot, received);
    expect(states.byAssignment.has(assignmentKey(assignment))).toBe(false);
    expect(acceptanceForOrder(states, newOrder)).toMatchObject({
      key: assignmentKey(reassigned), startAt: received - 30_000, elapsedSeconds: 30, state: 'waiting',
    });
    const replacement = reconcileAcceptanceNotices(first.next, [{ order: newOrder, assignment: reassigned }]);
    expect(replacement.remove).toEqual([assignmentKey(assignment)]);
    expect(replacement.show).toEqual([{ order: newOrder, assignment: reassigned }]);
  });
});
