import React, { useEffect, useState, useCallback } from 'react';
import { useTranslation } from 'react-i18next';
import { motion } from 'framer-motion';
import {
  TrendingUp,
  TrendingDown,
  ShoppingCart,
  Users,
  Clock,
  RefreshCw,
  BarChart3,
  PieChart,
  Activity,
  MapPinned,
  Route,
  AlertTriangle,
} from 'lucide-react';
import { useTheme } from '../contexts/theme-context';
import { toast } from 'react-hot-toast';
import { formatCurrency } from '../utils/format';
import { posApiGet } from '../utils/api-helpers';
import { CashHandIcon } from '../components/icons/PaymentMethodIcons';

interface AnalyticsData {
  totalRevenue: number;
  totalOrders: number;
  averageOrderValue: number;
  totalCustomers: number;
  revenueChange: number;
  ordersChange: number;
  peakHour: string;
  topCategory: string;
  dailyRevenue: { date: string; revenue: number }[];
  categoryBreakdown: { category: string; revenue: number; percentage: number }[];
  hourlyDistribution: { hour: number; orders: number }[];
  deliveryValidations: number;
  deliverySuccessRate: number;
  outOfZoneAttempts: number;
  avgDeliveryTime: number;
  hotspotCount: number;
  topZones: Array<{
    zoneId: string;
    zoneName: string;
    totalOrders: number;
    totalRevenue: number;
    successRate: number;
    averageDeliveryTime: number;
  }>;
}

