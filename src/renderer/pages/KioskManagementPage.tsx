import { getStoreCurrency } from '../utils/store-currency';
/**
 * @fileoverview Kiosk Management Page for POS System
 *
 * Allows staff to manage and monitor kiosk self-service ordering:
 * - View kiosk orders that came in
 * - Enable/disable kiosk for the branch
 * - View QR codes
 * - Monitor kiosk status
 */

import React, { useState, useEffect, useCallback } from 'react';
import { motion } from 'framer-motion';
import { useTranslation } from 'react-i18next';
import { toast } from 'react-hot-toast';
import {
  Monitor,
  QrCode,
  RefreshCw,
  ExternalLink,
  ToggleLeft,
  ToggleRight,
  AlertCircle,
  ShoppingBag,
  Clock,
  CheckCircle,
  Wifi,
  WifiOff,
} from 'lucide-react';
import { useTheme } from '../contexts/theme-context';
import { useShift } from '../contexts/shift-context';
import { formatCurrency, formatTime } from '../utils/format';
import { formatCompactOrderNumberForDisplay } from '../utils/orderNumberUtils';
import { getBridge } from '../../lib';
import { openExternalUrl } from '../utils/external-url';
import { getOfflineActionState } from '../services/offline-page-capabilities';
import { pageMotionContainer, pageMotionItem } from '../components/ui/page-motion';

interface KioskOrder {
  id: string;
  order_number: string;
  status: string;
  total: number;
  items_count: number;
  created_at: string;
}

interface KioskStats {
  todayOrders: number;
  pendingOrders: number;
  completedOrders: number;
  totalRevenue: number;
}

