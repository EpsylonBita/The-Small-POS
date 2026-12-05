import React, { memo, useEffect } from 'react';
import { useTranslation } from 'react-i18next';
import { useTheme } from '../../contexts/theme-context';
import { useOrderStore } from '../../hooks/useOrderStore';
import { useSystemClock } from '../../hooks/useSystemClock';
import { useNavigationSafe } from '../../contexts/navigation-context';
import { OrderDashboard } from '../OrderDashboard';
import OrderFlow from '../OrderFlow';
import { OrderConflictBanner } from '../OrderConflictBanner';
import { DashboardCard } from '../DashboardCard';
import { formatTime } from '../../utils/format';
import { toLocalDateString } from '../../utils/date';
import { getBridge } from '../../../lib';
import { Boxes, Clock } from 'lucide-react';

/**
 * Product Business Category Dashboard
 * Optimized for: retail businesses
 *
 * Key features:
 * - Sales overview with metrics cards
 * - Quick product lookup
 * - Transaction summary
 */
interface ProductDashboardProps {
  className?: string;
}

export const ProductDashboard = memo<ProductDashboardProps>(({ className = '' }) => {
  const bridge = getBridge();
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const { initializeOrders, conflicts, orders, isLoading } = useOrderStore();
  const now = useSystemClock();
  const navigation = useNavigationSafe();
  const isDark = resolvedTheme === 'dark';
  const today = toLocalDateString(now);

  // Active orders (pending, preparing, ready)
  const activeOrders = orders.filter((o) =>
    ['pending', 'confirmed', 'preparing', 'ready'].includes(o.status)
  ).length;

  // Today's orders
  const todayOrders = orders.filter((order) => {
    const orderDate = toLocalDateString(order.createdAt || '');
    return orderDate === today;
  });

  const deliveredToday = todayOrders.filter((o) =>
    ['completed', 'delivered'].includes(o.status)
  ).length;

  const canceledToday = todayOrders.filter((o) => o.status === 'cancelled').length;

  useEffect(() => {
    initializeOrders();
  }, [initializeOrders]);

  // Handle conflict resolution
  const handleResolveConflict = async (conflictId: string, strategy: string) => {
    try {
      await bridge.orders.resolveConflict(conflictId, strategy);
    } catch (error) {
      console.error('Failed to resolve conflict:', error);
      throw error;
    }
  };

  // Handle card navigation using context (not hash-based)
  const handleNavigateToOrders = () => {
    navigation?.navigateTo('orders');
  };

  return (
    <div
      className={`p-4 md:p-6 space-y-4 md:space-y-6 ${className}`}
      data-testid="product-dashboard"
      data-business-category="product"
    >
      {/* Conflict Banner */}
      {conflicts.length > 0 && (
        <OrderConflictBanner
          conflicts={conflicts}
          onResolve={handleResolveConflict}
        />
      )}

      {/* Business Type Header */}
      <div className="flex items-center justify-between" role="banner">
        <div className="flex items-center gap-3">
          <Boxes className={`w-6 h-6 ${isDark ? 'text-yellow-300' : 'text-yellow-700'}`} />
          <h1 className={`text-xl md:text-2xl font-bold ${isDark ? 'text-white' : 'text-gray-900'}`}>
            {t('dashboard.retailDashboard', { defaultValue: 'Retail Dashboard' })}
          </h1>
          <span className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-500'}`}>
            <Clock className="w-4 h-4 inline mr-1" />
            {formatTime(now, { hour: '2-digit', minute: '2-digit' })}
          </span>
        </div>

        <OrderFlow forceRetailMode showRetailScan showFab={false} restoreDraftOnMount={false} />
      </div>

      {/* Metrics Cards Grid */}
      <div className="grid grid-cols-2 lg:grid-cols-3 gap-4">
        {/* Active Orders Card */}
        <DashboardCard
          icon="Package"
          title={t('dashboard.activeOrders', { defaultValue: 'Active Orders' })}
          value={activeOrders}
          color="blue"
          onClick={handleNavigateToOrders}
          isLoading={isLoading}
          subtitle={t('dashboard.pendingOrders', { defaultValue: 'Pending & In Progress' })}
        />

        {/* Delivered Card */}
        <DashboardCard
          icon="CheckCircle2"
          title={t('dashboard.deliveredToday', { defaultValue: 'Delivered Today' })}
          value={deliveredToday}
          color="green"
          isLoading={isLoading}
          subtitle={t('dashboard.ordersCompleted', { defaultValue: 'Orders Completed' })}
        />

        {/* Canceled Card */}
        <DashboardCard
          icon="XCircle"
          title={t('dashboard.canceledToday', { defaultValue: 'Canceled Today' })}
          value={canceledToday}
          color="red"
          isLoading={isLoading}
          subtitle={t('dashboard.ordersCanceled', { defaultValue: 'Orders Canceled' })}
        />
      </div>

      {/* Main Order/Transaction Dashboard */}
      <div className="space-y-2">
        <h2 className={`text-lg font-semibold ${isDark ? 'text-white' : 'text-gray-900'}`}>
          {t('dashboard.recentTransactions', { defaultValue: 'Recent Transactions' })}
        </h2>
        <OrderDashboard className="flex-1" />
      </div>
    </div>
  );
});

ProductDashboard.displayName = 'ProductDashboard';

export default ProductDashboard;
