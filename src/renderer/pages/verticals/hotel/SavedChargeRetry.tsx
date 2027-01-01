import React, { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import toast from 'react-hot-toast';
import { formatCurrency } from '../../../utils/format';
import { retryHotelCharge, savedHotelCharges } from '../../../services/HotelSettlementService';
import { isModuleRequiredApiError } from '../../../utils/api-helpers';

export function SavedChargeRetry({ folioId, refresh }: { folioId: string; refresh: () => Promise<unknown> }) {
  const { t } = useTranslation();
  const [busy, setBusy] = useState(false);
  const [, redraw] = useState(0);
  useEffect(() => {
    const changed = (event: Event) => {
      if ((event as CustomEvent).detail === folioId) redraw(value => value + 1);
    };
    window.addEventListener('hotel-charge-changed', changed);
    return () => window.removeEventListener('hotel-charge-changed', changed);
  }, [folioId]);
  const saved = savedHotelCharges(folioId);
  if (!saved.length) return null;

  const retry = async (requestId: string) => {
    if (busy) return;
    setBusy(true);
    try {
      const response = await retryHotelCharge(folioId, requestId);
      if (!response.success || response.data?.success === false) {
        toast.error(t(isModuleRequiredApiError(response.error || response.data?.error || response.code)
          ? 'guestBilling.errors.moduleRequired' : 'roomsView.toasts.chargeFailed'));
        return;
      }
      toast.success(t('roomsView.toasts.chargeAdded'));
      await refresh();
    } catch {
      toast.error(t('roomsView.toasts.chargeFailed'));
    } finally {
      setBusy(false);
    }
  };

  return <>{saved.map(({ key, body }) => (
    <button key={key} type="button" className="rounded-xl bg-yellow-400 px-4 py-2 text-black" disabled={busy}
      onClick={() => void retry(String(body.clientRequestId))}>
      {String(body.description ?? '')} {formatCurrency(Number(body.amount) * Number(body.quantity ?? 1), String(body.currency))}
      {' · '}{t('hotelMoney.errors.CHARGE_REQUEST_CONFLICT')} {t('common.retry')}
    </button>
  ))}</>;
}
