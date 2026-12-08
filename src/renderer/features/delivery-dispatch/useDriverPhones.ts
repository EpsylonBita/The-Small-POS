import { useCallback, useEffect, useRef, useState } from 'react';
import { isTillKnownOffline, subscribeConnectivityRestored, subscribeServerReachability } from '../../services/server-reachability';
import type { PosApiResult } from '../../utils/api-helpers';
import { dispatchError, isForbiddenAnswer, isSavedAnswer, readDispatch, type DispatchError, type DispatchSnapshot, type PairingCode } from './dispatch-api';

type Screen =
  | { status: 'loading' }
  | { status: 'live'; snapshot: DispatchSnapshot }
  | { status: 'offline'; snapshot?: DispatchSnapshot }
  | { status: 'error'; error: DispatchError };

type Pairing = { staffId: string; code: PairingCode | null };

function asReadOnly(previous: Screen): Screen {
  if (previous.status === 'error' && (previous.error === 'mainTillOnly' || previous.error === 'moduleLost')) return previous;
  return { status: 'offline', snapshot: 'snapshot' in previous ? previous.snapshot : undefined };
}

export function useDriverPhones(onModuleLost: () => void) {
  const [screen, setScreen] = useState<Screen>({ status: 'loading' });
  const [pairing, setPairing] = useState<Pairing | null>(null);
  const [busy, setBusy] = useState(false);
  const [focused, setFocused] = useState(() => document.hasFocus());
  const [now, setNow] = useState(Date.now);
  const active = useRef(false);
  const revision = useRef(0);
  const reading = useRef<number | null>(null);
  const writing = useRef(false);

  // Founder, 06/12/2026: one lost answer must not take away a code that is still valid on the
  // server while a driver is scanning it. A failed, saved or offline answer only hides the code
  // (the panel shows on a live screen only) and the next live answer shows the same code again.
  // It goes for good only on expiry, a refusal, the function off, or the driver paired or gone.
  const showError = useCallback((error: DispatchError) => {
    if (error !== 'generalError') setPairing(null);
    setScreen({ status: 'error', error });
    if (error === 'moduleLost') onModuleLost();
  }, [onModuleLost]);

  const refresh = useCallback(async () => {
    if (!active.current || reading.current !== null || writing.current) return;
    const request = ++revision.current;
    reading.current = request;
    const isCurrent = () => active.current && revision.current === request;
    let forbidden = false;
    try {
      const result = await readDispatch(isCurrent, answer => {
        // A response can arrive while the other list request is still pending.
        if (isForbiddenAnswer(answer)) {
          forbidden = true;
          setPairing(null);
          setScreen({ status: 'error', error: dispatchError(answer) });
        } else if (!forbidden) {
          setScreen(asReadOnly);
        }
      });
      if (!result || !isCurrent()) return;
      if (result.status === 'error') {
        if (!result.forbidden && result.error === 'generalError' && isTillKnownOffline()) {
          setScreen(asReadOnly);
        } else {
          showError(result.error);
        }
        return;
      }

      const { snapshot } = result;
      const status = isTillKnownOffline() ? 'offline' : result.status;
      setScreen({ status, snapshot });
      setPairing(previous => {
        // A saved answer cannot tell whether the code was used, so only a live one may end it.
        if (!previous || status === 'offline') return previous;
        if (!snapshot.settings.settings?.is_enabled
          || snapshot.devices.some(device => device.staff_id === previous.staffId)
          || !snapshot.drivers.some(driver => driver.staff_id === previous.staffId && !driver.has_live_device)) {
          return null;
        }
        return previous;
      });
    } finally {
      if (reading.current === request) reading.current = null;
    }
  }, [showError]);

  useEffect(() => {
    active.current = true;
    const onFocus = () => {
      setNow(Date.now());
      setFocused(true);
      void refresh();
    };
    const onBlur = () => setFocused(false);
    const onOffline = () => {
      revision.current++;
      reading.current = null;
      setScreen(asReadOnly);
    };
    const unsubscribeRestored = subscribeConnectivityRestored(() => void refresh());
    const unsubscribeReachability = subscribeServerReachability((reachable, previous) => {
      if (!reachable && previous !== false) onOffline();
    });
    window.addEventListener('focus', onFocus);
    window.addEventListener('blur', onBlur);
    window.addEventListener('offline', onOffline);
    void refresh();
    return () => {
      active.current = false;
      revision.current++;
      reading.current = null;
      window.removeEventListener('focus', onFocus);
      window.removeEventListener('blur', onBlur);
      window.removeEventListener('offline', onOffline);
      unsubscribeRestored();
      unsubscribeReachability();
    };
  }, [refresh]);

  const code = pairing?.code;
  const remainingMs = code ? Date.parse(code.expires_at) - now : 0;
  // A valid code keeps the quick reads, so a hidden code comes back within seconds.
  const codePending = remainingMs > 0;
  const canPoll = focused && !(screen.status === 'error'
    && (screen.error === 'mainTillOnly' || screen.error === 'moduleLost'));

  useEffect(() => {
    if (!canPoll) return;
    const timer = window.setInterval(() => void refresh(), codePending ? 5_000 : 30_000);
    return () => window.clearInterval(timer);
  }, [canPoll, codePending, refresh]);

  useEffect(() => {
    if (!focused || !code) return;
    const update = () => {
      const currentTime = Date.now();
      setNow(currentTime);
      if (currentTime >= Date.parse(code.expires_at)) {
        setPairing(previous => previous?.code === code ? { ...previous, code: null } : previous);
      }
    };
    const interval = window.setInterval(update, 1000);
    const expiry = window.setTimeout(update, Math.max(0, Date.parse(code.expires_at) - Date.now()));
    return () => {
      window.clearInterval(interval);
      window.clearTimeout(expiry);
    };
  }, [code, focused]);

  const mutate = async <T,>(
    send: () => Promise<PosApiResult<T>>,
    accept?: (data: T) => void,
  ) => {
    if (screen.status !== 'live' || !active.current || busy || writing.current || isTillKnownOffline()) return;
    writing.current = true;
    setBusy(true);
    const request = ++revision.current;
    reading.current = null;
    let reload = false;
    try {
      const result = await send();
      if (!active.current || revision.current !== request) return;
      if (!result.success) {
        showError(dispatchError(result));
      } else if (isSavedAnswer(result)) {
        setPairing(null);
        const cachedAt = Date.parse(result.cachedAt ?? '');
        setScreen({
          status: 'offline',
          snapshot: { ...screen.snapshot, updatedAt: Number.isFinite(cachedAt) ? cachedAt : null },
        });
      } else if (accept) {
        if (result.data) accept(result.data);
        else showError('generalError');
      } else {
        // Re-read after an acknowledged change. A retry only reloads the panel.
        reload = true;
      }
    } finally {
      writing.current = false;
      try {
        if (reload) await refresh();
      } finally {
        if (active.current) setBusy(false);
      }
    }
  };

  return { screen, pairing, setPairing, remainingMs, focused, setNow, busy, mutate, refresh };
}