const KioskManagementPage: React.FC = () => {
  const bridge = getBridge();
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const { staff } = useShift();
  const isDark = resolvedTheme === 'dark';
  const [isOnline, setIsOnline] = useState(navigator.onLine);

  const [isKioskEnabled, setIsKioskEnabled] = useState(false);
  const [isLoading, setIsLoading] = useState(true);
  const [isToggling, setIsToggling] = useState(false);
  const [recentOrders, setRecentOrders] = useState<KioskOrder[]>([]);
  const [stats, setStats] = useState<KioskStats>({
    todayOrders: 0,
    pendingOrders: 0,
    completedOrders: 0,
    totalRevenue: 0,
  });
  const [error, setError] = useState<string | null>(null);
  const toggleAction = getOfflineActionState('kiosk', 'toggle', isOnline);
  const openAction = getOfflineActionState('kiosk', 'open', isOnline);

  const branchId = staff?.branchId;

  useEffect(() => {
    const handleOnline = () => setIsOnline(true);
    const handleOffline = () => setIsOnline(false);

    window.addEventListener('online', handleOnline);
    window.addEventListener('offline', handleOffline);

    return () => {
      window.removeEventListener('online', handleOnline);
      window.removeEventListener('offline', handleOffline);
    };
  }, []);

  // Fetch kiosk status and orders using POS endpoints
  const fetchKioskData = useCallback(async () => {
    setIsLoading(true);
    setError(null);

    try {
      // Fetch kiosk status using POS endpoint
      // Note: fetchFromApi wraps responses in { success, data, status }
      const statusResult = await bridge.adminApi.fetchFromAdmin('/api/pos/kiosk/status');

      if (statusResult?.success && statusResult?.data?.success) {
        setIsKioskEnabled(statusResult.data.kiosk_enabled || false);
      } else if (statusResult?.data?.error || statusResult?.error) {
        throw new Error(statusResult?.data?.error || statusResult?.error);
      }

      // Fetch recent kiosk orders using POS endpoint
      const ordersResult = await bridge.adminApi.fetchFromAdmin('/api/pos/kiosk/orders?limit=10');

      if (ordersResult?.success && ordersResult?.data?.success) {
        setRecentOrders(ordersResult.data.data || []);

        // Use pre-calculated stats from API
        if (ordersResult.data.stats) {
          setStats({
            todayOrders: ordersResult.data.stats.today_count || 0,
            pendingOrders: ordersResult.data.stats.pending_count || 0,
            completedOrders: ordersResult.data.stats.completed_count || 0,
            totalRevenue: ordersResult.data.stats.total_revenue || 0,
          });
        }
      } else if (ordersResult?.data?.error || ordersResult?.error) {
        throw new Error(ordersResult?.data?.error || ordersResult?.error);
      }
    } catch (err) {
      console.error('Error fetching kiosk data:', err);
      setError(err instanceof Error ? err.message : 'Failed to load kiosk data');
    } finally {
      setIsLoading(false);
    }
  }, [bridge]);

  useEffect(() => {
    fetchKioskData();
  }, [fetchKioskData]);

  // Toggle kiosk enabled status using POS endpoint
  const handleToggleKiosk = async () => {
    if (toggleAction.disabled) {
      toast.error(toggleAction.message || 'This action requires an online connection.');
      return;
    }

    setIsToggling(true);
    try {
      const result = await bridge.adminApi.fetchFromAdmin(
        '/api/pos/kiosk/toggle',
        {
          method: 'PATCH',
          body: JSON.stringify({ enabled: !isKioskEnabled }),
        }
      );

      if (result?.success && result?.data?.success) {
        setIsKioskEnabled(result.data.kiosk_enabled);
      } else {
        throw new Error(result?.data?.error || result?.error || 'Failed to update kiosk status');
      }
    } catch (err) {
      console.error('Error toggling kiosk:', err);
      setError(err instanceof Error ? err.message : 'Failed to update kiosk status');
    } finally {
      setIsToggling(false);
    }
  };

  // Open kiosk in browser
  const handleOpenKiosk = async () => {
    if (openAction.disabled) {
      toast.error(openAction.message || 'This action requires an online connection.');
      return;
    }

    if (!branchId) return;
    // Use admin dashboard URL for kiosk page
    const baseUrl = process.env.NEXT_PUBLIC_APP_URL || 'https://admin.thesmall.app';
    const kioskUrl = `${baseUrl}/kiosk/${branchId}`;
    await openExternalUrl(kioskUrl);
  };

  if (isLoading) {
    return (
      <div className="flex items-center justify-center h-full">
        <div className="animate-spin rounded-full h-12 w-12 border-b-2 border-yellow-400" />
      </div>
    );
  }

  return (
    <motion.div
      initial="hidden"
      animate="show"
      variants={pageMotionContainer}
      data-page-part="canvas"
      className={`p-6 h-full overflow-auto scrollbar-hide ${isDark ? 'text-white' : 'text-gray-900'}`}
    >
      {/* Header */}
      <motion.div variants={pageMotionItem} className="flex items-center justify-between mb-6">
        <div className="min-w-0">
          <h1 className="truncate text-3xl font-bold tracking-tight">
            {t('modules.kiosk.title', { defaultValue: 'Kiosk Management' })}
          </h1>
          <p className={`mt-1 truncate text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
            {t('modules.kiosk.description', { defaultValue: 'Manage self-service kiosk ordering' })}
          </p>
        </div>

        <div className="flex items-center gap-3">
          <div className={`flex items-center gap-2 px-3 py-1.5 rounded-2xl ${
            isOnline
              ? isDark ? 'bg-(--pos-s-surface-2) text-green-800 dark:text-green-300' : 'bg-(--pos-s-surface-2) text-green-800 dark:text-green-300'
              : isDark ? 'bg-(--pos-s-surface-2) text-red-800 dark:text-red-300' : 'bg-(--pos-s-surface-2) text-red-800 dark:text-red-300'
          }`}>
            {isOnline ? <Wifi className="w-4 h-4" /> : <WifiOff className="w-4 h-4" />}
            <span className="text-xs font-medium">
              {isOnline ? t('common.online', { defaultValue: 'Online' }) : t('common.offline', { defaultValue: 'Offline' })}
            </span>
          </div>
          <button
            type="button"
            onClick={() => void fetchKioskData()}
            disabled={isLoading}
            data-depth="off" data-page-part="control"
            className={`h-12 w-12 rounded-2xl inline-flex items-center justify-center transition-transform duration-150 shadow-xs border border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-border) ${isLoading ? 'opacity-60 cursor-not-allowed' : 'active:scale-95'}`}
            aria-label={t('common.refresh', { defaultValue: 'Refresh' })}
          >
            <RefreshCw className="w-5 h-5" />
          </button>
        </div>
      </motion.div>

      {error && (
        <motion.div variants={pageMotionItem} className={`mb-6 p-4 rounded-2xl flex items-center gap-3 ${
          isDark ? 'bg-(--pos-s-bad-bg) border border-(--pos-s-bad)' : 'bg-(--pos-s-bad-bg) border border-(--pos-s-bad)'
        }`}>
          <AlertCircle className="w-5 h-5 text-(--pos-s-bad)" />
          <p className={isDark ? 'text-red-400' : 'text-red-700'}>{error}</p>
        </motion.div>
      )}

      {/* Kiosk Status Card */}
      <motion.div variants={pageMotionItem} data-page-part="panel" className={`mb-6 p-6 rounded-2xl ${
        isDark ? 'bg-gray-800 border border-gray-700' : 'bg-white border border-gray-200 shadow-xs'
      }`}>
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-4">
            <div className={`flex h-14 w-14 items-center justify-center rounded-2xl ${
              isKioskEnabled
                ? isDark ? 'bg-(--pos-s-surface-2)' : 'bg-(--pos-s-surface-2)'
                : isDark ? 'bg-gray-700' : 'bg-gray-100'
            }`}>
              <Monitor className={`w-8 h-8 ${
                isKioskEnabled
                  ? isDark ? 'text-green-400' : 'text-green-700'
                  : isDark ? 'text-gray-400' : 'text-gray-600'
              }`} />
            </div>
            <div>
              <h2 className="text-lg font-semibold">
                {t('modules.kiosk.status', { defaultValue: 'Kiosk Status' })}
              </h2>
              <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                {isKioskEnabled
                  ? t('modules.kiosk.enabled', { defaultValue: 'Kiosk ordering is enabled' })
                  : t('modules.kiosk.disabled', { defaultValue: 'Kiosk ordering is disabled' })
                }
              </p>
            </div>
          </div>

          <div className="flex items-center gap-4">
            {isKioskEnabled && (
              <button
                onClick={handleOpenKiosk}
                disabled={openAction.disabled || !branchId}
                data-depth="off" data-page-part="control"
                className={`inline-flex items-center gap-2 px-4 py-2 rounded-2xl font-semibold transition-transform duration-150 active:scale-[0.98] ${
                  isDark
                    ? 'border border-(--pos-s-yellow) bg-(--pos-s-surface-2) text-yellow-800 dark:text-yellow-200 active:bg-(--pos-s-surface-2)'
                    : 'border border-(--pos-s-yellow) bg-(--pos-s-surface-2) text-yellow-700 active:bg-(--pos-s-surface-2)'
                } disabled:opacity-50 disabled:cursor-not-allowed disabled:active:scale-100`}
              >
                <ExternalLink className="w-4 h-4" />
                {t('modules.kiosk.openKiosk', { defaultValue: 'Open Kiosk' })}
              </button>
            )}

            <button
              onClick={handleToggleKiosk}
              disabled={isToggling || toggleAction.disabled}
              className={`p-2 rounded-2xl transition-transform duration-150 active:scale-95 ${
                isDark ? 'active:bg-gray-700' : 'active:bg-gray-100'
              } disabled:opacity-50 disabled:active:scale-100`}
              aria-label={isKioskEnabled ? 'Disable kiosk' : 'Enable kiosk'}
            >
              {isToggling ? (
                <RefreshCw className="w-8 h-8 animate-spin text-gray-400" />
              ) : isKioskEnabled ? (
                <ToggleRight className="w-8 h-8 text-green-500" />
              ) : (
                <ToggleLeft className="w-8 h-8 text-gray-400" />
              )}
            </button>
          </div>
        </div>
      </motion.div>

      {/* Stats Grid */}
      <motion.div variants={pageMotionContainer} className="grid grid-cols-2 md:grid-cols-4 gap-4 mb-6">
        <StatCard
          icon={<ShoppingBag className="w-5 h-5" />}
          label={t('modules.kiosk.todayOrders', { defaultValue: "Today's Orders" })}
          value={stats.todayOrders}
          color="yellow"
          isDark={isDark}
        />
        <StatCard
          icon={<Clock className="w-5 h-5" />}
          label={t('modules.kiosk.pending', { defaultValue: 'Pending' })}
          value={stats.pendingOrders}
          color="amber"
          isDark={isDark}
        />
        <StatCard
          icon={<CheckCircle className="w-5 h-5" />}
          label={t('modules.kiosk.completed', { defaultValue: 'Completed' })}
          value={stats.completedOrders}
          color="green"
          isDark={isDark}
        />
        <StatCard
          icon={<span className="text-lg font-bold">{getStoreCurrency() ?? '—'}</span>}
          label={t('modules.kiosk.revenue', { defaultValue: 'Revenue' })}
          value={formatCurrency(stats.totalRevenue)}
          color="green"
          isDark={isDark}
        />
      </motion.div>

      {/* QR Code Info */}
      <motion.div variants={pageMotionItem} data-page-part="panel" className={`mb-6 p-6 rounded-2xl ${
        isDark ? 'bg-gray-800 border border-gray-700' : 'bg-white border border-gray-200 shadow-xs'
      }`}>
        <div className="flex items-center gap-4 mb-4">
          <div className={`flex h-11 w-11 items-center justify-center rounded-2xl ${isDark ? 'bg-(--pos-s-surface-2)' : 'bg-(--pos-s-surface-2)'}`}>
            <QrCode className={`w-6 h-6 ${isDark ? 'text-yellow-300' : 'text-yellow-600'}`} />
          </div>
          <div>
            <h2 className="text-lg font-semibold">
              {t('modules.kiosk.qrCodes', { defaultValue: 'QR Codes' })}
            </h2>
            <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
              {t('modules.kiosk.qrCodesDescription', { defaultValue: 'Manage QR codes in the admin dashboard' })}
            </p>
          </div>
        </div>
        <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
          {t('modules.kiosk.qrCodesInfo', {
            defaultValue: 'Create and manage QR codes for kiosk ordering in the admin dashboard. Customers scan QR codes to place orders directly from their phones.'
          })}
        </p>
      </motion.div>

      {/* Recent Kiosk Orders */}
      <motion.div variants={pageMotionItem} data-page-part="panel" className={`rounded-2xl ${
        isDark ? 'bg-gray-800 border border-gray-700' : 'bg-white border border-gray-200 shadow-xs'
      }`}>
        <div className="px-6 py-4 border-b border-gray-200 dark:border-gray-700">
          <h2 className="font-semibold">
            {t('modules.kiosk.recentOrders', { defaultValue: 'Recent Kiosk Orders' })}
          </h2>
        </div>

        {recentOrders.length === 0 ? (
          <div className="p-8 text-center">
            <ShoppingBag className={`w-12 h-12 mx-auto mb-3 ${isDark ? 'text-gray-600' : 'text-gray-300'}`} />
            <p className={isDark ? 'text-gray-400' : 'text-gray-600'}>
              {t('modules.kiosk.noOrders', { defaultValue: 'No kiosk orders yet' })}
            </p>
          </div>
        ) : (
          <motion.div variants={pageMotionContainer} className="divide-y divide-gray-200 dark:divide-gray-700">
            {recentOrders.map((order) => (
              <motion.div
                key={order.id}
                variants={pageMotionItem}
                className={`px-6 py-4 flex items-center justify-between transition-colors ${
                  isDark ? 'active:bg-gray-700/50' : 'active:bg-gray-50'
                }`}
              >
                <div className="flex items-center gap-4">
                  <div className={`w-10 h-10 rounded-2xl flex items-center justify-center ${
                    isDark ? 'bg-gray-700' : 'bg-gray-100'
                  }`}>
                    <span className="font-mono text-sm font-bold">
                      {/* A kiosk number encodes the branch and business period,
                          so a blind slice(-3) of the raw string was meaningless.
                          Compact it first, then take its trailing sequence. */}
                      #{formatCompactOrderNumberForDisplay(order.order_number || '').split('#').pop()?.slice(-4) || '---'}
                    </span>
                  </div>
                  <div>
                    <p className="font-medium">
                      {t('modules.kiosk.orderNumber', { defaultValue: 'Order' })}{' '}
                      {formatCompactOrderNumberForDisplay(order.order_number || '') || `#${order.order_number}`}
                    </p>
                    <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                      {t('orders.itemsCount', { count: order.items_count ?? 0 })} • {formatTime(order.created_at)}
                    </p>
                  </div>
                </div>
                <div className="flex items-center gap-4">
                  <span className={`px-2 py-1 rounded-2xl text-xs font-medium ${
                    order.status === 'completed' || order.status === 'delivered'
                      ? isDark ? 'bg-(--pos-s-surface-2) text-green-800 dark:text-green-300' : 'bg-(--pos-s-surface-2) text-green-700'
                      : order.status === 'pending'
                      ? isDark ? 'bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-300' : 'bg-(--pos-s-surface-2) text-amber-700'
                      : isDark ? 'bg-zinc-800 text-zinc-300' : 'bg-zinc-100 text-zinc-700'
                  }`}>
                    {order.status}
                  </span>
                  <span className="font-semibold">{formatCurrency(order.total)}</span>
                </div>
              </motion.div>
            ))}
          </motion.div>
        )}
      </motion.div>
    </motion.div>
  );
};

