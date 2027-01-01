import { useCallback, useEffect, useState, useSyncExternalStore } from 'react';
import { lastZAheadOfClock } from '../../../../shared/pos/till-clock';
import { getBridge, offEvent, onEvent } from '../../lib';
import { subscribeToClockTick } from './useElapsedMinutes';

const LAST_Z_SETTING = 'system.last_z_report_timestamp';
const notSubscribed = () => () => undefined;

/**
 * The end of the last day report while this till's clock is behind it, else null. The end is read on this computer, at
 * sign-in and after each report. Without a report there is nothing to compare, so no tick runs either.
 */
export function useClockBehindLastZ(): number | null {
  const [lastZ, setLastZ] = useState<unknown>(null);

  useEffect(() => {
    let latest = 0;
    const read = async () => {
      const request = ++latest;
      try {
        const stored = await getBridge().settings.getLocal(LAST_Z_SETTING);
        if (request === latest) setLastZ(stored ?? null);
      } catch {
        // A warning is a help. A failed read keeps the last answer and never disturbs the till.
      }
    };
    const onSync = (payload: { entity?: string } | null | undefined) => {
      if (payload?.entity === 'z_report') void read();
    };
    void read();
    onEvent('sync:complete', onSync);
    return () => {
      latest += 1;
      offEvent('sync:complete', onSync);
    };
  }, []);

  const getSnapshot = useCallback(() => lastZAheadOfClock(lastZ, Date.now()), [lastZ]);
  return useSyncExternalStore(lastZ ? subscribeToClockTick : notSubscribed, getSnapshot);
}
