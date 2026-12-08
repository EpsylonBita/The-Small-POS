import { useCallback, useEffect, useReducer } from 'react';
import { ASSIGNMENT_MAX_AGE_MS } from './driver-acceptance';
import { useDriverAcceptance } from './driver-acceptance-store';
import { driverDutyAt } from './driver-duty';

/** A driver's state from this till's memory. Nothing is asked of the server when the cashier presses. */
export function useDriverDuty(active: boolean) {
  const read = useDriverAcceptance(store => store.duty);
  const [, expire] = useReducer((count: number) => count + 1, 0);
  useEffect(() => {
    if (!active || !read) return;
    const delay = read.receivedAt + ASSIGNMENT_MAX_AGE_MS + 1 - Date.now();
    const timer = window.setTimeout(expire, Math.max(0, delay));
    return () => window.clearTimeout(timer);
  }, [active, read]);
  return useCallback((driverId: string) => driverDutyAt(read, driverId, Date.now()), [read]);
}