// Stat Card Component
interface StatCardProps {
  icon: React.ReactNode;
  label: string;
  value: string | number;
  color: 'yellow' | 'green' | 'amber';
  isDark: boolean;
}

function StatCard({ icon, label, value, color, isDark }: StatCardProps) {
  const colorClasses = {
    yellow: isDark ? 'bg-(--pos-s-surface-2) text-yellow-800 dark:text-yellow-200' : 'bg-(--pos-s-surface-2) text-yellow-700',
    green: isDark ? 'bg-(--pos-s-surface-2) text-green-800 dark:text-green-300' : 'bg-(--pos-s-surface-2) text-green-800 dark:text-green-300',
    amber: isDark ? 'bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-300' : 'bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-300',
  };

  return (
    <motion.div variants={pageMotionItem} data-page-part="panel" className={`p-4 rounded-2xl ${
      isDark ? 'bg-gray-800 border border-gray-700' : 'bg-white border border-gray-200 shadow-xs'
    }`}>
      <div className={`inline-flex h-10 w-10 items-center justify-center rounded-2xl ${colorClasses[color]} mb-3`}>
        {icon}
      </div>
      <div className="text-2xl font-bold">{value}</div>
      <div className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>{label}</div>
    </motion.div>
  );
}

export default KioskManagementPage;
