import { onEvent, offEvent } from '../../lib';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { motion } from 'framer-motion';
import {
  Ticket,
  RefreshCw,
  Search,
  CheckCircle,
  XCircle,
  Percent,
  DollarSign,
  Calendar,
  Copy,
  Check,
  Plus,
  Edit3,
  Trash2,
  ScanLine,
} from 'lucide-react';
import { useTheme } from '../contexts/theme-context';
import { toast } from 'react-hot-toast';
import {
  posApiDelete,
  posApiGet,
  posApiPatch,
  posApiPost,
} from '../utils/api-helpers';
import { formatCurrency, formatDate } from '../utils/format';
import { getBridge, isBrowser } from '../../lib';
import { offlineSetCouponActive, offlineUpsertCoupon } from '../services/offline-mutations';
import { getOfflineActionState } from '../services/offline-page-capabilities';
import { ScanDevicePanel } from '../components/scanner/ScanDevicePanel';
import { renderModalPortal } from '../utils/render-modal-portal';
import { CentsMoneyInput } from '../components/ui/CentsMoneyInput';
import { KitDateField } from '../components/ui/KitDateField';

interface Coupon {
  id: string;
  code: string;
  name?: string | null;
  description?: string | null;
  discount_type: 'percentage' | 'fixed';
  discount_value: number;
  usage_limit?: number | null;
  usage_count: number;
  min_order_amount?: number | null;
  expires_at?: string | null;
  is_active: boolean;
  branch_id?: string | null;
}

interface CouponFormState {
  code: string;
  name: string;
  description: string;
  discount_type: 'percentage' | 'fixed';
  discount_value: string;
  usage_limit: string;
  min_order_amount: string;
  expires_at: string;
  is_active: boolean;
}

type IpcInvoke = (channel: string, ...args: any[]) => Promise<any>;

const EMPTY_FORM: CouponFormState = {
  code: '',
  name: '',
  description: '',
  discount_type: 'percentage',
  discount_value: '10',
  usage_limit: '',
  min_order_amount: '',
  expires_at: '',
  is_active: true,
};

function getIpcInvoke(): IpcInvoke | null {
  if (isBrowser()) return null;
  const bridge = getBridge();
  return bridge.invoke.bind(bridge);
}

function asNumber(value: unknown, fallback = 0): number {
  if (typeof value === 'number') return Number.isFinite(value) ? value : fallback;
  if (typeof value === 'string') {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : fallback;
  }
  return fallback;
}

function asNullableNumber(value: unknown): number | null {
  if (value === null || value === undefined || value === '') return null;
  const parsed = asNumber(value, Number.NaN);
  return Number.isFinite(parsed) ? parsed : null;
}

function normalizeCoupon(raw: unknown): Coupon {
  const source = (raw ?? {}) as Record<string, unknown>;
  return {
    id: String(source.id ?? ''),
    code: String(source.code ?? '').toUpperCase(),
    name: typeof source.name === 'string' ? source.name : null,
    description: typeof source.description === 'string' ? source.description : null,
    discount_type: source.discount_type === 'fixed' ? 'fixed' : 'percentage',
    discount_value: asNumber(source.discount_value, 0),
    usage_limit: asNullableNumber(source.usage_limit),
    usage_count: asNumber(source.usage_count, 0),
    min_order_amount: asNullableNumber(source.min_order_amount),
    expires_at: typeof source.expires_at === 'string' ? source.expires_at : null,
    is_active: source.is_active !== false,
    branch_id: typeof source.branch_id === 'string' ? source.branch_id : null,
  };
}

function toDateTimeLocalValue(iso?: string | null): string {
  if (!iso) return '';
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return '';
  const local = new Date(date.getTime() - date.getTimezoneOffset() * 60000);
  return local.toISOString().slice(0, 16);
}

function readApiError(result: any, fallback: string): string {
  return (
    result?.error ||
    result?.data?.error ||
    result?.data?.message ||
    fallback
  );
}