const AnalyticsPage: React.FC = () => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const [loading, setLoading] = useState(true);
  const [period, setPeriod] = useState<'today' | 'week' | 'month'>('today');
  const [analytics, setAnalytics] = useState<AnalyticsData | null>(null);

  const isDark = resolvedTheme === 'dark';
  const formatMoney = (amount: number) => formatCurrency(amount);

  const fetchAnalytics = useCallback(async () => {
    setLoading(true);
    try {
      const timeRange = period === 'today' ? 'today' : period === 'week' ? 'week' : 'month';
      const result = await posApiGet<{ success: boolean; analytics: AnalyticsData }>(
        `pos/analytics?time_range=${timeRange}`
      );

      if (!result.success || !result.data?.analytics) {
        throw new Error(result.error || 'Analytics API returned no data');
      }

      setAnalytics(result.data.analytics);
    } catch (error) {
      console.error('Failed to fetch analytics:', error);
      toast.error(t('analytics.errors.loadFailed', 'Failed to load analytics'));
    } finally {
      setLoading(false);
    }
  }, [period, t]);

  useEffect(() => {
    void fetchAnalytics();
  }, [fetchAnalytics]);

  const StatCard = ({ icon: Icon, label, value, change, color }: {
    icon: React.ElementType;
    label: string;
    value: string;
    change?: number;
    color: string;
  }) => (
    <motion.div
      initial={{ opacity: 0, y: 20 }}
      animate={{ opacity: 1, y: 0 }}
      data-page-part="panel"
      className={`p-4 rounded-2xl ${isDark ? 'bg-white/5' : 'bg-white/80'} backdrop-blur-sm border ${isDark ? 'border-white/10' : 'border-gray-200'} shadow-lg`}
    >
      <div className="flex items-center justify-between mb-2">
        <div className={`p-2 rounded-2xl ${color}`}>
          <Icon className="w-5 h-5 text-white" />
        </div>
        {change !== undefined && (
          <div className={`flex items-center text-sm ${change >= 0 ? 'text-(--pos-s-ok)' : 'text-(--pos-s-bad)'}`}>
            {change >= 0 ? <TrendingUp className="w-4 h-4 mr-1" /> : <TrendingDown className="w-4 h-4 mr-1" />}
            {Math.abs(change).toFixed(1)}%
          </div>
        )}
      </div>
      <p className="text-2xl font-bold">{value}</p>
      <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>{label}</p>
    </motion.div>
  );

  if (loading && !analytics) {
    return (
      <div className="flex items-center justify-center h-full">
        <RefreshCw className="w-8 h-8 animate-spin text-amber-500" />
      </div>
    );
  }

  const topZones = analytics?.topZones || [];
  const hourlyDistribution = analytics?.hourlyDistribution || [];
  const maxOrders = Math.max(...hourlyDistribution.map((entry) => entry.orders), 1);

  return (
    <div data-page-part="canvas" className={`h-full overflow-y-auto overflow-x-hidden scrollbar-hide p-4 ${isDark ? 'bg-black' : 'bg-[#fdfcf5]'}`}>
      <div data-page-part="header" className="flex items-center justify-between mb-6">
        <div className="min-w-0">
          <h1 className="truncate text-3xl font-bold tracking-tight">
            {t('analytics.title', 'Analytics')}
          </h1>
          <p className={`mt-1 truncate text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
            {t('analytics.subtitle', 'Business performance insights')}
          </p>
        </div>
        <div className="flex items-center gap-2">
          {(['today', 'week', 'month'] as const).map((p) => (
            <button
              key={p}
              onClick={() => setPeriod(p)}
              data-depth="off" data-page-part="choice"
              className={`px-3 py-1.5 rounded-2xl text-sm font-medium transition-transform active:scale-95 ${
                period === p
                  ? 'bg-yellow-400 text-black'
                  : isDark ? 'bg-zinc-900 text-gray-300 active:bg-zinc-800' : 'bg-white text-gray-700 active:bg-gray-100'
              }`}
            >
              {t(`analytics.period.${p}`, p.charAt(0).toUpperCase() + p.slice(1))}
            </button>
          ))}
          <button
            type="button"
            onClick={() => void fetchAnalytics()}
            disabled={loading}
            aria-label={t('common.refresh', 'Refresh')}
            data-depth="off" data-page-part="control"
            className={`h-12 w-12 rounded-xl inline-flex items-center justify-center transition-all border border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-border) ${loading ? 'opacity-60 cursor-not-allowed' : 'active:scale-95'}`}
          >
            <RefreshCw className={`w-5 h-5 ${loading ? 'animate-spin' : ''}`} />
          </button>
        </div>
      </div>

      <div data-page-part="stats" className="grid grid-cols-2 lg:grid-cols-4 gap-4 mb-6">
        <StatCard
          icon={CashHandIcon}
          label={t('analytics.totalRevenue', 'Total Revenue')}
          value={formatMoney(analytics?.totalRevenue || 0)}
          change={analytics?.revenueChange}
          color="bg-green-500"
        />
        <StatCard
          icon={ShoppingCart}
          label={t('analytics.totalOrders', 'Total Orders')}
          value={String(analytics?.totalOrders || 0)}
          change={analytics?.ordersChange}
          color="bg-amber-500"
        />
        <StatCard
          icon={Activity}
          label={t('analytics.avgOrder', 'Avg Order Value')}
          value={formatMoney(analytics?.averageOrderValue || 0)}
          color="bg-zinc-600"
        />
        <StatCard
          icon={Users}
          label={t('analytics.customers', 'Customers')}
          value={String(analytics?.totalCustomers || 0)}
          color="bg-orange-500"
        />
      </div>

      <div data-page-part="stats" className="grid grid-cols-2 lg:grid-cols-4 gap-4 mb-6">
        <StatCard
          icon={Route}
          label={t('analytics.deliveryValidations', 'Delivery Validations')}
          value={String(analytics?.deliveryValidations || 0)}
          color="bg-yellow-500"
        />
        <StatCard
          icon={MapPinned}
          label={t('analytics.successRate', 'Delivery Success Rate')}
          value={`${(analytics?.deliverySuccessRate || 0).toFixed(1)}%`}
          color="bg-emerald-500"
        />
        <StatCard
          icon={Clock}
          label={t('analytics.avgDeliveryTime', 'Avg Delivery Time')}
          value={`${analytics?.avgDeliveryTime || 0} min`}
          color="bg-amber-500"
        />
        <StatCard
          icon={AlertTriangle}
          label={t('analytics.hotspots', 'Hotspots / Out of Zone')}
          value={`${analytics?.hotspotCount || 0} / ${analytics?.outOfZoneAttempts || 0}`}
          color="bg-rose-500"
        />
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4 mb-6">
        <motion.div
          initial={{ opacity: 0, y: 20 }}
          animate={{ opacity: 1, y: 0 }}
          data-page-part="panel"
          className={`p-4 rounded-2xl ${isDark ? 'bg-white/5' : 'bg-white/80'} backdrop-blur-sm border ${isDark ? 'border-white/10' : 'border-gray-200'} shadow-lg`}
        >
          <div className="flex items-center gap-2 mb-4">
            <PieChart className="w-5 h-5 text-amber-500" />
            <h3 className="font-semibold">{t('analytics.categoryBreakdown', 'Sales by Category')}</h3>
          </div>
          <div className="space-y-3">
            {(analytics?.categoryBreakdown || []).slice(0, 6).map((cat, idx) => (
              <div key={`${cat.category}-${idx}`}>
                <div className="flex justify-between text-sm mb-1">
                  <span>{cat.category}</span>
                  <span className="font-medium">{formatMoney(cat.revenue)} ({cat.percentage}%)</span>
                </div>
                <div className={`h-2 rounded-full ${isDark ? 'bg-gray-700' : 'bg-gray-200'}`}>
                  <div
                    className="h-full rounded-full bg-linear-to-r from-yellow-300 to-yellow-400"
                    style={{ width: `${Math.min(cat.percentage, 100)}%` }}
                  />
                </div>
              </div>
            ))}
          </div>
        </motion.div>

        <motion.div
          initial={{ opacity: 0, y: 20 }}
          animate={{ opacity: 1, y: 0 }}
          data-page-part="panel"
          className={`p-4 rounded-2xl ${isDark ? 'bg-white/5' : 'bg-white/80'} backdrop-blur-sm border ${isDark ? 'border-white/10' : 'border-gray-200'} shadow-lg`}
        >
          <div className="flex items-center gap-2 mb-4">
            <Clock className="w-5 h-5 text-amber-500" />
            <h3 className="font-semibold">{t('analytics.hourlyOrders', 'Orders by Hour')}</h3>
          </div>
          <div className="flex items-end justify-between h-32 gap-1">
            {hourlyDistribution.map((entry) => {
              const height = (entry.orders / maxOrders) * 100;
              return (
                <div key={entry.hour} className="flex h-full flex-1 flex-col items-center justify-end pb-5 relative">
                  <div
                    className="w-full bg-linear-to-t from-yellow-300 to-yellow-400 rounded-t"
                    style={{ height: `${height}%`, minHeight: '4px' }}
                  />
                  <span className="absolute bottom-0 text-xs text-(--pos-s-muted)">
                    {entry.hour}
                  </span>
                </div>
              );
            })}
          </div>
        </motion.div>
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
        <motion.div
          initial={{ opacity: 0, y: 20 }}
          animate={{ opacity: 1, y: 0 }}
          data-page-part="panel"
          className={`p-4 rounded-2xl ${isDark ? 'bg-white/5' : 'bg-white/80'} backdrop-blur-sm border ${isDark ? 'border-white/10' : 'border-gray-200'} shadow-lg`}
        >
          <div className="grid grid-cols-2 gap-4">
            <div className="flex items-center gap-3">
              <div className="p-2 rounded-2xl bg-(--pos-s-surface-2)">
                <Clock className="w-5 h-5 text-amber-500" />
              </div>
              <div>
                <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                  {t('analytics.peakHour', 'Peak Hour')}
                </p>
                <p className="text-lg font-bold">{analytics?.peakHour || '-'}</p>
              </div>
            </div>
            <div className="flex items-center gap-3">
              <div className="p-2 rounded-2xl bg-(--pos-s-surface-2)">
                <BarChart3 className="w-5 h-5 text-yellow-500" />
              </div>
              <div>
                <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                  {t('analytics.topCategory', 'Top Category')}
                </p>
                <p className="text-lg font-bold">{analytics?.topCategory || '-'}</p>
              </div>
            </div>
          </div>
        </motion.div>

        <motion.div
          initial={{ opacity: 0, y: 20 }}
          animate={{ opacity: 1, y: 0 }}
          data-page-part="panel"
          className={`p-4 rounded-2xl ${isDark ? 'bg-white/5' : 'bg-white/80'} backdrop-blur-sm border ${isDark ? 'border-white/10' : 'border-gray-200'} shadow-lg`}
        >
          <div className="flex items-center gap-2 mb-4">
            <Route className="w-5 h-5 text-amber-500" />
            <h3 className="font-semibold">{t('analytics.topZones', 'Top Delivery Zones')}</h3>
          </div>
          {topZones.length === 0 ? (
            <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
              {t('analytics.noZoneData', 'No delivery zone analytics available for this period.')}
            </p>
          ) : (
            <div className="space-y-3">
              {topZones.map((zone) => (
                <div
                  key={zone.zoneId}
                  data-page-part="inset"
                  className={`rounded-2xl border px-3 py-3 ${isDark ? 'border-gray-700 bg-black/20' : 'border-gray-200 bg-gray-50'}`}
                >
                  <div className="flex items-center justify-between gap-3">
                    <div>
                      <p className="font-semibold">{zone.zoneName}</p>
                      <p className={`text-xs ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                        {zone.totalOrders} {t('analytics.orders', 'orders')} • {zone.averageDeliveryTime} min
                      </p>
                    </div>
                    <div className="text-right">
                      <p className="font-semibold">{formatMoney(zone.totalRevenue)}</p>
                      <p className={`text-xs ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                        {zone.successRate.toFixed(1)}% {t('analytics.successRate', 'success')}
                      </p>
                    </div>
                  </div>
                </div>
              ))}
            </div>
          )}
        </motion.div>
      </div>
    </div>
  );
};

export default AnalyticsPage;
