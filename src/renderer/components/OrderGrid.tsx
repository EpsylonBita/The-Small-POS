import React, { memo, useLayoutEffect, useMemo, useState } from 'react';
import { EmptyOrdersPip } from './icons/EmptyOrdersPip';
import { useTranslation } from 'react-i18next';
import { useOrderStore } from '../hooks/useOrderStore';
import type { Order } from '../types/orders';
import OrderCard from './order/OrderCard';
import { RepairOrderCard } from './order/RepairOrderCard';
import type { RepairCardRow } from '../../../../shared/types/repair-board';
import SkeletonLoader from './ui/SkeletonLoader';
import { OrderLane } from './OrderLane';
import { shouldShowInCompletedOrderLane, shouldShowInStandardOrderLane } from '../utils/tableOrderFlow';
import { useAcquiredModules } from '../hooks/useAcquiredModules';
import { useLocalPreparationSnapshot } from '../hooks/useLocalPreparation';
import { selectActiveKitchenStage } from './order/KitchenStageBadge';

const isCancelledOrderStatus = (status: unknown): boolean => {
  const normalized = String(status || '').toLowerCase();
  return normalized === 'cancelled' || normalized === 'canceled';
};

interface OrderGridProps {
  orders?: Order[];
  repairs?: RepairCardRow[];
  selectedRepairId?: string | null;
  onSelectRepair?: (id: string) => void;
  selectedOrders: string[];
  onToggleOrderSelection: (orderId: string) => void;
  onOrderDoubleClick?: (orderId: string) => void;
  activeTab: 'orders' | 'delivered' | 'canceled';
  className?: string;
}

