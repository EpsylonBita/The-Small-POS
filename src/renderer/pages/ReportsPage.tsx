import twintLogo from '../../../../shared/payments/assets/twint-logo.png';
import React, { lazy, Suspense, useEffect, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
  TrendingUp,
  ShoppingCart,
  CheckCircle,
  Download,
  FileText,
  RefreshCw,
  CreditCard,
  Package,
  type LucideIcon
} from 'lucide-react';
import { useTheme } from '../contexts/theme-context';
import { useShift } from '../contexts/shift-context';
import { useEndOfDayStatus } from '../hooks/useEndOfDayStatus';
import { DeferredModal } from '../components/ui/DeferredModal';
import { toast } from 'react-hot-toast';
import { formatCurrency } from '../utils/format';
import type {
  TopItemData,
  TodayStatistics,
  HourlySalesData,
  PaymentMethodBreakdown,
  OrderTypeBreakdown
} from '../types/reports';
import { exportArrayToCSV } from '../utils/reportExport';
import { getBridge } from '../../lib';
import { motion } from 'framer-motion';
import { CashHandIcon } from '../components/icons/PaymentMethodIcons';

const ZReportModal = lazy(() => import('../components/modals/ZReportModal'));
const loadCharts = () => import('../components/reports/ReportCharts');
const TopItemsChart = lazy(() => loadCharts().then(m => ({ default: m.TopItemsChart })));
const HourlySalesChart = lazy(() => loadCharts().then(m => ({ default: m.HourlySalesChart })));
const PaymentMethodChart = lazy(() => loadCharts().then(m => ({ default: m.PaymentMethodChart })));
const OrderTypeChart = lazy(() => loadCharts().then(m => ({ default: m.OrderTypeChart })));

function reportData<T>(result: unknown): T {
  if (!result || typeof result !== 'object' || ('success' in result && result.success === false)) {
    throw new Error('Report unavailable');
  }
  return ('data' in result ? result.data : result) as T;
}

type DailySummary = Pick<TodayStatistics, 'totalOrders' | 'totalSales' | 'avgOrderValue' | 'completionRate'>;

// Older bridge versions use avgOrderValue instead of averageOrderValue.
function dailyStatistics(reply: unknown): DailySummary {
  const stats = reportData<DailySummary & { averageOrderValue?: number; completedOrders?: number }>(reply);
  if (!Number.isFinite(stats.totalOrders) || !Number.isFinite(stats.totalSales)) {
    throw new Error('Invalid daily statistics');
  }
  return {
    ...stats,
    avgOrderValue: stats.avgOrderValue ?? stats.averageOrderValue,
    completionRate: stats.completionRate ?? (stats.completedOrders == null ? undefined
      : stats.totalOrders > 0 ? Math.round(100 * stats.completedOrders / stats.totalOrders) : 0),
  };
}

const ReportsPage: React.FC = () => {
  const { staff } = useShift();
  const scope = JSON.stringify([staff?.organizationId, staff?.branchId, staff?.terminalId]);
  return <BranchReports key={scope} branchId={staff?.branchId?.trim() || ''} />;
};

function BranchReports({ branchId }: { branchId: string }) {
  const [showZReport, setShowZReport] = useState(false);
  const { endOfDayStatus, isPendingLocalSubmit } = useEndOfDayStatus(branchId || null);
  const pendingReportDate = isPendingLocalSubmit
    ? endOfDayStatus.pendingReportDate || undefined
    : undefined;
  const defaultZReportDate = pendingReportDate || endOfDayStatus.activeReportDate || undefined;

  // The existing end-of-day clock re-renders this wrapper at midnight and
  // on resume. Retire yesterday's reads without remounting an active Z form.
  return (
    <>
      <DailyReports
        key={new Date().toDateString()}
        branchId={branchId}
        setShowZReport={setShowZReport}
      />
      {showZReport && (
        <DeferredModal isOpen={showZReport} onClose={() => setShowZReport(false)}>
          <ZReportModal
            isOpen={showZReport}
            onClose={() => setShowZReport(false)}
            branchId={branchId}
            date={defaultZReportDate}
            lockDate={!!pendingReportDate}
          />
        </DeferredModal>
      )}
    </>
  );
}

