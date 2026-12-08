import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AssignmentRead } from '../driver-acceptance';
import { resetDriverAcceptance, setDriverAssignmentRead, useDriverAcceptance } from '../driver-acceptance-store';
import { driverDutyAt, dutyToAsk, readDriverDuty } from '../driver-duty';

const received = Date.parse('2026-12-07T10:00:00Z');
const read = (drivers?: AssignmentRead['drivers']): AssignmentRead => ({
  server_time: '2026-12-07T09:00:00Z', received_at_ms: received, assignments: [], drivers,
});

afterEach(() => {
  vi.useRealTimers();
  resetDriverAcceptance();
});

describe('driver duty on the till', () => {
  it('knows nothing from a failed read, an older server or a list that could not be read', () => {
    for (const answer of [null, read(), read(null), { ...read([]), received_at_ms: Number.NaN }]) {
      expect(readDriverDuty(answer)).toBeNull();
    }
    expect(driverDutyAt(null, 'driver', received)).toBeUndefined();
  });

  it('leaves out rows it does not understand and never calls an absent driver off duty', () => {
    const duty = readDriverDuty(read([
      { staff_id: 'off', state: 'off_duty' }, { staff_id: 'break', state: 'on_break' },
      { staff_id: 'quiet', state: 'no_contact' }, { staff_id: 'on', state: 'on_duty' },
      { staff_id: 'later', state: 'a new state' }, { staff_id: 7, state: 'off_duty' }, null,
    ]));
    expect([...duty!.byDriver]).toEqual([
      ['off', 'off_duty'], ['break', 'on_break'], ['quiet', 'no_contact'], ['on', 'on_duty'],
    ]);
    expect(driverDutyAt(duty, 'absent', received)).toBeUndefined();
  });

  it('forgets a state after 60 seconds and one from a clock that went back', () => {
    const duty = readDriverDuty(read([{ staff_id: 'driver', state: 'off_duty' }]));
    expect(driverDutyAt(duty, 'driver', received + 60_000)).toBe('off_duty');
    expect(driverDutyAt(duty, 'driver', received + 60_001)).toBeUndefined();
    expect(driverDutyAt(duty, 'driver', received - 1)).toBeUndefined();
  });

  it('asks about a driver who is off duty, on a break or out of contact, and about no one else', () => {
    expect((['off_duty', 'on_break', 'on_duty', 'no_contact', undefined] as const).map(dutyToAsk))
      .toEqual(['off_duty', 'on_break', null, 'no_contact', null]);
  });

  it('keeps the latest read in the till store and drops it on a failed read and on sign-out', () => {
    vi.useFakeTimers({ now: received });
    const known = () => driverDutyAt(useDriverAcceptance.getState().duty, 'driver', received);
    setDriverAssignmentRead(read([{ staff_id: 'driver', state: 'off_duty' }]));
    expect(known()).toBe('off_duty');
    setDriverAssignmentRead(null);
    expect(known()).toBeUndefined();
    setDriverAssignmentRead(read([{ staff_id: 'driver', state: 'on_break' }]));
    expect(known()).toBe('on_break');
    resetDriverAcceptance();
    expect(known()).toBeUndefined();
  });
});
