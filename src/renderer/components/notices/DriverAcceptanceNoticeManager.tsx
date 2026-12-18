import { useEffect, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { toast } from 'react-hot-toast';
import { useOrderStore } from '../../hooks/useOrderStore';
import type { Order } from '../../types/orders';
import { formatGridOrderNumber } from '../../utils/gridOrderNumber';
import {
  ASSIGNMENT_EVENT, ASSIGNMENT_MAX_AGE_MS, acceptanceForOrder, assignmentKey, projectAcceptance,
  reconcileAcceptanceNotices, type AcceptanceNotices, type AssignmentRead,
} from '../../features/delivery-dispatch/driver-acceptance';
import {
  resetDriverAcceptance, setDriverAssignmentRead, tickDriverAcceptance, useDriverAcceptance,
} from '../../features/delivery-dispatch/driver-acceptance-store';
import { DriverChangeDialog, type DriverChangeTarget } from '../modals/DriverChangeDialog';
import { useAcceptanceOrders } from '../../features/delivery-dispatch/useAcceptanceOrders';
import { DriverAcceptanceToast } from '../../features/delivery-dispatch/DriverAcceptanceToast';

const toastId = (id: string) => `driver-acceptance:${id}`;

export function DriverAcceptanceNoticeManager({ enabled }: { enabled: boolean }) {
  const rows = useAcceptanceOrders();
  const notices = useRef<AcceptanceNotices<Order>>({ active: new Map(), shown: new Set() });
  const [target, setTarget] = useState<DriverChangeTarget | null>(null);

  useEffect(() => {
    if (!enabled) {
      setTarget(null);
      return;
    }
    let disposed = false;
    let expiry: number | undefined;
    const unlisten = listen<AssignmentRead | null>(ASSIGNMENT_EVENT, ({ payload }) => {
      if (disposed) return;
      window.clearTimeout(expiry);
      setDriverAssignmentRead(payload);
      if (payload?.assignments.length) {
        const delay = payload.received_at_ms + ASSIGNMENT_MAX_AGE_MS + 1 - Date.now();
        if (delay > 0) expiry = window.setTimeout(tickDriverAcceptance, delay);
      }
    }).catch(() => undefined);
    const timer = window.setInterval(tickDriverAcceptance, 1000);
    return () => {
      disposed = true;
      window.clearInterval(timer);
      window.clearTimeout(expiry);
      void unlisten.then(stop => stop?.()).catch(() => {});
      resetDriverAcceptance();
      for (const id of notices.current.active.keys()) toast.remove(toastId(id));
      notices.current = { ...notices.current, active: new Map() };
    };
  }, [enabled]);

  useEffect(() => {
    if (!enabled) return;
    const overdue = rows.filter(({ state, order }) => state === 'overdue' && (order.driver_name || order.driverName));
    const { next, show, remove } = reconcileAcceptanceNotices(notices.current, overdue);
    notices.current = next;
    for (const id of remove) toast.remove(toastId(id));
    for (const { assignment, order } of show) {
      const id = assignmentKey(assignment);
      const dismiss = () => {
        const active = new Map(notices.current.active);
        active.delete(id);
        notices.current = { ...notices.current, active };
        toast.remove(toastId(id));
      };
      const changeDriver = () => {
        dismiss();
        const current = useOrderStore.getState().orders.find(candidate => candidate.id === order.id);
        if (!current) return;
        const { snapshot } = useDriverAcceptance.getState();
        const row = acceptanceForOrder(projectAcceptance(snapshot, Date.now()), current);
        if (row?.state !== 'overdue' || row.key !== id) return;
        setTarget(previous => previous ?? {
          orderId: current.id,
          orderNumber: formatGridOrderNumber(current),
          currentDriverId: assignment.driver_staff_id,
          currentDriverName: current.driver_name || current.driverName || null,
        });
      };
      toast.custom(() => (
        <DriverAcceptanceToast
          driver={(order.driver_name || order.driverName)!}
          number={formatGridOrderNumber(order)}
          onChangeDriver={changeDriver}
          onDismiss={dismiss}
        />
      ), { id: toastId(id), duration: Infinity });
    }
  }, [enabled, rows]);

  if (!enabled || !target) return null;
  return (
    <DriverChangeDialog
      target={target}
      onClose={() => setTarget(null)}
      onChanged={async () => {
        setTarget(null);
        await useOrderStore.getState().loadOrders();
      }}
    />
  );
}
