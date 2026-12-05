import { useMemo } from 'react';
import { useOrderStore } from '../../hooks/useOrderStore';
import type { Order } from '../../types/orders';
import { acceptanceForOrder, assignmentOrderId, type DriverAcceptance } from './driver-acceptance';
import { useDriverAcceptance } from './driver-acceptance-store';

export type AcceptanceOrderRow = DriverAcceptance & { order: Order };

const NO_ORDERS: Order[] = [];

export function useAcceptanceOrders() {
  // Mounted at the app root: a store without its order list must never take the till down.
  const orders = useOrderStore(state => state.orders) ?? NO_ORDERS;
  const states = useDriverAcceptance(state => state.states);
  const ordersById = useMemo(() => new Map(orders.map(order => [assignmentOrderId(order), order])), [orders]);

  return useMemo(() => {
    const rows: AcceptanceOrderRow[] = [];
    for (const id of states.keyByOrder.keys()) {
      const order = ordersById.get(id);
      if (!order) continue;
      const row = acceptanceForOrder(states, order);
      if (row) rows.push({ ...row, order });
    }
    return rows;
  }, [ordersById, states]);
}