const CouponsPage: React.FC = () => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [processingId, setProcessingId] = useState<string | null>(null);
  const [coupons, setCoupons] = useState<Coupon[]>([]);
  const [searchTerm, setSearchTerm] = useState('');
  const [showActiveOnly, setShowActiveOnly] = useState(true);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [showModal, setShowModal] = useState(false);
  const [showScanPanel, setShowScanPanel] = useState(false);
  const [editingCoupon, setEditingCoupon] = useState<Coupon | null>(null);
  const [form, setForm] = useState<CouponFormState>(EMPTY_FORM);
  const [isOnline, setIsOnline] = useState(navigator.onLine);

  const isDark = resolvedTheme === 'dark';
  const formatMoney = (amount: number) => formatCurrency(amount);
  const saveAction = getOfflineActionState('coupons', 'save', isOnline);
  const toggleAction = getOfflineActionState('coupons', 'toggle', isOnline);
  const deleteAction = getOfflineActionState('coupons', 'delete', isOnline);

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

  const directoryGeneration = useRef(0);
  const fetchCoupons = useCallback(async () => {
    const generation = ++directoryGeneration.current;
    setLoading(true);
    try {
      const invoke = getIpcInvoke();
      if (invoke) {
        const result = await invoke('api:fetch-from-admin', '/api/pos/coupons');
        if (generation !== directoryGeneration.current) return;
        if (result?.success && !result?.data?.error) {
          const rows = Array.isArray(result?.data?.coupons) ? result.data.coupons : [];
          setCoupons(rows.map(normalizeCoupon));
          return;
        }
        throw new Error(readApiError(result, 'Failed to load coupons'));
      }

      const result = await posApiGet<{ coupons?: unknown[]; error?: string }>('pos/coupons');
      if (generation !== directoryGeneration.current) return;
      if (!result.success || result.data?.error) {
        throw new Error(result.error || result.data?.error || 'Failed to load coupons');
      }
      const rows = Array.isArray(result.data?.coupons) ? result.data.coupons : [];
      setCoupons(rows.map(normalizeCoupon));
    } catch (error) {
      console.error('Failed to fetch coupons:', error);
      toast.error(t('coupons.errors.loadFailed', 'Failed to load coupons'));
      setCoupons([]);
    } finally {
      setLoading(false);
    }
  }, [t]);

  useEffect(() => {
    fetchCoupons();
    const invalidate = (event: any) => {
      if (event?.reason !== 'group-change' && event?.table !== 'coupons') return;
      ++directoryGeneration.current;
      if (event?.reason === 'group-change') { setCoupons([]); setEditingCoupon(null); setShowModal(false); }
      void fetchCoupons();
    };
    onEvent('shared-data-invalidated', invalidate);
    return () => { ++directoryGeneration.current; offEvent('shared-data-invalidated', invalidate); };
  }, [fetchCoupons]);

  const copyCode = async (code: string, id: string) => {
    try {
      await navigator.clipboard.writeText(code);
      setCopiedId(id);
      toast.success(t('coupons.codeCopied', 'Code copied!'));
      setTimeout(() => setCopiedId(null), 2000);
    } catch (error) {
      toast.error(t('coupons.errors.copyFailed', 'Failed to copy code'));
    }
  };

  const isExpired = (expiresAt?: string | null) => {
    if (!expiresAt) return false;
    return new Date(expiresAt) < new Date();
  };

  const isUsedUp = (coupon: Coupon) => {
    if (!coupon.usage_limit) return false;
    return coupon.usage_count >= coupon.usage_limit;
  };

  const openCreateModal = () => {
    if (saveAction.disabled) {
      toast.error(saveAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }
    setEditingCoupon(null);
    setForm(EMPTY_FORM);
    setShowModal(true);
  };

  const openEditModal = (coupon: Coupon) => {
    if (saveAction.disabled) {
      toast.error(saveAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }
    setEditingCoupon(coupon);
    setForm({
      code: coupon.code,
      name: coupon.name || '',
      description: coupon.description || '',
      discount_type: coupon.discount_type,
      discount_value: String(coupon.discount_value ?? 0),
      usage_limit: coupon.usage_limit ? String(coupon.usage_limit) : '',
      min_order_amount: coupon.min_order_amount ? String(coupon.min_order_amount) : '',
      expires_at: toDateTimeLocalValue(coupon.expires_at),
      is_active: coupon.is_active,
    });
    setShowModal(true);
  };

  const closeModal = () => {
    if (saving) return;
    setShowModal(false);
    setEditingCoupon(null);
    setForm(EMPTY_FORM);
  };

  const handleSaveCoupon = async () => {
    if (saveAction.disabled) {
      toast.error(saveAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }

    const code = form.code.trim().toUpperCase();
    if (!code) {
      toast.error(t('coupons.errors.codeRequired', 'Coupon code is required'));
      return;
    }

    const discountValue = Number(form.discount_value);
    if (!Number.isFinite(discountValue) || discountValue < 0) {
      toast.error(t('coupons.errors.invalidDiscount', 'Discount value is invalid'));
      return;
    }
    if (form.discount_type === 'percentage' && discountValue > 100) {
      toast.error(t('coupons.errors.invalidPercentage', 'Percentage cannot be greater than 100'));
      return;
    }

    const usageLimit = form.usage_limit.trim() ? Number(form.usage_limit) : null;
    if (usageLimit !== null && (!Number.isInteger(usageLimit) || usageLimit < 1)) {
      toast.error(t('coupons.errors.invalidUsageLimit', 'Usage limit must be an integer greater than 0'));
      return;
    }

    const minOrderAmount = form.min_order_amount.trim() ? Number(form.min_order_amount) : 0;
    if (!Number.isFinite(minOrderAmount) || minOrderAmount < 0) {
      toast.error(t('coupons.errors.invalidMinOrder', 'Minimum order amount is invalid'));
      return;
    }

    let expiresAtIso: string | null = null;
    if (form.expires_at.trim()) {
      const parsed = new Date(form.expires_at);
      if (Number.isNaN(parsed.getTime())) {
        toast.error(t('coupons.errors.invalidExpiry', 'Expiration date is invalid'));
        return;
      }
      expiresAtIso = parsed.toISOString();
    }

    setSaving(true);
    try {
      const invoke = getIpcInvoke();
      if (editingCoupon) {
        const payload = {
          code,
          name: form.name.trim() || null,
          description: form.description.trim() || null,
          discount_type: form.discount_type,
          discount_value: discountValue,
          usage_limit: usageLimit,
          min_order_amount: minOrderAmount,
          expires_at: expiresAtIso,
          is_active: form.is_active,
        };

        if (invoke) {
          await offlineUpsertCoupon({
            id: editingCoupon.id,
            ...payload,
          });
        } else {
          const result = await posApiPatch<{ error?: string }>(`pos/coupons/${editingCoupon.id}`, payload);
          if (!result.success || result.data?.error) {
            throw new Error(result.error || result.data?.error || 'Failed to update coupon');
          }
        }
      } else {
        const payload = {
          code,
          name: form.name.trim() || undefined,
          description: form.description.trim() || undefined,
          discount_type: form.discount_type,
          discount_value: discountValue,
          usage_limit: usageLimit ?? undefined,
          min_order_amount: minOrderAmount,
          expires_at: expiresAtIso || undefined,
        };

        if (invoke) {
          await offlineUpsertCoupon(payload);
        } else {
          const result = await posApiPost<{ error?: string }>('pos/coupons', payload);
          if (!result.success || result.data?.error) {
            throw new Error(result.error || result.data?.error || 'Failed to create coupon');
          }
        }
      }

      toast.success(
        editingCoupon
          ? isOnline
            ? t('coupons.updated', 'Coupon updated')
            : t('common.savedLocallyQueued', 'Saved locally and queued')
          : isOnline
            ? t('coupons.created', 'Coupon created')
            : t('common.savedLocallyQueued', 'Saved locally and queued')
      );
      closeModal();
      await fetchCoupons();
    } catch (error) {
      console.error('Failed to save coupon:', error);
      toast.error(error instanceof Error ? error.message : t('coupons.errors.saveFailed', 'Failed to save coupon'));
    } finally {
      setSaving(false);
    }
  };

  const handleToggleActive = async (coupon: Coupon) => {
    if (toggleAction.disabled) {
      toast.error(toggleAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }

    setProcessingId(coupon.id);
    try {
      const invoke = getIpcInvoke();
      if (invoke) {
        await offlineSetCouponActive({
          couponId: coupon.id,
          isActive: !coupon.is_active,
        });
      } else {
        const result = await posApiPatch<{ error?: string }>(`pos/coupons/${coupon.id}`, {
          is_active: !coupon.is_active,
        });
        if (!result.success || result.data?.error) {
          throw new Error(result.error || result.data?.error || 'Failed to update coupon status');
        }
      }

      setCoupons((prev) =>
        prev.map((item) =>
          item.id === coupon.id
            ? { ...item, is_active: !coupon.is_active }
            : item
        )
      );
      toast.success(
        !coupon.is_active
          ? isOnline
            ? t('coupons.activated', 'Coupon activated')
            : t('common.savedLocallyQueued', 'Saved locally and queued')
          : isOnline
            ? t('coupons.deactivated', 'Coupon deactivated')
            : t('common.savedLocallyQueued', 'Saved locally and queued')
      );
    } catch (error) {
      console.error('Failed to update coupon status:', error);
      toast.error(error instanceof Error ? error.message : t('coupons.errors.updateFailed', 'Failed to update coupon'));
    } finally {
      setProcessingId(null);
    }
  };

  const handleDelete = async (coupon: Coupon) => {
    if (deleteAction.disabled) {
      toast.error(deleteAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }

    if (!window.confirm(t('coupons.confirmDelete', 'Delete this coupon? This cannot be undone.'))) {
      return;
    }

    setProcessingId(coupon.id);
    try {
      const invoke = getIpcInvoke();
      if (invoke) {
        const result = await invoke(
          'api:fetch-from-admin',
          `/api/pos/coupons/${coupon.id}`,
          { method: 'DELETE' }
        );
        if (!result?.success || result?.data?.error) {
          throw new Error(readApiError(result, 'Failed to delete coupon'));
        }
      } else {
        const result = await posApiDelete<{ error?: string }>(`pos/coupons/${coupon.id}`);
        if (!result.success || result.data?.error) {
          throw new Error(result.error || result.data?.error || 'Failed to delete coupon');
        }
      }

      setCoupons((prev) => prev.filter((item) => item.id !== coupon.id));
      toast.success(t('coupons.deleted', 'Coupon deleted'));
    } catch (error) {
      console.error('Failed to delete coupon:', error);
      toast.error(error instanceof Error ? error.message : t('coupons.errors.deleteFailed', 'Failed to delete coupon'));
    } finally {
      setProcessingId(null);
    }
  };

  const handleCouponScan = useCallback((code: string) => {
    const scannedCode = code.trim().toUpperCase();
    if (!scannedCode) return;

    setSearchTerm(scannedCode);
    const matchingCoupon = coupons.find(coupon => coupon.code.toUpperCase() === scannedCode);
    if (matchingCoupon) {
      toast.success(t('coupons.scan.found', { code: matchingCoupon.code, defaultValue: 'Coupon {{code}} found' }));
      return;
    }

    toast.error(t('coupons.scan.notFound', { code: scannedCode, defaultValue: 'No coupon found for {{code}}' }));
  }, [coupons, t]);

  const filteredCoupons = coupons.filter((coupon) => {
    const matchesSearch =
      !searchTerm ||
      coupon.code.toLowerCase().includes(searchTerm.toLowerCase()) ||
      (coupon.name || '').toLowerCase().includes(searchTerm.toLowerCase());
    const matchesActive =
      !showActiveOnly || (coupon.is_active && !isExpired(coupon.expires_at) && !isUsedUp(coupon));
    return matchesSearch && matchesActive;
  });

  const activeCoupons = coupons.filter((coupon) => coupon.is_active && !isExpired(coupon.expires_at) && !isUsedUp(coupon));

  if (loading && coupons.length === 0) {
    return (
      <div className="flex items-center justify-center h-full">
        <RefreshCw className={`w-8 h-8 animate-spin ${isDark ? 'text-zinc-300' : 'text-gray-700'}`} />
      </div>
    );
  }

  return (
    <div data-page-part="canvas" className={`h-full min-h-0 overflow-y-auto overflow-x-hidden scrollbar-hide p-4 md:p-5 ${isDark ? 'bg-black text-zinc-100' : 'bg-[#fdfcf5] text-gray-900'}`}>
      <div data-page-part="toolbar" className={`rounded-2xl border mb-5 px-4 py-4 ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
      <div className="flex flex-wrap items-center justify-between gap-3 mb-4">
        <div className="min-w-0">
          <h1 className="truncate text-3xl font-bold tracking-tight">
            {t('coupons.title', 'Coupons')}
          </h1>
          <p className={`mt-1 truncate text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
            {t('coupons.subtitle', 'Manage discount codes for this branch')}
          </p>
        </div>
        <div className="flex flex-wrap items-center justify-end gap-2">
          <button
            onClick={() => setShowScanPanel(true)}
            data-depth="off" data-page-part="control"
            className={`h-10 px-4 rounded-2xl text-sm font-semibold transition-transform duration-150 active:scale-[0.98] inline-flex items-center gap-2 ${
              isDark
                ? 'border border-(--pos-s-yellow) bg-(--pos-s-surface-2) text-yellow-800 dark:text-yellow-200 active:bg-(--pos-s-surface-2)'
                : 'border border-(--pos-s-yellow) bg-(--pos-s-surface-2) text-yellow-700 active:bg-(--pos-s-surface-2)'
            }`}
          >
            <ScanLine className="w-4 h-4" />
            {t('coupons.scan.button', 'Scan')}
          </button>
          <button
            onClick={openCreateModal}
            disabled={saveAction.disabled}
            data-depth="off" data-page-part="primary"
            className={`h-10 px-4 rounded-2xl text-sm font-semibold transition-transform duration-150 active:scale-[0.98] inline-flex items-center gap-2 ${
              isDark
                ? 'bg-yellow-400 text-black border border-(--pos-s-border) active:bg-yellow-300'
                : 'bg-black text-white border border-black active:bg-zinc-800'
            } disabled:opacity-50 disabled:cursor-not-allowed disabled:active:scale-100`}
          >
            <Plus className="w-4 h-4" />
            {t('coupons.create', 'New Coupon')}
          </button>
          <button
            onClick={() => setShowActiveOnly((prev) => !prev)}
            data-depth="off" data-page-part="choice"
            className={`h-10 px-4 rounded-2xl text-sm font-semibold transition-transform duration-150 active:scale-[0.98] ${
              showActiveOnly
                ? isDark
                  ? 'bg-zinc-100 text-black border border-zinc-200'
                  : 'bg-black text-white border border-black'
                : isDark ? 'bg-zinc-900 text-zinc-300 border border-zinc-700' : 'bg-white text-gray-700 border border-gray-300'
            }`}
          >
            {t('coupons.activeOnly', 'Active Only')}
          </button>
          <button
            type="button"
            onClick={() => void fetchCoupons()}
            disabled={loading}
            aria-label={t('common.refresh', 'Refresh')}
            data-depth="off" data-page-part="control"
            className={`h-12 w-12 rounded-2xl inline-flex items-center justify-center transition-transform duration-150 shadow-xs border border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-border) ${loading ? 'opacity-60 cursor-not-allowed' : 'active:scale-95'}`}
          >
            <RefreshCw className={`w-5 h-5 ${loading ? 'animate-spin' : ''}`} />
          </button>
        </div>
      </div>

      <div className="grid grid-cols-2 gap-3 mb-4">
        <motion.div
          initial={{ opacity: 0, y: 20 }}
          animate={{ opacity: 1, y: 0 }}
          data-page-part="panel"
          className={`p-4 rounded-2xl ${isDark ? 'bg-black border-zinc-800' : 'bg-white border-gray-200'} border`}
        >
          <div className="flex items-center gap-3">
            <div className={`flex h-10 w-10 items-center justify-center rounded-2xl ${isDark ? 'bg-zinc-800' : 'bg-gray-100'}`}>
              <CheckCircle className="w-5 h-5 text-green-500" />
            </div>
            <div>
              <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
                {t('coupons.activeCoupons', 'Active Coupons')}
              </p>
              <p className="text-xl font-bold">{activeCoupons.length}</p>
            </div>
          </div>
        </motion.div>
        <motion.div
          initial={{ opacity: 0, y: 20 }}
          animate={{ opacity: 1, y: 0 }}
          transition={{ delay: 0.1 }}
          data-page-part="panel"
          className={`p-4 rounded-2xl ${isDark ? 'bg-black border-zinc-800' : 'bg-white border-gray-200'} border`}
        >
          <div className="flex items-center gap-3">
            <div className={`flex h-10 w-10 items-center justify-center rounded-2xl ${isDark ? 'bg-zinc-800' : 'bg-gray-100'}`}>
              <Ticket className="w-5 h-5 text-yellow-500" />
            </div>
            <div>
              <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
                {t('coupons.totalCoupons', 'Total Coupons')}
              </p>
              <p className="text-xl font-bold">{coupons.length}</p>
            </div>
          </div>
        </motion.div>
      </div>
      </div>

      <div data-page-part="field" className={`flex items-center gap-2 px-4 h-12 rounded-2xl mb-4 border ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
        <Search className="w-4 h-4 text-gray-400" />
        <input
          type="text"
          value={searchTerm}
          onChange={(e) => setSearchTerm(e.target.value)}
          placeholder={t('coupons.search', 'Search coupons...')}
          className="flex-1 bg-transparent outline-hidden text-sm"
        />
      </div>

      {filteredCoupons.length === 0 ? (
        <div data-page-part="panel" className={`p-8 rounded-2xl text-center border ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
          <Ticket className="w-12 h-12 mx-auto mb-4 text-gray-400" />
          <h3 className="text-lg font-semibold mb-2">{t('coupons.noCoupons', 'No Coupons Found')}</h3>
          <p className={`text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
            {t('coupons.noCouponsDesc', 'Create your first coupon to start offering discounts.')}
          </p>
        </div>
      ) : (
        <div className="space-y-3">
          {filteredCoupons.map((coupon, idx) => {
            const expired = isExpired(coupon.expires_at);
            const usedUp = isUsedUp(coupon);
            const isValid = coupon.is_active && !expired && !usedUp;
            const busy = processingId === coupon.id;

            return (
              <motion.div
                key={coupon.id}
                initial={{ opacity: 0, y: 20 }}
                animate={{ opacity: 1, y: 0 }}
                transition={{ delay: idx * 0.04 }}
                data-page-part="panel"
                className={`rounded-2xl border p-4 ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'} ${!isValid ? 'opacity-70' : ''}`}
              >
                <div className="flex flex-col lg:flex-row lg:items-center lg:justify-between gap-4">
                  <div className="min-w-0">
                    <div className="flex items-center gap-2 flex-wrap">
                      <span className={`font-mono font-extrabold text-xl tracking-wide ${isDark ? 'text-zinc-100' : 'text-gray-900'}`}>{coupon.code}</span>
                      <button
                        onClick={() => copyCode(coupon.code, coupon.id)}
                        aria-label={t('common.copy', 'Copy')}
                        className={`p-1.5 rounded-2xl transition-transform duration-150 active:scale-95 ${isDark ? 'active:bg-zinc-800' : 'active:bg-gray-100'}`}
                      >
                        {copiedId === coupon.id ? (
                          <Check className={`w-4 h-4 ${isDark ? 'text-zinc-200' : 'text-green-500'}`} />
                        ) : (
                          <Copy className="w-4 h-4 text-gray-400" />
                        )}
                      </button>
                      {isValid ? (
                        <span className="text-xs font-semibold text-green-500 inline-flex items-center gap-1">
                          <CheckCircle className="w-3 h-3" />
                          {t('common.active', 'Active')}
                        </span>
                      ) : (
                        <span className="text-xs font-semibold text-red-700 dark:text-red-400 inline-flex items-center gap-1">
                          <XCircle className="w-3 h-3" />
                          {expired ? t('coupons.expired', 'Expired') : usedUp ? t('coupons.usedUp', 'Used Up') : t('common.inactive', 'Inactive')}
                        </span>
                      )}
                    </div>
                    {coupon.name && (
                      <p className={`text-sm mt-1 ${isDark ? 'text-zinc-300' : 'text-gray-700'}`}>
                        {coupon.name}
                      </p>
                    )}
                    {coupon.description && (
                      <p className={`text-sm mt-1 ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
                        {coupon.description}
                      </p>
                    )}
                  </div>

                  <div className={`grid grid-cols-2 sm:grid-cols-4 gap-2 text-sm ${isDark ? 'text-zinc-300' : 'text-gray-700'}`}>
                    <div data-page-part="inset" className={`rounded-2xl px-3 py-2 ${isDark ? 'bg-black border border-zinc-800' : 'bg-gray-50 border border-gray-200'}`}>
                      <div className="text-[11px] text-zinc-400">{t('coupons.discountValue', 'Discount')}</div>
                      <div className="font-semibold mt-0.5 flex items-center gap-1">
                        {coupon.discount_type === 'percentage' ? (
                          <Percent className={`w-3.5 h-3.5 ${isDark ? 'text-zinc-200' : 'text-gray-700'}`} />
                        ) : (
                          <DollarSign className={`w-3.5 h-3.5 ${isDark ? 'text-zinc-200' : 'text-gray-700'}`} />
                        )}
                        {coupon.discount_type === 'percentage'
                          ? `${coupon.discount_value}%`
                          : formatMoney(coupon.discount_value)}
                      </div>
                    </div>
                    <div data-page-part="inset" className={`rounded-2xl px-3 py-2 ${isDark ? 'bg-black border border-zinc-800' : 'bg-gray-50 border border-gray-200'}`}>
                      <div className="text-[11px] text-zinc-400">{t('coupons.minOrder', 'Min Order')}</div>
                      <div className="font-semibold mt-0.5">
                        {(coupon.min_order_amount ?? 0) > 0 ? formatMoney(coupon.min_order_amount || 0) : '-'}
                      </div>
                    </div>
                    <div data-page-part="inset" className={`rounded-2xl px-3 py-2 ${isDark ? 'bg-black border border-zinc-800' : 'bg-gray-50 border border-gray-200'}`}>
                      <div className="text-[11px] text-zinc-400">{t('coupons.usage', 'Usage')}</div>
                      <div className="font-semibold mt-0.5">
                        {coupon.usage_limit ? `${coupon.usage_count} / ${coupon.usage_limit}` : t('common.unlimited', 'Unlimited')}
                      </div>
                    </div>
                    <div data-page-part="inset" className={`rounded-2xl px-3 py-2 ${isDark ? 'bg-black border border-zinc-800' : 'bg-gray-50 border border-gray-200'}`}>
                      <div className="text-[11px] text-zinc-400">{t('coupons.expires', 'Expires')}</div>
                      <div className={`font-semibold mt-0.5 flex items-center gap-1 ${expired ? 'text-red-700 dark:text-red-400' : ''}`}>
                        <Calendar className="w-3 h-3" />
                        {coupon.expires_at ? formatDate(coupon.expires_at) : '-'}
                      </div>
                    </div>
                  </div>

                  <div className="flex items-center justify-end gap-2">
                    <button
                      onClick={() => openEditModal(coupon)}
                      disabled={busy || saveAction.disabled}
                      className={`h-9 px-3 rounded-2xl text-sm inline-flex items-center gap-1.5 transition-transform duration-150 active:scale-[0.98] disabled:opacity-50 disabled:active:scale-100 ${
                        isDark ? 'bg-zinc-900 border border-zinc-700 active:bg-zinc-800' : 'bg-white border border-gray-300 active:bg-gray-100'
                      }`}
                    >
                      <Edit3 className="w-4 h-4" />
                      {t('common.edit', 'Edit')}
                    </button>
                    <button
                      onClick={() => handleToggleActive(coupon)}
                      disabled={busy || toggleAction.disabled}
                      className={`h-9 px-3 rounded-2xl text-sm inline-flex items-center gap-1.5 transition-transform duration-150 active:scale-[0.98] disabled:opacity-50 disabled:active:scale-100 ${
                        coupon.is_active
                          ? 'bg-transparent text-amber-800 dark:text-amber-300 border border-(--pos-s-border)'
                          : isDark
                            ? 'bg-zinc-900 text-zinc-100 border border-zinc-700 active:bg-zinc-800'
                            : 'bg-white text-black border border-gray-300 active:bg-gray-100'
                      }`}
                    >
                      {coupon.is_active ? <XCircle className="w-4 h-4" /> : <CheckCircle className="w-4 h-4" />}
                      {coupon.is_active ? t('common.deactivate', 'Deactivate') : t('common.activate', 'Activate')}
                    </button>
                    <button
                      onClick={() => handleDelete(coupon)}
                      disabled={busy || deleteAction.disabled}
                      className={`h-9 px-3 rounded-2xl text-sm inline-flex items-center gap-1.5 transition-transform duration-150 active:scale-[0.98] disabled:opacity-50 disabled:active:scale-100 ${
                        isDark ? 'bg-zinc-900 border border-zinc-700 active:bg-zinc-800 text-red-400' : 'bg-white border border-gray-300 active:bg-gray-100 text-red-600'
                      }`}
                    >
                      <Trash2 className="w-4 h-4" />
                      {t('common.delete', 'Delete')}
                    </button>
                  </div>
                </div>
              </motion.div>
            );
          })}
        </div>
      )}

      {showModal && renderModalPortal(
        <div className="fixed inset-0 pos-glass-scrim z-1200 flex items-center justify-center p-4" onClick={closeModal}>
          <motion.div
            initial={{ opacity: 0, scale: 0.96 }}
            animate={{ opacity: 1, scale: 1 }}
            className={`pos-dialog-glass w-full max-w-lg rounded-2xl border ${isDark ? 'border-zinc-800 text-white' : 'border-gray-200 text-gray-900'}`}
            onClick={(e: React.MouseEvent) => e.stopPropagation()}
          >
            <div className={`p-5 border-b ${isDark ? 'border-zinc-800' : 'border-gray-200'}`}>
              <h3 className="text-lg font-semibold">
                {editingCoupon ? t('coupons.editCoupon', 'Edit Coupon') : t('coupons.createCoupon', 'Create Coupon')}
              </h3>
            </div>

            <div className="p-5 space-y-4">
              {saveAction.disabled && (
                <div className={`rounded-2xl border px-3 py-2 text-sm ${
                  isDark
                    ? 'bg-(--pos-s-surface-2) border-(--pos-s-border) text-amber-800 dark:text-amber-200'
                    : 'bg-(--pos-s-surface-2) border-(--pos-s-border) text-amber-900'
                }`}>
                  {saveAction.message}
                </div>
              )}
              <div className="grid grid-cols-2 gap-3">
                <label className="text-sm">
                  <span className="block mb-1">{t('coupons.code', 'Code')} *</span>
                  <input
                    value={form.code}
                    onChange={(e) => setForm((prev) => ({ ...prev, code: e.target.value.toUpperCase() }))}
                    disabled={saveAction.disabled}
                    className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                    placeholder="SAVE10"
                  />
                </label>
                <label className="text-sm">
                  <span className="block mb-1">{t('coupons.discountType', 'Discount Type')}</span>
                  <select
                    value={form.discount_type}
                    onChange={(e) => setForm((prev) => ({ ...prev, discount_type: e.target.value as 'percentage' | 'fixed' }))}
                    disabled={saveAction.disabled}
                    className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                  >
                    <option value="percentage">{t('coupons.percentage', 'Percentage')}</option>
                    <option value="fixed">{t('coupons.fixed', 'Fixed Amount')}</option>
                  </select>
                </label>
              </div>

              <div className="grid grid-cols-2 gap-3">
                <label className="text-sm">
                  <span className="block mb-1">{t('coupons.discountValue', 'Discount Value')} *</span>
                  {form.discount_type === 'fixed' ? (
                    <CentsMoneyInput
                      aria-label={t('coupons.discountValue', 'Discount Value')}
                      value={form.discount_value}
                      onValueChange={(value) => setForm((prev) => ({ ...prev, discount_value: value }))}
                      disabled={saveAction.disabled}
                      className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                    />
                  ) : (
                    <input
                      type="number"
                      step="0.01"
                      min="0"
                      value={form.discount_value}
                      onChange={(e) => setForm((prev) => ({ ...prev, discount_value: e.target.value }))}
                      disabled={saveAction.disabled}
                      className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                    />
                  )}
                </label>
                <label className="text-sm">
                  <span className="block mb-1">{t('coupons.minOrder', 'Min Order')}</span>
                  <CentsMoneyInput
                    aria-label={t('coupons.minOrder', 'Min Order')}
                    value={form.min_order_amount}
                    onValueChange={(value) => setForm((prev) => ({ ...prev, min_order_amount: value }))}
                    disabled={saveAction.disabled}
                    className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                    placeholder="0,00"
                  />
                </label>
              </div>

              <div className="grid grid-cols-2 gap-3">
                <label className="text-sm">
                  <span className="block mb-1">{t('coupons.usageLimit', 'Usage Limit')}</span>
                  <input
                    type="number"
                    min="1"
                    step="1"
                    value={form.usage_limit}
                    onChange={(e) => setForm((prev) => ({ ...prev, usage_limit: e.target.value }))}
                    disabled={saveAction.disabled}
                    className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                    placeholder={t('common.optional', 'Optional')}
                  />
                </label>
                <label className="text-sm">
                  <span className="block mb-1">{t('coupons.expires', 'Expires')}</span>
                  <KitDateField
                    type="datetime-local"
                    value={form.expires_at}
                    onChange={(e) => setForm((prev) => ({ ...prev, expires_at: e.target.value }))}
                    disabled={saveAction.disabled}
                    className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                  />
                </label>
              </div>

              <label className="text-sm">
                <span className="block mb-1">{t('common.name', 'Name')}</span>
                <input
                  value={form.name}
                  onChange={(e) => setForm((prev) => ({ ...prev, name: e.target.value }))}
                  disabled={saveAction.disabled}
                  className={`w-full px-3 py-2 rounded-2xl border ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                />
              </label>

              <label className="text-sm">
                <span className="block mb-1">{t('common.description', 'Description')}</span>
                <textarea
                  rows={3}
                  value={form.description}
                  onChange={(e) => setForm((prev) => ({ ...prev, description: e.target.value }))}
                  disabled={saveAction.disabled}
                  className={`w-full px-3 py-2 rounded-2xl border resize-none ${isDark ? 'bg-zinc-900 border-zinc-700' : 'bg-white border-gray-300'}`}
                />
              </label>

              {editingCoupon && (
                <label className="inline-flex items-center gap-2 text-sm">
                  <input
                    type="checkbox"
                    checked={form.is_active}
                    onChange={(e) => setForm((prev) => ({ ...prev, is_active: e.target.checked }))}
                    disabled={saveAction.disabled}
                  />
                  {t('common.active', 'Active')}
                </label>
              )}
            </div>

            <div className={`p-5 border-t flex justify-end gap-2 ${isDark ? 'border-zinc-800' : 'border-gray-200'}`}>
              <button
                onClick={closeModal}
                disabled={saving}
                className={`px-4 py-2 rounded-2xl transition-transform duration-150 active:scale-[0.98] ${isDark ? 'border border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-surface-2)' : 'border border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-surface-2)'} disabled:opacity-50 disabled:active:scale-100`}
              >
                {t('common.cancel', 'Cancel')}
              </button>
              <button
                onClick={handleSaveCoupon}
                disabled={saving || saveAction.disabled}
                className="pos-raised pos-raised--yellow px-4 py-2 rounded-2xl disabled:opacity-50 disabled:active:scale-100 inline-flex items-center gap-2 font-semibold bg-(--pos-s-yellow) active:bg-yellow-500 text-black transition-transform duration-150 active:scale-[0.98]"
              >
                {saving ? <RefreshCw className="w-4 h-4 animate-spin" /> : null}
                {editingCoupon ? t('common.save', 'Save') : t('common.create', 'Create')}
              </button>
            </div>
          </motion.div>
        </div>
      )}

      <ScanDevicePanel
        open={showScanPanel}
        title={t('coupons.scan.title', 'Scan coupon')}
        description={t('coupons.scan.description', 'Scan a coupon barcode or type the coupon code to find it instantly.')}
        manualPlaceholder={t('coupons.scan.placeholder', 'Coupon code or barcode')}
        onClose={() => setShowScanPanel(false)}
        onScan={handleCouponScan}
      />
    </div>
  );
};

export default CouponsPage;
