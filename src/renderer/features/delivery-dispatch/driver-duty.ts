import { ASSIGNMENT_MAX_AGE_MS, type AssignmentRead } from './driver-acceptance';

const STATES = ['on_duty', 'on_break', 'off_duty', 'no_contact'] as const;
export type DriverDuty = typeof STATES[number];
/** The states the till asks about before giving an order (founder, 07/12/2026). It never refuses. */
export type AskedDuty = Exclude<DriverDuty, 'on_duty'>;

/** What each driver last said on the phone. A driver who is not in it is unknown, never off duty. */
export interface DriverDutyRead {
  receivedAt: number;
  byDriver: ReadonlyMap<string, DriverDuty>;
}

export const DRIVER_DUTY_LABELS: Partial<Record<DriverDuty, string>> = {
  off_duty: 'driverDuty.offDuty',
  on_break: 'driverDuty.onBreak',
  no_contact: 'driverDuty.noContact',
};

export function dutyToAsk(duty: DriverDuty | undefined): AskedDuty | null {
  return duty && duty !== 'on_duty' ? duty : null;
}

/** An older server sends no list, and a failed read sends null: the till then knows nothing. */
export function readDriverDuty(read: AssignmentRead | null): DriverDutyRead | null {
  if (!read || !Number.isFinite(read.received_at_ms) || !Array.isArray(read.drivers)) return null;
  const byDriver = new Map<string, DriverDuty>();
  for (const row of read.drivers) {
    const duty = STATES.find(state => state === row?.state);
    if (duty && typeof row?.staff_id === 'string') byDriver.set(row.staff_id, duty);
  }
  return { receivedAt: read.received_at_ms, byDriver };
}

export function driverDutyAt(read: DriverDutyRead | null, driverId: string, localNow: number) {
  if (!read) return undefined;
  const age = localNow - read.receivedAt;
  return age < 0 || age > ASSIGNMENT_MAX_AGE_MS ? undefined : read.byDriver.get(driverId);
}