const OrderGrid = memo<OrderGridProps>(({
  orders: ordersProp,
  repairs = [],
  selectedRepairId,
  onSelectRepair,
  selectedOrders,
  onToggleOrderSelection,
  onOrderDoubleClick,
  activeTab,
  className = '',
}) => {
  const { t } = useTranslation();
  const { orders: storeOrders, filter, isLoading } = useOrderStore();
  // Live table checks use the Tables tab while its module is available.
  // Settled checks always remain in completion history.
  const { hasTablesModule } = useAcquiredModules();
  const laneOptions = useMemo(
    () => ({ tablesModuleAvailable: hasTablesModule }),
    [hasTablesModule],
  );
  // Local kitchen handoff stage from this terminal's KDS: shown on the cards only.
  // Filters, lanes and status controls below keep using the canonical order.status.
  const localPreparation = useLocalPreparationSnapshot();
  const baseOrders = ordersProp ?? storeOrders ?? [];
  const shouldApplyFilters = !ordersProp;

  // Memoized filtered orders based on active tab - use direct orders instead of getFilteredOrders
  const filteredOrders = useMemo(() => {
    // Start with all orders
    let filtered = baseOrders;

    if (!shouldApplyFilters) {
      return filtered;
    }

    // Apply global filters first (status, orderType, searchTerm)
    if (filter.status !== 'all') {
      const statusFilter = filter.status.toLowerCase();
      filtered = filtered.filter(order => (
        statusFilter === 'cancelled' || statusFilter === 'canceled'
          ? isCancelledOrderStatus(order.status)
          : (order.status || '').toLowerCase() === statusFilter
      ));
    }

    if (filter.orderType !== 'all') {
      const typeFilter = filter.orderType.toLowerCase();
      filtered = filtered.filter(order => ((order.orderType || (order as any).order_type || '') as string).toLowerCase() === typeFilter);
    }

    if (filter.searchTerm) {
      const searchTerm = filter.searchTerm.toLowerCase();
      filtered = filtered.filter(order => {
        const orderNumber = (order.orderNumber || (order as any).order_number || '').toString().toLowerCase();
        const customerName = (order.customerName || (order as any).customer_name || '').toString().toLowerCase();
        const customerPhone = (order.customerPhone || (order as any).customer_phone || '').toString();
        return (
          orderNumber.includes(searchTerm) ||
          customerName.includes(searchTerm) ||
          customerPhone.includes(searchTerm)
        );
      });
    }

    // Then apply tab-based filtering
    if (activeTab === 'orders') {
      // Show pending, confirmed, preparing, and ready orders
      filtered = filtered.filter(order => shouldShowInStandardOrderLane(order as any, laneOptions));
    } else if (activeTab === 'delivered') {
      // Show delivered orders (include completed)
      filtered = filtered.filter(order => shouldShowInCompletedOrderLane(order as any));
    } else if (activeTab === 'canceled') {
      // Show cancelled orders
      filtered = filtered.filter(order => isCancelledOrderStatus(order.status));
    }

    return filtered;
  }, [baseOrders, filter, activeTab, shouldApplyFilters, laneOptions]); // Use orders directly, not getFilteredOrders

  // Memoized order cards with sequential indexing
  const orderCards = useMemo(() => 
    filteredOrders.map((order, index) => (
      // A new order (or the cards of a newly opened tab) fades in once; CSS only.
      <div key={order.id} data-order-id={order.id} className="pos-enter">
        <OrderCard
          order={order}
          orderIndex={index}
          isSelected={selectedOrders.includes(order.id)}
          onSelect={onToggleOrderSelection}
          onDoubleClick={onOrderDoubleClick}
          kitchenStage={selectActiveKitchenStage(localPreparation, order)}
        />
      </div>
    )),
    [filteredOrders, selectedOrders, onToggleOrderSelection, onOrderDoubleClick, localPreparation]
  );

  // Status writes briefly toggle the global loading flag. Retain the live
  // active list until the store confirms which rows actually moved.
  const emptyQueue = activeTab === 'orders' && !filter.searchTerm?.trim()
    && (!filter.status || filter.status === 'all')
    && (!filter.orderType || filter.orderType === 'all');
  // A refresh of an already empty lane must not unmount Pip before the
  // first incoming order can trigger its exit. Keep initial loading unchanged.
  const [wasEmpty, setWasEmpty] = useState(false);
  const empty = !filteredOrders.length && !repairs.length;
  const showPip = emptyQueue && empty && (!isLoading || wasEmpty);
  useLayoutEffect(() => { setWasEmpty(showPip); }, [showPip]);
  const loading = isLoading && !showPip && !repairs.length && (!filteredOrders.length || activeTab !== 'orders');

  return (
    <div className="order-grid-stage">
      {emptyQueue && (
        <EmptyOrdersPip show={showPip} title={t('dashboard.noActiveOrders', 'No active orders')} />
      )}
      <OrderLane
        active={activeTab === 'orders'}
        rows={loading ? [] : filteredOrders}
        hasRepairs={repairs.length > 0}
        orders={storeOrders ?? []}
        className={`flex h-full min-h-0 flex-col gap-2 overflow-y-auto pr-1 scrollbar-hide touch-scroll sm:gap-3 sm:pr-2 ${className}`}
      >
        {loading ? (
          <div className="flex flex-col gap-3">
            {Array.from({ length: 6 }, (_, index) => (
              <div key={index} className="animate-pulse">
                <SkeletonLoader
                  height="h-20"
                  className="rounded-full"
                />
              </div>
            ))}
          </div>
        ) : empty && !emptyQueue ? (
          <div data-orders-empty className="orders-empty" role="status">
            <h2>{t('dashboard.noOrders', 'No orders found')}</h2>
          </div>
        ) : <>
          {repairs.map(row => <RepairOrderCard key={`repair:${row.id}`} row={row}
            selected={row.id === selectedRepairId} onSelect={onSelectRepair} />)}
          {orderCards}
        </>}
      </OrderLane>
    </div>
  );
});

OrderGrid.displayName = 'OrderGrid';
export default OrderGrid;
