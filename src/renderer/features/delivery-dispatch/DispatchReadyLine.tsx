import { memo } from 'react';
import { useTranslation } from 'react-i18next';
import { driverReturnTime } from '../../types/driverReturn';
import { assignmentOrderId, type AcceptanceOrder } from './driver-acceptance';
import { useDispatchPlan } from './dispatch-plan-store';
import { canMarkDispatchReady } from './dispatch-ready';

// Why a ready order has no driver, in the till's attention colour so a busy cashier sees it.
const WAITING_TEXT = {
  no_driver: 'driverDispatch.noDriver',
  drivers_holding: 'driverDispatch.driversBusy',
  declined_by_all: 'driverDispatch.declined',
} as const;

export const DispatchReadyLine = memo(function DispatchReadyLine({ order }: { order: AcceptanceOrder }) {
  const { t } = useTranslation();
  const eligible = canMarkDispatchReady(order);
  const serverId = assignmentOrderId(order);
  const readyAt = useDispatchPlan(state => eligible && state.mode !== 'manual' ? state.marks.get(order.id)?.ready_at : undefined);
  const waiting = useDispatchPlan(state => readyAt ? state.plan?.waitingByOrder.get(serverId) : undefined);
  const driverId = useDispatchPlan(state => readyAt ? state.plan?.byOrder.get(serverId)?.driverId : undefined);
  const name = useDispatchPlan(state => driverId ? state.driverNames.get(driverId) : undefined);
  if (!readyAt) return null;
  const reason = !driverId && waiting ? t(WAITING_TEXT[waiting] ?? WAITING_TEXT.drivers_holding) : null;
  return (
    <div className="text-xs font-medium text-(--pos-s-muted)">
      {t('driverDispatch.readySince', { time: driverReturnTime(readyAt) })}
      {driverId && <> · {name || t('driverDispatch.unknownDriver')}</>}
      {reason && <> · <span className="font-semibold text-(--pos-s-warn-ink)">{reason}</span></>}
    </div>
  );
});
