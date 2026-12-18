import { isStoreDeliveredOrder } from '../../../../../shared/platforms/store-delivery';
import type { PlatformReadyResult } from '../../../lib/ipc-adapter';
import { orderNoticeRefusalCode } from '../../../lib/order-open-notice';
import { isBoxOrder } from '../../components/order/box-order-decision';
import type { Order } from '../../types/orders';
import { markPlatformOrdersReady, type PlatformReadyTarget } from '../../utils/platformReadyAction';
import { isExternalPlatform } from '../../utils/plugin-icons';
import { markOrdersReady, useDispatchPlan, type DispatchMode, type ReadyMark } from './dispatch-plan-store';
import type { AcceptanceOrder } from './driver-acceptance';

const ACTIVE = new Set(['pending', 'confirmed', 'preparing', 'ready']);

type DispatchOrder = AcceptanceOrder & Pick<Order, 'external_platform_order_id' | 'external_plugin_order_id'>;

export function canMarkDispatchReady(order: DispatchOrder) {
  // Older Windows rows may carry only the legacy external order ID.
  const source = order.external_platform_order_id && !order.external_plugin_order_id
    ? { ...order, external_plugin_order_id: order.external_platform_order_id } : order;
  return (order.order_type || order.orderType)?.toLowerCase() === 'delivery' &&
    !order.driver_id && !order.driverId && ACTIVE.has(String(order.status || '').toLowerCase()) &&
    isStoreDeliveredOrder(source);
}

/** The existing platform action, including pickup orders and the platform's own riders. */
export function canNotifyPlatformReady(order: Order) {
  if (isBoxOrder(order)) return false;
  const plugin = order.plugin || order.order_plugin || order.platform || order.order_platform;
  const externalId = order.external_plugin_order_id || order.external_platform_order_id;
  return Boolean(plugin && externalId && isExternalPlatform(String(plugin))) &&
    ['pending', 'confirmed', 'preparing'].includes(String(order.status || '').toLowerCase());
}

export function dispatchReadyAction(
  orders: readonly Order[], mode: DispatchMode, marks: ReadonlyMap<string, ReadyMark>,
): 'mark' | 'undo' | null {
  if (mode === 'manual' || !orders.length ||
    orders.some(order => !canMarkDispatchReady(order) || canNotifyPlatformReady(order))) return null;
  return orders.every(order => marks.has(order.id)) ? 'undo' : 'mark';
}

/** Only orders whose existing platform action succeeded may also get a dispatch mark. */
export async function notifyPlatformReadyWithDispatch(
  orders: readonly (PlatformReadyTarget & { order: Order })[],
  notify: (orderId: string) => Promise<PlatformReadyResult | null | undefined>,
  onMarkError: () => void,
) {
  if (useDispatchPlan.getState().mode === 'manual') return markPlatformOrdersReady(orders, notify);
  const eligible = new Set(orders.filter(({ order }) => canMarkDispatchReady(order)).map(({ id }) => id));
  const marked: string[] = [];
  const outcome = await markPlatformOrdersReady(orders, async id => {
    const result = await notify(id);
    if (eligible.has(id) && result?.success && !result.alreadyClosed && !result.cancelled &&
      !orderNoticeRefusalCode(result)) marked.push(id);
    return result;
  });
  if (marked.length) {
    try {
      const state = await markOrdersReady(marked, true, 'button', { onlyIfChanged: true });
      if (state?.skipped.length) onMarkError();
    } catch {
      onMarkError();
    }
  }
  return outcome;
}

export function currentDispatchReadyAction(orders: readonly Order[]) {
  const { mode, marks } = useDispatchPlan.getState();
  return dispatchReadyAction(orders, mode, marks);
}

export function markKitchenDispatchReady(order: AcceptanceOrder, ready: boolean) {
  if (!canMarkDispatchReady(order)) return;
  return markOrdersReady([order.id], ready, 'kitchen', { onlyIfChanged: true });
}
