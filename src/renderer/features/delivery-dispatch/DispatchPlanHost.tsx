import { useEffect, useMemo, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { toast } from 'react-hot-toast';
import { useTranslation } from 'react-i18next';
import { getBridge } from '../../../lib';
import { DriverAssignmentModal } from '../../components/modals/DriverAssignmentModal';
import { useOrderStore } from '../../hooks/useOrderStore';
import { useResolvedPosIdentity } from '../../hooks/useResolvedPosIdentity';
import { storeLacksModule, useStoreLacks } from '../../services/store-acquisitions';
import type { Order } from '../../types/orders';
import { formatGridOrderNumber } from '../../utils/gridOrderNumber';
import { ASSIGNMENT_MAX_AGE_MS, assignmentOrderId } from './driver-acceptance';
import { assignDeliveryOrders, currentOffer } from './driver-assignment-action';
import {
  DISPATCH_READ_EVENT, PICKUP_REFUSED_EVENT, READY_CHANGED_EVENT,
  isOfferOverdue, offerKey, readDispatchReadyState, resetDispatchPlan,
  setDispatchRead, setDispatchReadyState, tickDispatchPlan, useDispatchPlan,
  type DispatchRead, type ReadyState,
} from './dispatch-plan-store';
import { canMarkDispatchReady } from './dispatch-ready';
import { dispatchNoticeButton, dispatchNoticePanel, DriverAcceptanceToast } from './DriverAcceptanceToast';

type PickupRefusal = { order_number: string; driver_name: string; reason_code: string };
const noOrders: Order[] = [];
const lacksDispatch = () => storeLacksModule('delivery_dispatch');

export function DispatchPlanHost({ enabled }: { enabled: boolean }) {
  const lacks = useStoreLacks(lacksDispatch);
  return enabled && !lacks ? <ScopedDispatchHost /> : null;
}

function ScopedDispatchHost() {
  const { organizationId, branchId, terminalId, isReady } = useResolvedPosIdentity('branch');
  if (!isReady || !organizationId || !branchId || !terminalId) return null;
  return <DispatchListeners key={JSON.stringify([organizationId, branchId, terminalId])} branchId={branchId} />;
}

function DispatchListeners({ branchId }: { branchId: string }) {
  useEffect(() => {
    let disposed = false;
    let readingNames = false;
    let expiry: number | undefined;
    let nextPickupNotice = 0;
    const pickupNotices = new Set<string>();
    const stop: Array<() => void> = [];
    const attach = async <T,>(event: string, receive: (payload: T) => void) => {
      const unlisten = await listen<T>(event, ({ payload }) => {
        if (!disposed) receive(payload);
      });
      if (disposed) unlisten();
      else stop.push(unlisten);
    };

    const readNames = async (read: DispatchRead) => {
      const known = useDispatchPlan.getState().driverNames;
      if (readingNames || !read.offers.some(offer => !known.has(offer.driver_staff_id))) return;
      readingNames = true;
      try {
        // The same local SQLite shift list the driver chooser uses.
        const result: unknown = await getBridge().drivers.getActive(branchId);
        if (disposed) return;
        const data = result && typeof result === 'object' && 'data' in result ? result.data : result;
        if (!Array.isArray(data)) return;
        const names = new Map(known);
        for (const driver of data) {
          const id = driver?.id || driver?.staffId || driver?.staff_id;
          const name = driver?.name || driver?.staffName || driver?.staff_name;
          if (typeof id === 'string' && typeof name === 'string' && name.trim()) names.set(id, name.trim());
        }
        if (names.size !== known.size) useDispatchPlan.setState({ driverNames: names });
      } catch { /* The next good read retries missing names. */ }
      finally { readingNames = false; }
    };

    void Promise.allSettled([
      attach<ReadyState>(READY_CHANGED_EVENT, setDispatchReadyState),
      attach<DispatchRead | null>(DISPATCH_READ_EVENT, read => {
        window.clearTimeout(expiry);
        setDispatchRead(read);
        if (!read || !useDispatchPlan.getState().plan) return;
        expiry = window.setTimeout(tickDispatchPlan, Math.max(0, read.received_at_ms + ASSIGNMENT_MAX_AGE_MS - Date.now()));
        void readNames(read);
      }),
      attach<PickupRefusal>(PICKUP_REFUSED_EVENT, refusal => {
        if (refusal.reason_code === 'ORDER_CANCELLED') return;
        const id = `dispatch-pickup-refused:${++nextPickupNotice}`;
        pickupNotices.add(id);
        toast.custom(() => <PickupRefusalToast refusal={refusal} onDismiss={() => {
          pickupNotices.delete(id);
          toast.remove(id);
        }} />, { id, duration: Infinity });
      }),
    ]).then(() => {
      if (!disposed) void readDispatchReadyState().catch(() => {});
    });
    const timer = window.setInterval(tickDispatchPlan, 1000);
    return () => {
      disposed = true;
      window.clearTimeout(expiry);
      window.clearInterval(timer);
      stop.forEach(unlisten => unlisten());
      pickupNotices.forEach(id => toast.remove(id));
      resetDispatchPlan();
    };
  }, [branchId]);

  return <OverdueOfferNotices branchId={branchId} />;
}

function PickupRefusalToast({ refusal, onDismiss }: { refusal: PickupRefusal; onDismiss: () => void }) {
  const { t } = useTranslation();
  const known = ['ORDER_NOT_FOUND', 'ALREADY_ASSIGNED', 'SHIFT_CLOSED', 'PLATFORM_FLEET'];
  const reason = known.includes(refusal.reason_code) ? refusal.reason_code : 'other';
  return (
    <div role="status" aria-live="polite" className={dispatchNoticePanel}>
      <p>{t('driverDispatch.pickupRefused', {
        driver: refusal.driver_name, number: refusal.order_number, reason: t(`driverDispatch.refusal.${reason}`),
      })}</p>
      <button type="button" className={`${dispatchNoticeButton} mt-3`} onClick={onDismiss}>{t('driverAcceptance.dismiss')}</button>
    </div>
  );
}

const offerNoticeId = (key: string) => `dispatch-offer:${key}`;

function OverdueOfferNotices({ branchId }: { branchId: string }) {
  const { t } = useTranslation();
  const orders = useOrderStore(state => state.orders) ?? noOrders;
  const orderByServerId = useMemo(() => new Map(orders.map(order => [assignmentOrderId(order), order])), [orders]);
  const mode = useDispatchPlan(state => state.mode);
  const plan = useDispatchPlan(state => state.plan);
  const count = useDispatchPlan(state => state.overdueCount);
  const names = useDispatchPlan(state => state.driverNames);
  const clearedMarks = useDispatchPlan(state => state.clearedMarks);
  const shown = useRef(new Set<string>());
  const active = useRef(new Set<string>());
  const [targetId, setTargetId] = useState<string | null>(null);

  useEffect(() => () => active.current.forEach(key => toast.remove(offerNoticeId(key))), []);
  useEffect(() => {
    if (mode !== 'auto') shown.current.clear();
    if (plan && plan.mode === 'auto') {
      const current = new Set([...plan.byOrder.values()].map(row => offerKey(row.driverId, row.order.order_id)));
      for (const key of shown.current) if (!current.has(key)) shown.current.delete(key);
    }
    const overdue = new Map<string, { order: Order; driverId: string }>();
    if (count && plan?.mode === 'auto') {
      for (const [id, row] of plan.byOrder) {
        const order = orderByServerId.get(id);
        if (order && canMarkDispatchReady(order) && !clearedMarks.has(order.id) && isOfferOverdue(row, Date.now())) {
          overdue.set(offerKey(row.driverId, id), { order, driverId: row.driverId });
        }
      }
    }
    for (const key of active.current) {
      if (!overdue.has(key)) {
        toast.remove(offerNoticeId(key));
        active.current.delete(key);
        // A temporary loss of the read can hide an undismissed notice. Bring it back on recovery.
        if (!plan) shown.current.delete(key);
      }
    }
    for (const [key, { order, driverId }] of overdue) {
      if (shown.current.has(key)) continue;
      const name = names.get(driverId) || t('driverDispatch.unknownDriver');
      shown.current.add(key);
      active.current.add(key);
      const dismiss = () => {
        active.current.delete(key);
        toast.remove(offerNoticeId(key));
      };
      toast.custom(() => <DriverAcceptanceToast driver={name} number={formatGridOrderNumber(order)}
        onDismiss={dismiss} onChangeDriver={() => {
          dismiss();
          const current = useOrderStore.getState().orders.find(row => row.id === order.id);
          const offer = current && currentOffer(current, 'auto');
          if (offer?.driverId === driverId && isOfferOverdue(offer, Date.now())) setTargetId(order.id);
        }} />, { id: offerNoticeId(key), duration: Infinity });
    }
  }, [mode, plan, count, names, orderByServerId, clearedMarks, t]);

  if (targetId === null) return null;
  return <DriverAssignmentModal isOpen orderCount={1} branchId={branchId}
    onClose={() => setTargetId(null)}
    onDriverAssign={driver => {
      const { orders: current, assignDriver, loadOrders } = useOrderStore.getState();
      const order = current.find(row => row.id === targetId);
      if (order && canMarkDispatchReady(order)) void assignDeliveryOrders(
        [targetId], driver.id, assignDriver, loadOrders, t, undefined,
        t('modals.driverAssignment.assignedTo', { name: driver.name }),
      );
    }} />;
}
