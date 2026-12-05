import { useEffect } from 'react';
import { listen } from '@tauri-apps/api/event';
import { toast } from 'react-hot-toast';
import { useTranslation } from 'react-i18next';
import { useOrderStore } from '../../hooks/useOrderStore';
import type { DriverReturnMetadata } from '../../types/driverReturn';
import { formatGridOrderNumber } from '../../utils/gridOrderNumber';

export function DriverReturnNoticeManager({ enabled }: { enabled: boolean }) {
  const { t } = useTranslation();

  useEffect(() => {
    if (!enabled) return;
    let disposed = false;
    const unlisten = listen<DriverReturnMetadata>('driver_return_applied', ({ payload }) => {
      if (disposed) return;
      void useOrderStore.getState().loadOrders();
      const id = `driver-return:${payload.returnId}`;
      toast.custom(() => (
        <div role="status" aria-live="polite"
          className="pointer-events-auto w-[min(30rem,calc(100vw-2rem))] rounded-2xl border border-slate-300 bg-white p-4 text-sm text-slate-900 shadow-xl dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100">
          <p>{t('driverReturn.notice', {
            driver: payload.driver,
            number: formatGridOrderNumber({ order_number: payload.orderNumber }).replace(/^#/, ''),
            reason: t(`driverReturn.reasons.${payload.reason}`),
          })}</p>
          <button type="button"
            className="mt-3 min-h-touch rounded-lg border border-slate-400 px-4 py-2 active:scale-[0.98] focus-visible:ring-2 focus-visible:ring-yellow-400"
            onClick={() => toast.remove(id)}>{t('driverReturn.dismiss')}</button>
        </div>
      ), { id, duration: Infinity });
    });
    return () => {
      disposed = true;
      void unlisten.then(stop => stop()).catch(() => {});
    };
  }, [enabled, t]);

  return null;
}
