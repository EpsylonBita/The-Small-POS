import { toast } from 'react-hot-toast';
import type { Order } from '../../types/orders';
import { assignmentOrderId } from './driver-acceptance';
import { isFreshDispatchRead, useDispatchPlan } from './dispatch-plan-store';
import { canMarkDispatchReady } from './dispatch-ready';

export function currentOffer(order: Order, mode: 'suggest' | 'auto') {
  const state = useDispatchPlan.getState();
  if (state.mode !== mode || state.plan?.mode !== mode || !isFreshDispatchRead(state.plan) ||
    state.clearedMarks.has(order.id) || !canMarkDispatchReady(order)) return;
  return state.plan.byOrder.get(assignmentOrderId(order));
}

/** The ordinary till assignment, used by both the driver picker and dispatch suggestions. */
export async function assignDeliveryOrders(
  orderIds: readonly string[],
  driverId: string,
  assign: (orderId: string, driverId: string) => Promise<boolean>,
  reload: () => Promise<unknown>,
  t: (key: 'orderDashboard.driverAssigned' | 'orderDashboard.driverAssignFailed', options?: { count: number }) => string,
  onFinished?: () => void,
  assignedMessage?: string,
) {
  if (!orderIds.length) return;
  try {
    let successCount = 0;
    for (const id of orderIds) {
      if (await assign(id, driverId)) successCount++;
    }
    if (successCount) toast.success(
      successCount === orderIds.length && assignedMessage
        ? assignedMessage
        : t('orderDashboard.driverAssigned', { count: successCount }),
    );
    if (successCount < orderIds.length) toast.error(t('orderDashboard.driverAssignFailed'));
    onFinished?.();
    await reload();
  } catch {
    toast.error(t('orderDashboard.driverAssignFailed'));
  }
}
