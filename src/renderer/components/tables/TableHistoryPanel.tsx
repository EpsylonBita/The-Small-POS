import React, { useEffect, useState } from 'react';
import { useI18n } from '../../contexts/i18n-context';
import { posApiGet } from '../../utils/api-helpers';
import { formatCurrency, formatDateTime } from '../../utils/format';
import { formatCompactOrderNumberForDisplay } from '../../utils/orderNumberUtils';

type HistoryOrder = { id: string; order_number?: string; created_at: string; status: string; payment_status: string; total_amount: number; currency?: string | null };
export function TableHistoryPanel({ tableId }: { tableId: string }) {
  const { t, language } = useI18n();
  const [rows, setRows] = useState<HistoryOrder[]>([]);
  const [offset, setOffset] = useState(0);
  const [retry, setRetry] = useState(0);
  const [loading, setLoading] = useState(false);
  const [failed, setFailed] = useState(false);
  const [more, setMore] = useState(false);
  useEffect(() => { setRows([]); setOffset(0); setMore(false); }, [tableId]);
  useEffect(() => {
    let cancelled = false;
    setLoading(true); setFailed(false);
    posApiGet<{ orders: HistoryOrder[]; has_more: boolean }>(`/api/pos/tables/${encodeURIComponent(tableId)}/history?limit=50&offset=${offset}`)
      .then(result => {
        if (cancelled) return;
        if (!result.success || !Array.isArray(result.data?.orders)) throw new Error('History unavailable');
        setRows(previous => [...new Map([...(offset ? previous : []), ...result.data!.orders].map(row => [row.id, row])).values()]);
        setMore(result.data.has_more === true);
      }).catch(() => { if (!cancelled) setFailed(true); })
      .finally(() => { if (!cancelled) setLoading(false); });
    return () => { cancelled = true; };
  }, [tableId, offset, retry]);
  return <section className="table-history-panel" aria-label={t('tables.historyTitle', { table: '', defaultValue: 'Table history' })} aria-busy={loading}>
    {rows.length > 0 && <ul className="pos-service-group table-history-list">
      {rows.map(row => <li key={row.id} className="table-history-entry">
        <strong>{formatCompactOrderNumberForDisplay(row.order_number || row.id)}</strong>
        <span className="table-history-amount">{formatCurrency(Number(row.total_amount), row.currency || null, language)}</span>
        <time dateTime={row.created_at}>{formatDateTime(row.created_at, { dateStyle: 'short', timeStyle: 'short' }, language)}</time>
        <div className="table-history-states">
          <span>{t(`orders.status.${row.status === 'out_for_delivery' ? 'outForDelivery' : row.status}`, { defaultValue: row.status })}</span>
          <span className="table-history-payment" data-status={row.payment_status}>{t(
            row.payment_status === 'paid' ? 'payment.receipt.paid' : row.payment_status === 'partially_paid'
              ? 'payment.split.partiallyPaid' : `payment.status.${row.payment_status}`, { defaultValue: row.payment_status })}</span>
        </div>
      </li>)}
    </ul>}
    {!rows.length && !loading && !failed && <p>{t('tables.noHistory', { defaultValue: 'No order history for this table' })}</p>}
    {loading && <p role="status">{t('common.loading', { defaultValue: 'Loading…' })}</p>}
    {failed && <div role="alert"><p>{t('tables.historyLoadFailed')}</p><button type="button" className="pos-service-action" onClick={() => setRetry(value => value + 1)}>{t('common.retry', { defaultValue: 'Retry' })}</button></div>}
    {more && !loading && !failed && <button type="button" className="pos-service-action" onClick={() => setOffset(value => value + 50)}>{t('tables.historyLoadMore')}</button>}
  </section>;
}
