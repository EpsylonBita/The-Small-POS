import React, { useEffect, useRef, useState } from 'react';
import { CloudOff, RefreshCw, Settings2, X } from 'lucide-react';
import { toast, type Toast } from 'react-hot-toast';
import { emitCompatEvent, getBridge, offEvent, onEvent } from '../../lib';
import { useI18n } from '../contexts/i18n-context';
import { requireSettingsSuccess } from '../utils/settings-operation';
import { solidButton } from './settings/SettingsKit';
import './terminal-auth-notice.css';

export const AUTH_NOTICE_ID = 'terminal-auth-paused';

type SyncReply = { success?: boolean; remoteAuthPaused?: boolean; data?: SyncReply };

function resumed(status: SyncReply | null) {
  return status?.success !== false && status?.data?.success !== false &&
    (status?.data ?? status)?.remoteAuthPaused === false;
}

export function TerminalAuthNotice({ id, visible, message }: Pick<Toast, 'id' | 'visible'> & { message: string }) {
  const { t } = useI18n();
  const [refreshing, setRefreshing] = useState(false);
  const [offline, setOffline] = useState(false);
  const inFlight = useRef<symbol | null>(null);

  const dismiss = () => {
    inFlight.current = null;
    toast.dismiss(id);
  };

  useEffect(() => {
    if (!visible) {
      setRefreshing(false);
      setOffline(false);
      return;
    }
    const onStatus = (status: SyncReply) => {
      if (!inFlight.current && resumed(status)) toast.dismiss(id);
    };
    const onReset = () => {
      inFlight.current = null;
      toast.dismiss(id);
    };
    onEvent('sync:status', onStatus);
    onEvent('terminal-credentials-updated', onReset);
    return () => {
      inFlight.current = null;
      offEvent('sync:status', onStatus);
      offEvent('terminal-credentials-updated', onReset);
    };
  }, [id, visible]);

  const openSettings = () => {
    dismiss();
    window.dispatchEvent(new CustomEvent('pos:recovery-route', {
      detail: { screen: 'connectionSettings', params: { section: 'connection' } },
    }));
  };

  const refresh = async () => {
    if (inFlight.current || !visible) return;
    const request = Symbol();
    inFlight.current = request;
    setRefreshing(true);
    setOffline(false);
    try {
      const bridge = getBridge();
      const reply = requireSettingsSuccess(await bridge.terminalConfig.syncFromAdmin()) as SyncReply;
      if (inFlight.current !== request) return;
      if (reply?.success !== true && reply?.data?.success !== true) throw new Error('unconfirmed');
      const status: SyncReply = await bridge.sync.getStatus();
      if (inFlight.current !== request) return;
      if (!resumed(status)) throw new Error('unconfirmed');
      emitCompatEvent('terminal-auth-resumed', status?.data ?? status);
      dismiss();
      toast.success(t('system.remoteAuthPausedRefreshSuccess'));
    } catch (error) {
      if (inFlight.current !== request) return;
      if (!navigator.onLine || /offline|network|cannot reach admin dashboard|timed?\s*out|failed to fetch/i.test(String(error))) {
        setOffline(true);
      } else {
        openSettings();
        toast.error(t('system.remoteAuthPausedRefreshFailed'));
      }
    } finally {
      if (inFlight.current === request) {
        inFlight.current = null;
        setRefreshing(false);
      }
    }
  };

  return (
    // This notice is portaled outside CashierRecovery. Its controls must work before check-in.
    <section className="terminal-auth-notice" data-cashier-recovery="true"
      data-visible={visible} aria-hidden={!visible}>
      <div className="terminal-auth-notice__header">
        <span className="terminal-auth-notice__icon"><CloudOff aria-hidden="true" /></span>
        <h2>{t('system.remoteAuthPausedTitle')}</h2>
        <button type="button" aria-label={t('common.actions.close')} disabled={!visible}
          className="liquid-glass-modal-close terminal-auth-notice__close" onClick={dismiss}>
          <X aria-hidden="true" />
        </button>
      </div>
      <p role="alert">{t('sync.healthModal.problems.terminalNotAuthorized')}</p>
      <p>{offline ? t('system.remoteAuthPausedOffline') : message}</p>
      <div className="terminal-auth-notice__actions">
        <button type="button" className={solidButton('primary', 'sm') + ' pos-solid-btn--wrap'}
          onClick={refresh} disabled={!visible || refreshing} aria-busy={refreshing}>
          <RefreshCw aria-hidden="true" />
          <span aria-live="polite">{t(refreshing ? 'system.remoteAuthPausedRefreshing' : 'system.remoteAuthPausedRefresh')}</span>
        </button>
        <button type="button" className={solidButton('secondary', 'sm') + ' pos-solid-btn--wrap'}
          onClick={openSettings} disabled={!visible}>
          <Settings2 aria-hidden="true" />
          {t('system.remoteAuthPausedSettings')}
        </button>
      </div>
    </section>
  );
}