const DailyReports = React.memo(function DailyReports({ branchId, setShowZReport }: {
  branchId: string;
  setShowZReport: (open: boolean) => void;
}) {
  const { reports } = getBridge();
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const [revision, setRevision] = useState(0);
  const [todayStats, setTodayStats] = useState<DailySummary | null>(null);
  const [topItems, setTopItems] = useState<TopItemData[]>([]);
  const [hourlySales, setHourlySales] = useState<HourlySalesData[]>([]);
  const [paymentBreakdown, setPaymentBreakdown] = useState<PaymentMethodBreakdown | null>(null);
  const [orderTypeBreakdown, setOrderTypeBreakdown] = useState<OrderTypeBreakdown | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadingDetails, setLoadingDetails] = useState(true);
  const formatMoney = (amount: number) => formatCurrency(amount);
  const currency = useMemo(() => ({ format: (value: number) => formatCurrency(value) }) as Intl.NumberFormat, [t]);
  const isDark = resolvedTheme === 'dark';

  // Native commands share one SQLite connection. Show the summary as soon
  // as it arrives and keep detail reads serial. The till only reports the open day.
  useEffect(() => {
    if (!branchId) return;
    let disposed = false;
    const readDetails = async () => {
      try {
        const summary = dailyStatistics(await reports.getTodayStatistics({ branchId }));
        if (disposed) return;
        setTodayStats(summary);
      } catch {
        if (disposed) return;
        setTodayStats(null);
        toast.error(t('reports.errors.loadFailed'));
      }
      setLoading(false);

      // Older runtimes can lack an individual breakdown. A missing optional
      // result must neither suppress other charts nor be displayed as zero.
      const optional = async <T,>(read: () => Promise<unknown>, fallback: T): Promise<T> => {
        try {
          return reportData<T>(await read()) ?? fallback;
        } catch {
          return fallback;
        }
      };
      const items = await optional<TopItemData[]>(() => reports.getTopItems({ branchId, limit: 5 }), []);
      if (disposed) return;
      setTopItems(items);
      const hourly = await optional<HourlySalesData[]>(() => reports.getHourlySales({ branchId }), []);
      if (disposed) return;
      setHourlySales(hourly);
      const payments = await optional<PaymentMethodBreakdown | null>(() => reports.getPaymentMethodBreakdown({ branchId }), null);
      if (disposed) return;
      setPaymentBreakdown(payments?.cash && payments.card ? payments : null);
      const types = await optional<OrderTypeBreakdown | null>(() => reports.getOrderTypeBreakdown({ branchId }), null);
      if (disposed) return;
      setOrderTypeBreakdown(types?.delivery && types.instore ? types : null);
      setLoadingDetails(false);
    };
    void readDetails();
    return () => { disposed = true; };
  }, [branchId, reports, revision, t]);

  // Metric card component
  const MetricCard = ({
    icon: Icon,
    title,
    value,
    subtitle,
    color,
    delay
  }: {
    icon: LucideIcon | typeof CashHandIcon;
    title: string;
    value: string | number;
    subtitle: string;
    color: string;
    delay: number;
  }) => (
    <motion.div
      initial={{ opacity: 0, scale: 0.95 }}
      animate={{ opacity: 1, scale: 1 }}
      transition={{ duration: 0.4, delay }}
      data-page-part="panel"
      className={`p-6 rounded-2xl ${
        isDark ? 'bg-gray-800/50 backdrop-blur-md' : 'bg-white/80 backdrop-blur-md'
      } shadow-lg border ${isDark ? 'border-gray-700/50' : 'border-gray-200/50'}`}
    >
      <div className="flex items-center justify-between mb-4">
        <div className={`p-3 rounded-2xl ${color}`}>
          <Icon className={`w-6 h-6 ${color.includes('yellow') || color.includes('amber') ? 'text-black' : 'text-white'}`} />
        </div>
      </div>
      <h3 className={`text-sm font-medium mb-2 ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
        {title}
      </h3>
      <p className={`text-3xl font-bold mb-1 ${isDark ? 'text-white' : 'text-gray-900'}`}>
        {value}
      </p>
      <p className={`text-sm ${isDark ? 'text-gray-500' : 'text-gray-500'}`}>
        {subtitle}
      </p>
    </motion.div>
  );

  if (!branchId) return <p role="alert" className="p-6">{t('reports.errors.loadFailed')}</p>;

  if (loading) {
    return (
      <div data-page-part="canvas" className={`min-h-screen p-6 ${isDark ? 'bg-gray-900' : 'bg-[#fdfcf5]'}`}>
        <div className="max-w-7xl mx-auto">
          <div className="flex items-center justify-center h-96">
            <div className="text-center">
              <div className="animate-spin rounded-full h-12 w-12 border-b-2 border-yellow-400 mx-auto mb-4"></div>
              <p className={isDark ? 'text-gray-400' : 'text-gray-600'}>
                {t('common.messages.loadingData')}
              </p>
            </div>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div data-page-part="canvas" className={`h-screen overflow-y-auto scrollbar-hide p-6 ${isDark ? 'bg-gray-900 text-white' : 'bg-[#fdfcf5] text-gray-900'}`}>
      <div className="max-w-7xl mx-auto pb-8">
        {/* Header */}
        <motion.div
          initial={{ opacity: 0, y: -20 }}
          animate={{ opacity: 1, y: 0 }}
          transition={{ duration: 0.5 }}
          className="mb-8"
        >
          <h1 className={`text-4xl font-bold mb-2 ${isDark ? 'text-white' : 'text-gray-900'}`}>
            {t('reports.title')}
          </h1>
          <p className={`text-lg ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
            {t('reports.subtitle')}
          </p>
        </motion.div>

        {/* Period & Actions */}
        <motion.div
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          transition={{ duration: 0.5, delay: 0.1 }}
          className="mb-8 flex flex-wrap items-center justify-between gap-4"
        >
          <p
            data-page-part="inset"
            className={`px-6 py-3 rounded-xl border ${
              isDark
                ? 'bg-gray-800/50 border-gray-700 text-white backdrop-blur-md'
                : 'bg-white/80 border-gray-300 text-gray-900 backdrop-blur-md'
            } shadow-lg`}
          >
            {t('reports.period.sinceLastZ')}
          </p>

          <div className="flex flex-wrap gap-3">
            <button
              type="button" data-depth="off" data-page-part="control"
              aria-label={t('reports.actions.refresh')}
              disabled={loadingDetails}
              onClick={() => {
                setLoadingDetails(true);
                setRevision(value => value + 1);
              }}
              className="inline-flex h-12 w-12 items-center justify-center rounded-xl border border-current/20 disabled:opacity-50"
            >
              <RefreshCw aria-hidden="true" className={`h-5 w-5 ${loadingDetails ? 'motion-safe:animate-spin' : ''}`} />
            </button>
            <button
              disabled={!todayStats}
              onClick={() => {
                const data = [{
                  [t('reports.table.date')]: t('reports.period.sinceLastZ'),
                  [t('reports.table.orders')]: todayStats?.totalOrders ?? 0,
                  [t('reports.table.revenue')]: todayStats?.totalSales ?? 0,
                  [t('reports.table.avgOrder')]: todayStats?.avgOrderValue ?? 0
                }];
                exportArrayToCSV(data, 'sales-report.csv');
              }}
              data-depth="off" data-page-part="control"
              className={`px-6 py-3 rounded-xl border ${
                isDark
                  ? 'border-gray-700 bg-gray-800/50 text-gray-100 backdrop-blur-md'
                  : 'border-gray-300 bg-white/80 text-gray-800 backdrop-blur-md'
              } transition-transform duration-150 active:scale-[0.98] shadow-lg flex items-center gap-2 focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-yellow-400`}
            >
              <Download className="w-5 h-5" />
              {t('reports.actions.exportCSV')}
            </button>
            <button
              onClick={() => setShowZReport(true)}
              data-depth="off" data-page-part="primary"
              className={`px-6 py-3 rounded-xl transition-transform duration-150 active:scale-[0.98] shadow-lg flex items-center gap-2 font-semibold focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-yellow-400 ${
                isDark ? 'bg-yellow-400 text-black' : 'bg-black text-white'
              }`}
            >
              <FileText className="w-5 h-5" />
              {t('reports.actions.generateZReport')}
            </button>
          </div>
        </motion.div>

        {/* Key Metrics */}
        <div data-page-part="stats" className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-4 gap-6 mb-8">
          <MetricCard
            icon={ShoppingCart}
            title={t('reports.metrics.totalOrders')}
            value={todayStats?.totalOrders ?? '—'}
            subtitle={t('reports.trends.ordersChange')}
            color={isDark ? 'bg-yellow-400' : 'bg-black'}
            delay={0.1}
          />
          <MetricCard
            icon={CashHandIcon}
            title={t('reports.sales.totalSales')}
            value={todayStats?.totalSales == null ? '—' : formatMoney(todayStats.totalSales)}
            subtitle={t('reports.trends.revenueChange')}
            color="bg-linear-to-br from-green-500 to-green-600"
            delay={0.15}
          />
          <MetricCard
            icon={TrendingUp}
            title={t('reports.orders.avgOrderValue')}
            value={todayStats?.avgOrderValue == null ? '—' : formatMoney(todayStats.avgOrderValue)}
            subtitle={t('reports.trends.avgOrderChange')}
            color={isDark ? 'bg-zinc-700' : 'bg-zinc-800'}
            delay={0.2}
          />
          <MetricCard
            icon={CheckCircle}
            title={`${t('common.status.completed')} Rate`}
            value={todayStats?.completionRate == null ? '—' : `${todayStats.completionRate}%`}
            subtitle={t('reports.trends.completionRateChange')}
            color="bg-amber-400"
            delay={0.25}
          />
        </div>

        {/* Charts Section */}
        <div className="space-y-8">
          <Suspense fallback={<p role="status">{t('common.loading')}</p>}>
          {/* Two Column Charts */}
          <div className="grid grid-cols-1 lg:grid-cols-2 gap-8">
            {/* Top Items Chart */}
            {topItems.length > 0 && (
              <TopItemsChart data={topItems} isDark={isDark} currency={currency} />
            )}

            {/* Hourly Sales Chart */}
            {hourlySales.length > 0 && (
              <HourlySalesChart data={hourlySales} isDark={isDark} currency={currency} />
            )}
          </div>

          {/* Payment & Order Type Charts */}
          <div className="grid grid-cols-1 lg:grid-cols-2 gap-8">
            {/* Payment Method Breakdown */}
            {paymentBreakdown && (
              <PaymentMethodChart
                cashTotal={paymentBreakdown.cash.total}
                cardTotal={paymentBreakdown.card.total}
                twintTotal={paymentBreakdown.twint?.total}
                otherTotal={paymentBreakdown.other?.total}
                isDark={isDark}
                currency={currency}
              />
            )}

            {/* Order Type Breakdown */}
            {orderTypeBreakdown && (
              <OrderTypeChart
                deliveryTotal={orderTypeBreakdown.delivery.total}
                instoreTotal={orderTypeBreakdown.instore.total}
                isDark={isDark}
                currency={currency}
              />
            )}
          </div>

          </Suspense>
          {Boolean(paymentBreakdown?.twint?.count || paymentBreakdown?.twint?.total) && (
            <div data-payment-method="twint" data-page-part="panel" className={`p-6 rounded-xl border ${isDark ? 'bg-gray-800/50 border-gray-700/50 text-white' : 'bg-white/80 border-gray-200/50 text-gray-900'}`}>
              <img src={twintLogo} alt="TWINT" className="h-8 mb-4 rounded-sm" />
              <p className="text-3xl font-bold mb-2">{formatMoney(paymentBreakdown?.twint?.total ?? 0)}</p>
              <p className="text-sm">{paymentBreakdown?.twint?.count ?? 0} {t('reports.payments.transactions')}</p>
            </div>
          )}

          {/* Additional Metrics Cards */}
          <div className="grid grid-cols-1 md:grid-cols-3 gap-6">
            <motion.div
              initial={{ opacity: 0, y: 20 }}
              animate={{ opacity: 1, y: 0 }}
              transition={{ duration: 0.5, delay: 0.6 }}
              data-page-part="panel"
              className={`p-6 rounded-xl ${
                isDark ? 'bg-gray-800/50 backdrop-blur-md' : 'bg-white/80 backdrop-blur-md'
              } shadow-lg border ${isDark ? 'border-gray-700/50' : 'border-gray-200/50'}`}
            >
              <div className="flex items-center gap-3 mb-4">
                <div className="p-3 rounded-2xl bg-linear-to-br from-green-500 to-green-600">
                  <CreditCard className="w-6 h-6 text-white" />
                </div>
                <h3 className={`text-lg font-semibold ${isDark ? 'text-white' : 'text-gray-900'}`}>
                  {t('reports.payments.cashPayments')}
                </h3>
              </div>
              <p className={`text-3xl font-bold mb-2 ${isDark ? 'text-white' : 'text-gray-900'}`}>
                {paymentBreakdown ? formatMoney(paymentBreakdown.cash.total) : '—'}
              </p>
              <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                {paymentBreakdown?.cash.count ?? '—'} {t('reports.payments.transactions')}
              </p>
            </motion.div>

            <motion.div
              initial={{ opacity: 0, y: 20 }}
              animate={{ opacity: 1, y: 0 }}
              transition={{ duration: 0.5, delay: 0.65 }}
              data-page-part="panel"
              className={`p-6 rounded-xl ${
                isDark ? 'bg-gray-800/50 backdrop-blur-md' : 'bg-white/80 backdrop-blur-md'
              } shadow-lg border ${isDark ? 'border-gray-700/50' : 'border-gray-200/50'}`}
            >
              <div className="flex items-center gap-3 mb-4">
                <div className="p-3 rounded-2xl bg-zinc-800">
                  <CreditCard className="w-6 h-6 text-white" />
                </div>
                <h3 className={`text-lg font-semibold ${isDark ? 'text-white' : 'text-gray-900'}`}>
                  {t('reports.payments.cardPayments')}
                </h3>
              </div>
              <p className={`text-3xl font-bold mb-2 ${isDark ? 'text-white' : 'text-gray-900'}`}>
                {paymentBreakdown ? formatMoney(paymentBreakdown.card.total) : '—'}
              </p>
              <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                {paymentBreakdown?.card.count ?? '—'} {t('reports.payments.transactions')}
              </p>
            </motion.div>

            <motion.div
              initial={{ opacity: 0, y: 20 }}
              animate={{ opacity: 1, y: 0 }}
              transition={{ duration: 0.5, delay: 0.7 }}
              data-page-part="panel"
              className={`p-6 rounded-xl ${
                isDark ? 'bg-gray-800/50 backdrop-blur-md' : 'bg-white/80 backdrop-blur-md'
              } shadow-lg border ${isDark ? 'border-gray-700/50' : 'border-gray-200/50'}`}
            >
              <div className="flex items-center gap-3 mb-4">
                <div className="p-3 rounded-2xl bg-amber-400">
                  <Package className="w-6 h-6 text-black" />
                </div>
                <h3 className={`text-lg font-semibold ${isDark ? 'text-white' : 'text-gray-900'}`}>
                  {t('reports.deliveryOrders')}
                </h3>
              </div>
              <p className={`text-3xl font-bold mb-2 ${isDark ? 'text-white' : 'text-gray-900'}`}>
                {orderTypeBreakdown ? formatMoney(orderTypeBreakdown.delivery.total) : '—'}
              </p>
              <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                {orderTypeBreakdown?.delivery.count ?? '—'} {t('reports.payments.orders')}
              </p>
            </motion.div>
          </div>
        </div>

      </div>
    </div>
  );
});

export default ReportsPage;
