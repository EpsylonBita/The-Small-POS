import React, { useEffect, useState, useRef, useCallback } from 'react';
import { getBridge } from '../../../lib';
import { useI18n } from '../../contexts/i18n-context';
import { formatCurrency } from '../../utils/format';

type Reminder = { paymentId: string; amountCents: number; currency: string; orderNumber: string | null };

export function RegisterCardNotice() {
  const { t } = useI18n();
  const [pending, setPending] = useState<Reminder[]>([]);
  const generation = useRef(0);
  const refresh = useCallback(async (id?: string) => {
    const current = ++generation.current;
    try {
      const rows = await getBridge().invoke('payment_register_card_reminders', id);
      if (current === generation.current && Array.isArray(rows)) setPending(rows);
    } catch {
      // Keep the reminder visible if the local acknowledgement failed.
    }
  }, []);
  useEffect(() => {
    const onPayment = () => { void refresh(); };
    window.addEventListener('register-card-pending', onPayment);
    onPayment();
    return () => {
      ++generation.current;
      window.removeEventListener('register-card-pending', onPayment);
    };
  }, [refresh]);

  const next = pending[0];
  if (!next) return null;
  return (
    <aside role="alert" className="fixed inset-x-3 top-3 z-[2147483646] mx-auto flex max-w-2xl items-center gap-4 rounded-xl bg-yellow-400 p-4 font-semibold text-slate-950 shadow-lg">
      <div>
        {next.orderNumber && <strong>#{next.orderNumber} · </strong>}
        {t('orderDashboard.registerCardPending', { amount: formatCurrency(next.amountCents / 100, next.currency) })}
      </div>
      <button type="button" className="min-h-touch rounded-lg bg-slate-950 px-4 py-2 text-white active:scale-95"
        onClick={() => void refresh(next.paymentId)}>
        {t('orderDashboard.registerCardChecked')}
      </button>
    </aside>
  );
}
