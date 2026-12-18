import type { Order } from '../../shared/types/orders';

/**
 * Index one read of the ledger, including pending platform orders. The first
 * local row matching ANY identifier wins, even if a later row matches by id.
 * The indexes are discarded immediately and never cross a shift or branch.
 */
export function reconcileRefresh(current: readonly Order[], fetched: readonly Order[], now: number) {
  const byId = new Map<string, number>();
  const byNumber = new Map<string, number>();
  const byRemote = new Map<string, number>();
  for (let i = current.length - 1; i >= 0; i--) {
    const order = current[i];
    const number = order.orderNumber || order.order_number;
    byId.set(order.id, i);
    if (number) byNumber.set(number, i);
    if (order.supabase_id) byRemote.set(order.supabase_id, i);
  }

  const effectiveFetchedOrders = fetched.map(order => {
    const number = order.orderNumber || order.order_number;
    const index = Math.min(
      byId.get(order.id) ?? Infinity,
      number ? byNumber.get(number) ?? Infinity : Infinity,
      order.supabase_id ? byRemote.get(order.supabase_id) ?? Infinity : Infinity,
    );
    if (index === Infinity) return order;
    const local = current[index];
    const localStatus = String(local.status || '').toLowerCase();
    if (localStatus !== 'cancelled' && localStatus !== 'canceled') return order;
    const status = String(order.status || '').toLowerCase();
    if (status === 'cancelled' || status === 'canceled') return order;
    return { ...order, status: local.status, updatedAt: local.updatedAt || local.updated_at };
  });

  // A just-created order may not have committed by the time this read began.
  // Check every identifier, including aliases belonging to a later local row.
  const recent = current.filter(order =>
    now - new Date(order.createdAt || order.created_at || 0).getTime() < 30_000,
  );
  if (!recent.length) return { effectiveFetchedOrders, preservedOrders: recent };
  const ids = new Set<string>();
  const numbers = new Set<string>();
  const remoteIds = new Set<string>();
  for (const order of fetched) {
    ids.add(order.id);
    const number = order.orderNumber || order.order_number;
    if (number) numbers.add(number);
    if (order.supabase_id) remoteIds.add(order.supabase_id);
  }
  const preservedOrders = recent.filter(order => {
    const number = order.orderNumber || order.order_number;
    return !ids.has(order.id) && !(number && numbers.has(number))
      && !(order.supabase_id && remoteIds.has(order.supabase_id));
  });
  return { effectiveFetchedOrders, preservedOrders };
}
