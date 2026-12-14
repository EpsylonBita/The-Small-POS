import React, { useEffect, useState, useCallback } from 'react';
import { useTranslation } from 'react-i18next';
import { motion } from 'framer-motion';
import {
  Award,
  RefreshCw,
  Search,
  Users,
  TrendingUp,
  Gift,
  Star,
  Mail,
  ScanLine
} from 'lucide-react';
import { useTheme } from '../contexts/theme-context';
import { toast } from 'react-hot-toast';
import { formatCurrency } from '../utils/format';
import { getBridge } from '../../lib';
import { ScanDevicePanel } from '../components/scanner/ScanDevicePanel';
import { useLoyaltyReader } from '../hooks/useLoyaltyReader';

interface LoyaltySettings {
  points_per_euro: number;
  redemption_rate: number;
  min_redemption_points: number;
  is_active: boolean;
}

interface CustomerLoyalty {
  id: string;
  customer_id?: string | null;
  user_profile_id?: string | null;
  points_balance: number;
  total_earned: number;
  total_redeemed: number;
  tier: string;
  customer_name?: string;
  customer_email?: string;
  customer_phone?: string;
  loyalty_card_uid?: string | null;
}

// Tier tokens that mean "no tier assigned" (backend emits these inconsistently). Separators are
// collapsed before matching so none / no_tier / no-tier / "no tier" all resolve to the same state.
const NO_TIER_TOKENS = new Set(['', 'none', 'notier', 'unassigned']);

const normalizeTier = (tier?: string | null): string => (tier ?? '').trim().toLowerCase();

const isNoTier = (normalizedTier: string): boolean =>
  NO_TIER_TOKENS.has(normalizedTier.replace(/[\s_-]+/g, ''));

