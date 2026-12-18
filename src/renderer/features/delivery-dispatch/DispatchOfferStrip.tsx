import { memo, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { solidButton } from '../../components/settings/SettingsKit';
import type { Order } from '../../types/orders';
import { driverReturnTime } from '../../types/driverReturn';
import { formatGridOrderNumber } from '../../utils/gridOrderNumber';
import { acceptanceElapsed, assignmentOrderId } from './driver-acceptance';
import { currentOffer } from './driver-assignment-action';
import { isOfferOverdue, useDispatchPlan, type DispatchOffer, type DispatchRead } from './dispatch-plan-store';
import { canMarkDispatchReady } from './dispatch-ready';

type StripProps = {
  orders: readonly Order[];
  onGive: (orderIds: readonly string[], driverId: string) => Promise<void>;
  onChooseDriver: (orderId: string) => void;
};

function minutesSince(timestamp: string | undefined, now: number) {
  const elapsed = timestamp ? now - Date.parse(timestamp) : NaN;
  return Number.isFinite(elapsed) ? Math.max(0, Math.floor(elapsed / 60_000)) : null;
}

const touchButton = (variant?: Parameters<typeof solidButton>[0]) =>
  `${solidButton(variant)} min-h-touch active:scale-[0.98]`;

function OfferRow({ offer, ordersById, plan, onGive, onChooseDriver }: {
  offer: DispatchOffer;
  ordersById: ReadonlyMap<string, Order>;
  plan: NonNullable<ReturnType<typeof useDispatchPlan.getState>['plan']>;
} & Omit<StripProps, 'orders'>) {
  const { t } = useTranslation();
  const now = useDispatchPlan(state => state.now);
  const clearedMarks = useDispatchPlan(state => state.clearedMarks);
  const name = useDispatchPlan(state => state.driverNames.get(offer.driver_staff_id));
  const locked = useRef(false);
  const [busy, setBusy] = useState(false);
  const suggest = plan.mode === 'suggest';
  const rows = offer.orders.flatMap((offered, index) => {
    const order = ordersById.get(offered.order_id);
    return order && !clearedMarks.has(order.id) ? [{ order, offered, nearby: index > 0 || offer.reason === 'nearby' }] : [];
  });
  if (!rows.length) return null;

  const serverNow = Date.parse(plan.server_time) + (now - plan.received_at_ms);
  const wait = minutesSince(plan.queue.find(row => row.staff_id === offer.driver_staff_id)?.since, serverNow);
  const give = async () => {
    if (locked.current ||
      rows.some(({ order }) => currentOffer(order, 'suggest')?.driverId !== offer.driver_staff_id)) return;
    locked.current = true;
    setBusy(true);
    try { await onGive(rows.map(({ order }) => order.id), offer.driver_staff_id); }
    finally { locked.current = false; setBusy(false); }
  };
  return (
    <li className="flex flex-wrap items-center gap-x-4 gap-y-2 rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) p-3">
      <div className="min-w-28">
        <p className="font-semibold">{name || t('driverDispatch.unknownDriver')}</p>
        {suggest ? wait !== null && <p className="text-sm text-(--pos-s-muted)">{t('driverDispatch.driverWaiting', { count: wait })}</p>
          : <p className="text-sm text-(--pos-s-muted)">{t('driverDispatch.atStore')}</p>}
      </div>
      <ul className="flex min-w-0 flex-1 flex-wrap gap-2">
        {rows.map(({ order, offered, nearby }) => {
          const entry = plan.byOrder.get(offered.order_id)!;
          const marked = plan.readyByOrder.get(offered.order_id);
          const age = minutesSince(marked?.ready_at, serverNow);
          const elapsed = acceptanceElapsed(Math.floor(Math.max(0, now - entry.firstSeen) / 1000));
          const overdue = !suggest && isOfferOverdue(entry, now);
          const street = (order.delivery_address || order.deliveryAddress || order.address || '').split(',')[0].trim();
          const status = suggest ? describeReady(marked, age, t) : offered.accepted_at
            ? t('driverDispatch.accepted', { time: driverReturnTime(offered.accepted_at) })
            : t(overdue ? 'driverDispatch.overdue' : 'driverDispatch.offerWaiting', { elapsed });
          return (
            <li key={order.id} className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 rounded-lg border border-(--pos-s-border) bg-(--pos-s-surface) px-3 py-2">
              <div className="min-w-0">
                <p className="wrap-break-word"><strong>{formatGridOrderNumber(order)}</strong>{street && <> · {street}</>}</p>
                {status && <span className={overdue
                  ? 'inline-block rounded-full bg-[#facc15] px-2 py-0.5 text-sm font-semibold text-black'
                  : 'text-sm text-(--pos-s-muted)'}>{status}</span>}
                {suggest && nearby && <span className="text-sm text-(--pos-s-muted)"> · {t('driverDispatch.nearby')}</span>}
              </div>
              {overdue && (
                <button type="button" className={touchButton()} onClick={() => {
                  const current = currentOffer(order, 'auto');
                  if (current?.driverId === offer.driver_staff_id && isOfferOverdue(current, Date.now())) onChooseDriver(order.id);
                }}>{t('driverAcceptance.changeDriver')}</button>
              )}
            </li>
          );
        })}
      </ul>
      {suggest && (
        <button type="button" className={touchButton('primary')} disabled={busy} onClick={() => void give()}>
          {t(rows.length > 1 ? 'driverDispatch.giveBoth' : 'driverDispatch.give')}
        </button>
      )}
    </li>
  );
}

function describeReady(
  mark: DispatchRead['ready'][number] | undefined, age: number | null, t: ReturnType<typeof useTranslation>['t'],
) {
  if (!mark) return null;
  return mark.late && age !== null
    ? t('driverDispatch.late', { count: age })
    : t('driverDispatch.readyTime', { time: driverReturnTime(mark.ready_at) });
}

export const DispatchOfferStrip = memo(function DispatchOfferStrip({ orders, onGive, onChooseDriver }: StripProps) {
  const plan = useDispatchPlan(state => state.plan);
  if (!plan?.offers.length) return null;
  return <VisibleOffers plan={plan} orders={orders} onGive={onGive} onChooseDriver={onChooseDriver} />;
});

function VisibleOffers({ plan, orders, onGive, onChooseDriver }: StripProps & {
  plan: NonNullable<ReturnType<typeof useDispatchPlan.getState>['plan']>;
}) {
  const { t } = useTranslation();
  const clearedMarks = useDispatchPlan(state => state.clearedMarks);
  const ordersById = useMemo(() => new Map(orders.filter(canMarkDispatchReady).map(order => [assignmentOrderId(order), order])), [orders]);
  const offers = plan.offers.filter(offer => offer.orders.some(row => {
    const order = ordersById.get(row.order_id);
    return order && !clearedMarks.has(order.id);
  }));
  if (!offers.length) return null;
  return (
    <ul aria-label={t('driverDispatch.offers')} className="max-h-[36vh] shrink-0 space-y-2 overflow-y-auto py-2 text-(--pos-s-fg)">
      {offers.map(offer => (
        <OfferRow key={offer.driver_staff_id} offer={offer} ordersById={ordersById} plan={plan} onGive={onGive} onChooseDriver={onChooseDriver} />
      ))}
    </ul>
  );
}