// Humanize an unknown non-empty tier token (e.g. "vip_gold" -> "Vip Gold") so the UI never shows a
// raw lowercase database token.
const humanizeTier = (rawTier: string): string =>
  rawTier
    .trim()
    .replace(/[_-]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
    .split(' ')
    .map(word => (word ? word.charAt(0).toUpperCase() + word.slice(1).toLowerCase() : ''))
    .join(' ');

const LoyaltyPage: React.FC = () => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const bridge = getBridge();
  const [loading, setLoading] = useState(true);
  const [settings, setSettings] = useState<LoyaltySettings | null>(null);
  const [customers, setCustomers] = useState<CustomerLoyalty[]>([]);
  const [searchTerm, setSearchTerm] = useState('');
  const [selectedCustomer, setSelectedCustomer] = useState<CustomerLoyalty | null>(null);
  const [showScanPanel, setShowScanPanel] = useState(false);

  const isDark = resolvedTheme === 'dark';
  const formatMoney = (amount: number) => formatCurrency(amount);

  const fetchData = useCallback(async (force = false) => {
    setLoading(true);
    try {
      const [settingsRes, customersRes] = await Promise.all([
        bridge.loyalty.getSettings(),
        bridge.loyalty.getCustomers(),
      ]) as [any, any];

      setSettings(settingsRes?.settings || null);
      setCustomers(customersRes?.customers || []);

      Promise.all([
        bridge.loyalty.syncSettings().catch(() => null),
        bridge.loyalty.syncCustomers({ force }).catch(() => null),
      ]).then(async () => {
        try {
          const [freshSettings, freshCustomers] = await Promise.all([
            bridge.loyalty.getSettings(),
            bridge.loyalty.getCustomers(),
          ]) as [any, any];
          if (freshSettings?.settings) setSettings(freshSettings.settings);
          if (freshCustomers?.customers) setCustomers(freshCustomers.customers);
        } catch { /* ignore */ }
      });
    } catch (error) {
      console.error('Failed to fetch loyalty data:', error);
      toast.error(t('loyalty.errors.loadFailed', 'Failed to load loyalty data'));
    } finally {
      setLoading(false);
    }
  }, [bridge.loyalty, t]);

  useEffect(() => {
    void fetchData();
  }, [fetchData]);

  const getTierColor = (tier: string) => {
    const normalized = normalizeTier(tier);
    if (isNoTier(normalized)) {
      return isDark ? 'text-zinc-400 border-zinc-700' : 'text-gray-500 border-gray-300';
    }
    switch (normalized) {
      case 'platinum': return isDark ? 'text-amber-300 border-(--pos-s-yellow)' : 'text-amber-800 border-(--pos-s-yellow)';
      case 'gold': return isDark ? 'text-yellow-400 border-(--pos-s-border)' : 'text-yellow-800 border-(--pos-s-border)';
      case 'silver': return isDark ? 'text-zinc-300 border-zinc-400/40' : 'text-zinc-600 border-zinc-400/40';
      default: return isDark ? 'text-amber-500 border-(--pos-s-border)' : 'text-amber-800 border-(--pos-s-border)';
    }
  };

  const getTierIcon = (tier: string) => {
    const normalized = normalizeTier(tier);
    if (isNoTier(normalized)) return null;
    const stars = normalized === 'platinum' ? 4 : normalized === 'gold' ? 3 : normalized === 'silver' ? 2 : 1;
    return Array(stars).fill(0).map((_, i) => <Star key={i} className="w-3 h-3 fill-current" />);
  };

  // Resolve a backend tier value to a localized, display-safe label. Never renders the raw token:
  // no-tier -> neutral localized label, known tiers -> localized names, unknown -> humanized.
  const getTierLabel = (tier: string) => {
    const normalized = normalizeTier(tier);
    if (isNoTier(normalized)) return t('loyalty.tier.none', 'No tier');
    switch (normalized) {
      case 'bronze': return t('loyalty.tier.bronze', 'Bronze');
      case 'silver': return t('loyalty.tier.silver', 'Silver');
      case 'gold': return t('loyalty.tier.gold', 'Gold');
      case 'platinum': return t('loyalty.tier.platinum', 'Platinum');
      default: return humanizeTier(tier);
    }
  };

  const findCustomerByCode = useCallback((code: string) => {
    const needle = code.trim().toLowerCase();
    if (!needle) return null;

    return customers.find(customer => (
      customer.loyalty_card_uid?.toLowerCase() === needle ||
      customer.customer_phone?.replace(/\s+/g, '') === code.trim().replace(/\s+/g, '') ||
      customer.customer_id?.toLowerCase() === needle ||
      customer.user_profile_id?.toLowerCase() === needle ||
      customer.id.toLowerCase() === needle
    )) || null;
  }, [customers]);

  const focusScannedCustomer = useCallback((customer: CustomerLoyalty, scannedCode: string) => {
    setSelectedCustomer(customer);
    setSearchTerm(customer.customer_name || customer.customer_phone || scannedCode);
    toast.success(t('loyalty.scan.found', {
      name: customer.customer_name || t('loyalty.unknownCustomer', 'Unknown Customer'),
      defaultValue: 'Loyalty member found: {{name}}',
    }));
  }, [t]);

  const handleLoyaltyScan = useCallback(async (code: string) => {
    const scannedCode = code.trim();
    if (!scannedCode) return;

    const localMatch = findCustomerByCode(scannedCode);
    if (localMatch) {
      focusScannedCustomer(localMatch, scannedCode);
      return;
    }

    try {
      const result = await bridge.loyalty.lookupByCard(scannedCode) as any;
      const customer = result?.customer as CustomerLoyalty | null | undefined;
      if (result?.success && customer) {
        setCustomers(prev => prev.some(item => item.id === customer.id) ? prev : [customer, ...prev]);
        focusScannedCustomer(customer, scannedCode);
        return;
      }
    } catch (error) {
      console.warn('[LoyaltyPage] Loyalty card lookup failed:', error);
    }

    setSearchTerm(scannedCode);
    toast.error(t('loyalty.scan.notFound', { code: scannedCode, defaultValue: 'No loyalty member found for {{code}}' }));
  }, [bridge.loyalty, findCustomerByCode, focusScannedCustomer, t]);

  const { start: startLoyaltyReader, stop: stopLoyaltyReader } = useLoyaltyReader(false, (card) => {
    if (showScanPanel) {
      void handleLoyaltyScan(card.uid);
    }
  });

  useEffect(() => {
    if (!showScanPanel) return;

    void startLoyaltyReader();
    return () => {
      void stopLoyaltyReader();
    };
  }, [showScanPanel, startLoyaltyReader, stopLoyaltyReader]);

  const filteredCustomers = customers.filter(c =>
    !searchTerm ||
    c.customer_name?.toLowerCase().includes(searchTerm.toLowerCase()) ||
    c.customer_email?.toLowerCase().includes(searchTerm.toLowerCase()) ||
    c.customer_phone?.includes(searchTerm) ||
    c.loyalty_card_uid?.toLowerCase().includes(searchTerm.toLowerCase()) ||
    c.customer_id?.toLowerCase().includes(searchTerm.toLowerCase()) ||
    c.user_profile_id?.toLowerCase().includes(searchTerm.toLowerCase())
  );

  const stats = {
    totalMembers: customers.length,
    totalPoints: customers.reduce((sum, c) => sum + c.points_balance, 0),
    avgPoints: customers.length > 0 ? Math.round(customers.reduce((sum, c) => sum + c.points_balance, 0) / customers.length) : 0,
  };

  if (loading && customers.length === 0) {
    return (
      <div className="flex items-center justify-center h-full">
        <RefreshCw className={`w-8 h-8 animate-spin ${isDark ? 'text-zinc-300' : 'text-gray-700'}`} />
      </div>
    );
  }

  if (!loading && !settings?.is_active) {
    return (
      <div data-page-part="canvas" className={`h-full flex items-center justify-center p-5 ${isDark ? 'bg-black text-zinc-100' : 'bg-[#fdfcf5] text-gray-900'}`}>
        <div data-page-part="panel" className={`p-8 rounded-2xl text-center max-w-md border ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
          <Award className={`w-16 h-16 mx-auto mb-4 ${isDark ? 'text-zinc-500' : 'text-gray-400'}`} />
          <h2 className="text-xl font-bold mb-2">{t('loyalty.programInactive', 'Loyalty Program Inactive')}</h2>
          <p className={`text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
            {t('loyalty.programInactiveDesc', 'The loyalty program is currently disabled. Enable it from the admin dashboard.')}
          </p>
        </div>
      </div>
    );
  }

  return (
    <div data-page-part="canvas" className={`h-full min-h-0 overflow-y-auto overflow-x-hidden scrollbar-hide p-4 md:p-5 ${isDark ? 'bg-black text-zinc-100' : 'bg-[#fdfcf5] text-gray-900'}`}>
      {/* Header + Stats Card */}
      <div data-page-part="toolbar" className={`rounded-2xl border mb-5 px-4 py-4 ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
        <div className="flex flex-wrap items-center justify-between gap-3 mb-4">
          <div className="min-w-0">
            <h1 className="truncate text-3xl font-bold tracking-tight">
              {t('loyalty.title', 'Loyalty Program')}
            </h1>
            <p className={`mt-1 truncate text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
              {settings?.points_per_euro} {t('loyalty.pointsPerEuro', { defaultValue: 'point per {{amount}}', amount: formatCurrency(1) })} • {formatMoney(settings?.redemption_rate || 0.01)} {t('loyalty.perPoint', 'per point')}
            </p>
          </div>
          <div className="flex flex-wrap items-center justify-end gap-2">
            <button
              onClick={() => setShowScanPanel(true)}
              data-depth="off" data-page-part="control"
              className={`h-10 px-4 rounded-xl text-sm font-semibold transition-all duration-200 inline-flex items-center justify-center gap-2 bg-transparent active:scale-95 ${isDark ? 'border border-(--pos-s-yellow) text-(--pos-s-fg) active:bg-(--pos-s-surface-2)' : 'border border-yellow-400 text-gray-950 active:bg-(--pos-s-surface-2)'}`}
            >
              <ScanLine className="w-4 h-4" />
              {t('loyalty.scan.button', 'Scan')}
            </button>
            <button
              type="button"
              onClick={() => void fetchData(true)}
              disabled={loading}
              aria-label={t('common.refresh', 'Refresh')}
              data-depth="off" data-page-part="control"
              className={`h-12 w-12 rounded-xl inline-flex items-center justify-center transition-all border border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-border) ${loading ? 'opacity-60 cursor-not-allowed' : 'active:scale-95'}`}
            >
              <RefreshCw className={`w-5 h-5 ${loading ? 'animate-spin' : ''}`} />
            </button>
          </div>
        </div>

        {/* Stats */}
        <div className="grid grid-cols-1 md:grid-cols-3 gap-3">
          <motion.div
            initial={{ opacity: 0, y: 20 }}
            animate={{ opacity: 1, y: 0 }}
            data-page-part="panel"
            className={`p-4 rounded-xl border ${isDark ? 'bg-black border-zinc-800' : 'bg-white border-gray-200'}`}
          >
            <div className="flex items-center gap-3">
              <div className="shrink-0">
                <Users className="w-5 h-5 text-green-500" />
              </div>
              <div>
                <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-500'}`}>{t('loyalty.members', 'Members')}</p>
                <p className="text-xl font-bold">{stats.totalMembers}</p>
              </div>
            </div>
          </motion.div>
          <motion.div
            initial={{ opacity: 0, y: 20 }}
            animate={{ opacity: 1, y: 0 }}
            transition={{ delay: 0.1 }}
            data-page-part="panel"
            className={`p-4 rounded-xl border ${isDark ? 'bg-black border-zinc-800' : 'bg-white border-gray-200'}`}
          >
            <div className="flex items-center gap-3">
              <div className="shrink-0">
                <Award className="w-5 h-5 text-yellow-500" />
              </div>
              <div>
                <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-500'}`}>{t('loyalty.totalPoints', 'Total Points')}</p>
                <p className="text-xl font-bold">{stats.totalPoints.toLocaleString()}</p>
              </div>
            </div>
          </motion.div>
          <motion.div
            initial={{ opacity: 0, y: 20 }}
            animate={{ opacity: 1, y: 0 }}
            transition={{ delay: 0.2 }}
            data-page-part="panel"
            className={`p-4 rounded-xl border ${isDark ? 'bg-black border-zinc-800' : 'bg-white border-gray-200'}`}
          >
            <div className="flex items-center gap-3">
              <div className="shrink-0">
                <TrendingUp className="w-5 h-5 text-amber-500" />
              </div>
              <div>
                <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-500'}`}>{t('loyalty.avgPoints', 'Avg Points')}</p>
                <p className="text-xl font-bold">{stats.avgPoints}</p>
              </div>
            </div>
          </motion.div>
        </div>
      </div>

      {/* Search */}
      <div data-page-part="field" className={`flex items-center gap-2 px-3 py-2 rounded-xl mb-5 border ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
        <Search className={`w-4 h-4 ${isDark ? 'text-zinc-400' : 'text-gray-400'}`} />
        <input
          type="text"
          value={searchTerm}
          onChange={(e) => setSearchTerm(e.target.value)}
          placeholder={t('loyalty.searchCustomers', 'Search customers...')}
          className={`flex-1 bg-transparent outline-hidden text-sm ${isDark ? 'text-zinc-100 placeholder-zinc-500' : 'text-gray-900 placeholder-gray-400'}`}
        />
      </div>

      {/* Customers List */}
      {filteredCustomers.length === 0 ? (
        <div data-page-part="panel" className={`p-8 rounded-xl text-center border ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
          <Users className={`w-12 h-12 mx-auto mb-4 ${isDark ? 'text-zinc-600' : 'text-gray-400'}`} />
          <h3 className="text-lg font-semibold mb-2">{t('loyalty.noMembers', 'No Loyalty Members')}</h3>
          <p className={`text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
            {t('loyalty.noMembersDesc', 'Customers will appear here when they join the loyalty program.')}
          </p>
        </div>
      ) : (
        <div className="space-y-3">
          {filteredCustomers.map((customer, idx) => (
            <motion.div
              key={customer.id}
              role="button"
              tabIndex={0}
              aria-expanded={selectedCustomer?.id === customer.id}
              onKeyDown={(event) => {
                if (event.target === event.currentTarget && (event.key === 'Enter' || event.key === ' ')) {
                  event.preventDefault();
                  setSelectedCustomer(selectedCustomer?.id === customer.id ? null : customer);
                }
              }}
              initial={{ opacity: 0, y: 20 }}
              animate={{ opacity: 1, y: 0 }}
              transition={{ delay: idx * 0.05 }}
              onClick={() => setSelectedCustomer(selectedCustomer?.id === customer.id ? null : customer)}
              data-page-part="panel"
              className={`p-4 rounded-xl cursor-pointer transition-all border ${
                isDark ? 'bg-zinc-950 active:bg-zinc-900 border-zinc-800' : 'bg-white active:bg-gray-50 border-gray-200'
              } ${selectedCustomer?.id === customer.id ? 'ring-2 ring-(--pos-s-sel-bg)' : ''}`}
            >
              <div className="flex items-start justify-between mb-3">
                <div>
                  <p className="font-semibold">{customer.customer_name || t('loyalty.unknownCustomer', 'Unknown')}</p>
                  {customer.customer_email && (
                    <p className={`text-xs flex items-center gap-1 ${isDark ? 'text-zinc-400' : 'text-gray-500'}`}>
                      <Mail className="w-3 h-3" />
                      {customer.customer_email}
                    </p>
                  )}
                </div>
                <span className={`px-2 py-1 text-xs font-medium rounded-sm border bg-transparent flex items-center gap-1 ${getTierColor(customer.tier)}`}>
                  {getTierIcon(customer.tier)}
                  {getTierLabel(customer.tier)}
                </span>
              </div>

              <div className="grid grid-cols-3 gap-2 text-center">
                <div>
                  <p className={`text-lg font-bold ${isDark ? 'text-yellow-400' : 'text-yellow-800'}`}>{customer.points_balance}</p>
                  <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>{t('loyalty.balance', 'Balance')}</p>
                </div>
                <div>
                  <p className={`text-lg font-bold ${isDark ? 'text-green-400' : 'text-green-700'}`}>{customer.total_earned}</p>
                  <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>{t('loyalty.earned', 'Earned')}</p>
                </div>
                <div>
                  <p className={`text-lg font-bold ${isDark ? 'text-orange-400' : 'text-orange-800'}`}>{customer.total_redeemed}</p>
                  <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>{t('loyalty.redeemed', 'Redeemed')}</p>
                </div>
              </div>

              {customer.points_balance >= (settings?.min_redemption_points || 100) && (
                <div className={`mt-3 pt-3 border-t ${isDark ? 'border-zinc-800' : 'border-gray-200'}`}>
                  <div className="flex items-center justify-between text-sm">
                    <span className={`flex items-center gap-1 ${isDark ? 'text-green-400' : 'text-green-700'}`}>
                      <Gift className="w-4 h-4" />
                      {t('loyalty.canRedeem', 'Can redeem')}
                    </span>
                    <span className="font-medium">
                      {formatMoney(customer.points_balance * (settings?.redemption_rate || 0.01))}
                    </span>
                  </div>
                </div>
              )}
            </motion.div>
          ))}
        </div>
      )}

      <ScanDevicePanel
        open={showScanPanel}
        title={t('loyalty.scan.title', 'Scan loyalty member')}
        description={t('loyalty.scan.description', 'Scan a loyalty card barcode, NFC reader code, or type the member code manually.')}
        manualPlaceholder={t('loyalty.scan.placeholder', 'Card, phone, or member code')}
        onClose={() => setShowScanPanel(false)}
        onScan={handleLoyaltyScan}
        includeLoyaltyReader
      />
    </div>
  );
};

export default LoyaltyPage;
