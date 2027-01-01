import twintLogo from '../../../../../shared/payments/assets/twint-logo.png';
import { zReportDriverCheckout } from '../../../../../shared/reports/z-report-document';
import React, { lazy, Suspense, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { AnimatePresence, motion, useIsPresent, useReducedMotion, type HTMLMotionProps } from 'framer-motion';
import '../OrderTabsBar.css';
import './operations-glass.css';
import './z-report-ledger.css';
import { ZOrderActivityChart } from './z-report/ZOrderActivityChart';
import { translateRoleName } from '../../utils/role-labels';
import { CashierRecovery, useCashierOperationsLocked } from '../../contexts/cashier-gate-context';
import { useShift } from '../../contexts/shift-context';
import { actingStaffId } from '../../contexts/shift-actor';
import { useFeatures } from '../../hooks/useFeatures';
import type {
  ZReportData,
  ZReportDayOrder,
  ZReportFiscalQueue,
  ZReportGiftCloseBlocker,
  ZReportPhoneShiftHandover,
} from '../../types/reports';
import { getSyncQueueBridge } from '../../services/SyncQueueBridge';
import { TillClockNotice } from '../notices/TillClockNotice';
import ZReportExportDialog, { type ZReportExportKind } from './ZReportExportDialog';
import { CardsIcon, CashHandIcon } from '../icons/PaymentMethodIcons';
import { formatCurrency, formatDate, formatTime } from '../../utils/format';
import { parseLocalDateString, toLocalDateString } from '../../utils/date';
import { driverCheckoutRows } from '../../utils/driverCheckoutRows';
import { clearBusinessDayStorage } from '../../utils/session-utils';
import {
  GIFT_CLOSE_LABELS,
  classifyGiftCloseFinalizationError,
  giftCloseRecoveryKey,
  giftCloseStaffLabel,
  normalizeZReportData,
  resolvePersistedZReportId,
  resolveShiftActivityCount,
  resolveShiftEarnedTotal,
  resolveShiftWindow,
  resolveZReportGiftClose,
  resolveZReportPeriod,
  resolveZReportPresentation,
  resolveZReportTwintTotal,
} from '../../utils/zReport';
import {
  readUnitShiftReadinessRemembered,
  workCardOpenShiftsHintKey,
  readinessSinceFromPeriodStart,
  unitHasPhones,
  unitIsQuiet,
  type RememberedUnitReadiness,
  unitShiftCashToReceive,
  unitShiftPhoneLabel,
  unitShiftPhoneState,
  unitShiftStaffLabel,
  type UnitReadinessResult,
  type UnitShift,
} from '../../utils/unit-shift-readiness';
import {
  closedShiftInZWindow,
  extractUnitShiftsZRefusal,
  refusalWorkCardHintKey,
  frozenZCutoffMs,
  phoneShiftCurrency,
  phoneShiftRowFromReadiness,
  phoneShiftRowFromStoredZ,
  unitShiftHoldsZ,
  type PhoneShiftStaffRow,
  type UnitShiftsZRefusal,
} from './z-report/phone-shifts';
import { useWorkCardStatus } from '../../hooks/useWorkCardStatus';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { ConfirmDialog } from '../ui/ConfirmDialog';
import { canRecordPaymentBlocker, heldEditClosingKey, UnsettledPaymentBlockersPanel } from '../ui/UnsettledPaymentBlockersPanel';
import { setAsideResolvingKey } from '../../utils/paymentSetAside';
import { unsavedResolvingKey, unsavedSavingKey } from '../../utils/unsavedPayments';
import {
  listTwintReturnedOutsidePos,
  resolveReturnedTwintReceipt,
  type TwintReturnedReceipt,
} from '../../services/TwintReceiptRecoveryService';
import { DiscardEditConfirmation } from './DiscardEditConfirmation';
import { editRefusalMessageKey } from '../../utils/editRefusalMessage';
import { usePrivilegedActionConfirmation } from '../../hooks/usePrivilegedActionConfirmation';
import {
  useRecordPaymentBlocker,
  type RecordPaymentBlockerOutcome,
} from '../../hooks/useRecordPaymentBlocker';
import { isNewOrderCheckoutBlocker } from '../ui/UnsettledPaymentBlockersPanel';
import {
  AlertTriangle,
  CalendarDays,
  CheckCircle,
  ChevronDown,
  Download,
  ListChecks,
  Lock,
  Printer,
  Receipt,
  RefreshCw,
  ShieldCheck,
  UploadCloud,
  Users,
  X,
  XCircle,
} from 'lucide-react';
import { getBridge, offEvent, onEvent } from '../../../lib';
import type {
  UnsettledPaymentBlocker,
  ZReportSubmitResponse,
} from '../../../lib/ipc-contracts';
import {
  extractPaymentIntegrityPayload,
  requiresRepairEvidence,
  extractSyncCloseoutPayload,
  getLocalizedPaymentBlockerFix,
  getPaymentBlockerOrderNumber,
  formatOperatorFacingError,
  formatRecordPaymentFailure,
  formatSetAsidePaymentMessage,
  formatZReportLoadFailure,
  getLocalizedPaymentMethod,
  paymentBlockerKey,
} from '../../../lib/payment-integrity';
import { isPrivilegedConfirmationCancelled, isPrivilegedShiftRequired, privilegedActionFeedback } from '../../utils/privileged-actions';
import { formatFiscalCloseBlockedError } from '../../../lib/fiscal-closeout';
import { KitDateField } from '../ui/KitDateField';
import { PHONE_SHIFT_STAFF_OPEN_EVENT } from '../../hooks/usePhoneShiftNotices';
import { formatGridOrderNumber } from '../../utils/gridOrderNumber';

const BlockedOrderDetails = lazy(() => import('./OrderDetailsModal'));

// Keep stale messages and controls out of the DOM while their empty glass panel collapses.
// This preserves the original removal timing, including blockers that have just been resolved.
function ZReportReveal({ as = 'div', children, ...props }: HTMLMotionProps<'div'> & { as?: 'div' | 'section' | 'p' | 'ul' }) {
  const isPresent = useIsPresent();
  const Surface = motion[as] as typeof motion.div;
  return <Surface {...props} aria-hidden={isPresent ? props['aria-hidden'] : true}>{isPresent ? children : null}</Surface>;
}

function ZOrderFilter<Value extends string>({ label, options, value, onChange }: {
  label: string;
  options: { value: Value; label: string }[];
  value: Value;
  onChange: (value: Value) => void;
}) {
  const highlight = React.useId();
  const reduceMotion = useReducedMotion();

  return (
    <div role="group" aria-label={label} className="z-filter">
      {options.map((option) => (
        <button
          key={option.value}
          type="button"
          aria-pressed={value === option.value}
          onClick={() => onChange(option.value)}
        >
          {value === option.value && (
            <motion.span
              aria-hidden="true"
              className="z-filter-selection"
              layoutId={reduceMotion ? undefined : highlight}
              transition={{ duration: 0.22, ease: [0.22, 0.85, 0.22, 1] }}
            />
          )}
          {option.label}
        </button>
      ))}
    </div>
  );
}

interface ZReportModalProps {
  isOpen: boolean;
  onClose: () => void;
  branchId: string;
  date?: string; // yyyy-mm-dd
  lockDate?: boolean;
}

type CloseoutChecklistState = 'ready' | 'warning' | 'error' | 'pending';

/**
 * The submit answer, with the local close of a Z without a connection
 * (offline week, founder 21/10/2026): `{ success, localClose, pendingUpload,
 * zReportId, reportDate, localDayClosed }`.
 */
type LocalCloseAwareSubmitResponse = ZReportSubmitResponse & {
  localClose?: boolean;
  pendingUpload?: boolean;
  reportDate?: string;
};

/** How long the local-close message stays before the day restarts. */
const LOCAL_CLOSE_RELOAD_DELAY_MS = 6000;

// English fallbacks of the shared `phoneShifts.handover.*` keys.
const PHONE_SHIFT_HANDOVER_LABELS: Record<ZReportPhoneShiftHandover, string> = {
  received: 'Received',
  pending: 'To receive',
  none: 'Nothing to hand over',
  not_counted: 'Not counted',
};

function originalPaymentCurrencyMessage(
  message: string,
  t: ReturnType<typeof useTranslation>['t'],
): string | undefined {
  if (['ORDER_CURRENCY_UNAVAILABLE', 'PAYMENT_CURRENCY_UNAVAILABLE', 'ORIGINAL_CURRENCY_UNAVAILABLE'].includes(message.trim())) {
    return t('modals.zReport.recordPaymentOriginalCurrencyMissing');
  }
  return undefined;
}

function extractErrorMessage(
  error: unknown,
  fallback: string,
  t: ReturnType<typeof useTranslation>['t'],
): string {
  const message = formatOperatorFacingError(error, fallback, t);
  return originalPaymentCurrencyMessage(message, t) ?? message;
}

function recordBlockerFailureText(
  error: unknown,
  orderId: string,
  method: 'cash' | 'card',
  t: ReturnType<typeof useTranslation>['t'],
): string {
  console.warn('[ZReportModal] Recording payment failed:', error);
  return formatRecordPaymentFailure(error, t, 'modals.zReport.recordPaymentFailed', method, orderId);
}

// Normalize a raw backend slug to a canonical lookup key: lowercase, trim, and collapse
// '-'/'_'/whitespace so dine-in/dine_in, room_service/room-service, drive-through/
// drive_through and room_charge/room-charge each resolve to one localized label.
function normalizeZReportSlug(value: unknown): string {
  return String(value ?? '').trim().toLowerCase().replace(/[\s_-]+/g, '_');
}

// Localized display label for a Z-report audit row's order type. The raw filter values
// (order.orderType) are kept for matching; only the visible audit label is localized here.
function localizeZReportOrderType(
  value: unknown,
  t: ReturnType<typeof useTranslation>['t'],
): string {
  const key = ({
    delivery: 'delivery',
    dine_in: 'dineIn',
    pickup: 'pickup',
    takeaway: 'takeaway',
    drive_through: 'driveThrough',
    room_service: 'roomService',
    service: 'services',
  } as Record<string, string>)[normalizeZReportSlug(value)];
  if (!key) {
    return t('modals.zReport.orderTypes.unknown', { defaultValue: 'Unknown' });
  }
  return t(`modals.zReport.orderTypes.${key}`, { defaultValue: key });
}

// Localized display label for a Z-report audit row's payment/method/status token. The
// audit field can carry either a payment method (cash/card/split/room_charge) or a
// settlement status (pending/unpaid), so both are mapped; anything else (incl. missing
// or 'unknown') falls back to a localized Unknown label — never the raw slug.
function localizeZReportPaymentLabel(
  value: unknown,
  t: ReturnType<typeof useTranslation>['t'],
): string {
  if (normalizeZReportSlug(value) === 'twint') return 'TWINT';
  const key = ({
    cash: 'cash',
    card: 'card',
    split: 'split',
    room_charge: 'roomCharge',
    platform_online: 'platformOnline',
    platform_cod: 'platformCod',
    pending: 'pending',
    unpaid: 'unpaid',
    unknown: 'unknown',
  } as Record<string, string>)[normalizeZReportSlug(value)];
  if (!key) {
    return t('modals.zReport.paymentLabels.unknown', { defaultValue: 'Unknown' });
  }
  return t(`modals.zReport.paymentLabels.${key}`, { defaultValue: key });
}

// Platform-settled tenders (efood/wolt prepaid online, or COD the platform's own
// rider collected) share one «Platforms» chip in the Orders tab filter.
function isPlatformTender(value: unknown): boolean {
  const slug = normalizeZReportSlug(value);
  return slug === 'platform_online' || slug === 'platform_cod';
}

// The fiscal close-day guard's view of this Z (native `fiscalQueue`), or null
// when the preview carries none (older build, or the queue could not be read:
// the submit's own guard still decides).
function resolveFiscalQueue(report: ZReportData | null): ZReportFiscalQueue | null {
  const candidate = report?.fiscalQueue;
  if (!candidate || typeof candidate !== 'object' || !('blocking' in candidate)) {
    return null;
  }
  return candidate;
}

// A report day ("2026-09-29") in the screen's date format; unparseable input
// is shown as is rather than as a dash.
function formatFiscalBusinessDay(isoDay: string): string {
  const parsed = parseLocalDateString(isoDay);
  if (Number.isNaN(parsed.getTime())) {
    return isoDay;
  }
  return formatDate(parsed, { day: '2-digit', month: '2-digit', year: 'numeric' });
}

const ZReportModal: React.FC<ZReportModalProps> = ({
  isOpen,
  onClose,
  branchId,
  date,
  lockDate = false,
}) => {
  const bridge = getBridge();
  const workCard = useWorkCardStatus(isOpen);
  const { clearShift, staff, activeShift } = useShift();
  // These are optional audit actors. A marked drawer supplies the person only after Staff signs in.
  const recordedActor = actingStaffId(staff, activeShift, staff?.databaseStaffId || activeShift?.staff_id || null);
  const cashierOperationsLocked = useCashierOperationsLocked();
  const { runWithPrivilegedConfirmation, confirmationModal } = usePrivilegedActionConfirmation();
  const { t } = useTranslation();
  const { isFeatureEnabled, isMainTerminal, isMobileWaiter, loading: featuresLoading, parentTerminalId } = useFeatures();
  const modalContentClassName = 'z-report-glass-content overflow-hidden! liquid-glass-modal-text';
  const modalShellClassName = 'z-report-glass-shell z-close border-(--pos-s-border) liquid-glass-modal-text shadow-2xl shadow-slate-950/20 dark:shadow-black/40';
  // founder 11/11/2026: shared frost, with state colours on words and amounts only.
  const modalInsetClassName = 'pos-glass-form-card';
  const strongTextClass = 'liquid-glass-modal-text';
  const mutedTextClass = 'liquid-glass-modal-text-muted';
  const softTextClass = 'liquid-glass-modal-text-muted';
  const glassControlClass = 'pos-glass-field';
  const reduceMotion = useReducedMotion();
  const tabHighlight = React.useId();
  // Tabs replace one another in a bounded scroller. Keep its height stable during the transition.
  const tabMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, y: 6 },
    animate: { opacity: 1, y: 0 },
    transition: { duration: reduceMotion ? 0 : 0.18, ease: 'easeOut' as const },
  };
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  const canExecuteZReport =
    isFeatureEnabled('zReportExecution') ||
    (!featuresLoading && (isMainTerminal || (!isMobileWaiter && !parentTerminalId)));
  const showMainTerminalWarning = !featuresLoading && !canExecuteZReport;
  // Round 320: terminal capability is kept separate from report warnings so the submit gate can match
  // the native closeout preconditions exactly.
  const lockedTerminal = !canExecuteZReport;
  const isPendingLocalSubmit = lockDate;
  const [activeTab, setActiveTab] = useState<'review' | 'money' | 'staff' | 'orders'>('review');
  const [selectedDate, setSelectedDate] = useState<string>(() => date || toLocalDateString(new Date()));
  const [isUsingLiveDefaultDate, setIsUsingLiveDefaultDate] = useState(() => !lockDate);
  const [zReport, setZReport] = useState<ZReportData | null>(null);
  const [discardHeldEdit, setDiscardHeldEdit] = useState<UnsettledPaymentBlocker | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [syncBlocker, setSyncBlocker] = useState<string | null>(null);
  const [sendingFinancialData, setSendingFinancialData] = useState(false);
  const [blockedOrderId, setBlockedOrderId] = useState<string | null>(null);
  const [resolveFeedback, setResolveFeedback] = useState<{ row: string; message: string } | null>(null);
  const reviewScrollRef = useRef<HTMLDivElement>(null);
  const financialSendScopeRef = useRef<number | null>(null);
  const [submitResult, setSubmitResult] = useState<string | null>(null);
  const [printing, setPrinting] = useState(false);
  const [paymentBlockers, setPaymentBlockers] = useState<
    UnsettledPaymentBlocker[]
  >([]);
  const [resolvingBlockerKey, setResolvingBlockerKey] = useState<string | null>(null);
  // A payment set aside as a possible duplicate, waiting for the operator to
  // confirm it was given back (always asked, then authorized: 30/09/2026).
  const [setAsideConfirmation, setSetAsideConfirmation] = useState<UnsettledPaymentBlocker | null>(null);
  const [confirmedDue, setConfirmedDue] = useState<number>();
  const returnAmount = ((setAsideConfirmation?.reviewPayment?.amountCents ?? 0) - (confirmedDue ?? 0)) / 100;
  const [unsavedConfirmation, setUnsavedConfirmation] = useState<UnsettledPaymentBlocker | null>(null);
  // A cashier-confirmed TWINT receipt that can never be saved, waiting for a
  // manager to record it as returned through TWINT outside the POS, with a
  // reference (fix review 06/10/2026).
  const [twintReturn, setTwintReturn] = useState<UnsettledPaymentBlocker | null>(null);
  const [twintReturnReference, setTwintReturnReference] = useState('');
  const [twintReturnPin, setTwintReturnPin] = useState('');
  const [twintReturnError, setTwintReturnError] = useState<string | null>(null);
  const [twintReturned, setTwintReturned] = useState<TwintReturnedReceipt[]>([]);
  const [retryingFiscalQueue, setRetryingFiscalQueue] = useState(false);
  // The export picker (founder, 14/10/2026): every Z export reads a stored Z.
  const [exportDialogIntent, setExportDialogIntent] = useState<ZReportExportKind | null>(null);
  const [reportReloadVersion, setReportReloadVersion] = useState(0);
  const recordReloadScopeRef = useRef<number | null>(null);
  const sendReloadScopeRef = useRef<number | null>(null);
  // Public health stays online even when the server refuses this till.
  const [networkOnline, setNetworkOnline] = useState<boolean | null>(null);
  const [authPaused, setAuthPaused] = useState(false);
  const [databaseUnavailable, setDatabaseUnavailable] = useState(false);
  const serverReachable = authPaused || databaseUnavailable ? false : networkOnline;
  // Phone shifts of this Main's unit (founder rule 13/10/2026): the latest
  // server read and the window it was made for. A read made for another
  // window never counts.
  const [phoneShiftsRead, setPhoneShiftsRead] = useState<{
    key: string;
    result: UnitReadinessResult;
    /** The last good read (this one, or the remembered one when it failed). */
    lastGood?: RememberedUnitReadiness | null;
  } | null>(null);
  const [phoneShiftsReading, setPhoneShiftsReading] = useState(false);
  const [phoneShiftsReadVersion, setPhoneShiftsReadVersion] = useState(0);
  const phoneShiftsSeqRef = useRef(0);
  // The chart ends at opening, even while the rest of the Z refreshes in the background.
  const [activityOpenedAt, setActivityOpenedAt] = useState(0);
  // When the shown preview arrived: a live preview ends at its build moment,
  // a frozen (issued) Z window at its cutoff.
  const [zReportReceivedAt, setZReportReceivedAt] = useState<number | null>(null);
  const wasOpenRef = useRef(false);
  const pendingOpenDateRef = useRef<string | null>(null);
  // Async results (print, submit, blocker resolve) belong to the open + branch + business day that
  // started them. The scope bumps synchronously on every change, so a late result is dropped instead
  // of landing on the report the operator switched to.
  const statusScopeRef = useRef(0);
  useLayoutEffect(() => {
    statusScopeRef.current += 1;
    setPrinting(false);
    setSubmitting(false);
    setResolvingBlockerKey(null);
    setSyncBlocker(null);
    financialSendScopeRef.current = null;
    setSendingFinancialData(false);
    setBlockedOrderId(null);
    setResolveFeedback(null);
    return () => { statusScopeRef.current += 1; };
  }, [branchId, isOpen, selectedDate]);

  useLayoutEffect(() => {
    if (!resolveFeedback || activeTab !== 'review') return;
    const row = Array.from(reviewScrollRef.current?.querySelectorAll<HTMLElement>(
      '[data-z-blocker-row], [data-z-payment-blocker]',
    ) ?? []).find((element) => (
      element.dataset.zBlockerRow === resolveFeedback.row || element.dataset.zPaymentBlocker === resolveFeedback.row
    ));
    row?.focus({ preventScroll: true });
    row?.scrollIntoView?.({ block: 'nearest' });
  }, [activeTab, resolveFeedback]);

  const [orderTypeFilter, setOrderTypeFilter] = useState<'all' | 'delivery' | 'dine-in' | 'pickup' | 'service'>('all');
  const [paymentMethodFilter, setPaymentMethodFilter] = useState<'all' | 'cash' | 'card' | 'twint' | 'platform'>('all');

  const filterOrders = (orders: any[] | null | undefined): any[] => {
    if (!orders || !Array.isArray(orders)) return [];
    return orders.filter(o => {
      if (!o) return false;
      const typeMatch = orderTypeFilter === 'all' || o.orderType === orderTypeFilter;
      // «Platforms» = every platform order: the platform-settled ones AND the
      // ones our own driver delivered for the platform (cash/card in hand).
      const paymentMatch = paymentMethodFilter === 'all'
        || (paymentMethodFilter === 'platform'
          ? Boolean(o.platform) || isPlatformTender(o.paymentMethod)
          : o.paymentMethod === paymentMethodFilter);
      return typeMatch && paymentMatch;
    });
  };

  const reportSections = resolveZReportPresentation(zReport);
  const staffReportsSorted = useMemo(() => {
    const list = Array.isArray(zReport?.staffReports) ? [...zReport.staffReports] : [];
    if (!list.length) return list;
    return list.sort((a, b) => {
      const roleCompare = String(a.role || '').localeCompare(String(b.role || ''));
      if (roleCompare !== 0) {
        return roleCompare;
      }

      const checkInCompare = String(a.checkIn || '').localeCompare(String(b.checkIn || ''));
      if (checkInCompare !== 0) {
        return checkInCompare;
      }

      return String(a.staffName || a.staffId).localeCompare(String(b.staffName || b.staffId));
    });
  }, [zReport]);

  // Founder (06/09/2026): the Orders tab must list every order of the day,
  // store AND platform. Platform orders (efood/wolt) carry no staff shift, so
  // they never enter staffReports[].ordersDetails; the Z builder now emits a
  // day-level list (`dayOrders`, same predicate as the headline count).
  // Reports persisted before 1.4.97 lack it and fall back to the staff union.
  type ZReportOrderRow = ZReportDayOrder & { staffName?: string | null };
  const dayOrderDetails = useMemo<ZReportOrderRow[]>(() => {
    const staffNameByShiftId = new Map<string, string>();
    staffReportsSorted.forEach((staff) => {
      if (staff.staffShiftId) {
        staffNameByShiftId.set(staff.staffShiftId, staff.staffName || staff.staffId);
      }
    });
    if (Array.isArray(zReport?.dayOrders)) {
      return zReport.dayOrders.map((order) => ({
        ...order,
        staffName: order.staffName
          || (order.staffShiftId ? staffNameByShiftId.get(order.staffShiftId) : undefined)
          || null,
      }));
    }
    return staffReportsSorted.flatMap((staff) =>
      Array.isArray(staff.ordersDetails)
        ? staff.ordersDetails.map((order) => ({
          ...order,
          staffName: staff.staffName || staff.staffId,
        }))
        : [],
    );
  }, [staffReportsSorted, zReport]);
  const dayOrderDetailCount = dayOrderDetails.length;

  const giftClose = useMemo(() => resolveZReportGiftClose(zReport), [zReport]);
  const reportCurrency = typeof zReport?.currency === 'string' && /^[A-Z]{3}$/.test(zReport.currency)
    ? zReport.currency : null;
  const formatMoney = (value?: number) => formatCurrency(value ?? 0, reportCurrency);
  const staffTipRows = (Array.isArray(zReport?.staffTips) ? zReport?.staffTips ?? [] : [])
    .filter((tip) => Number.isFinite(tip?.amount) && Math.abs(tip.amount) >= 0.005);
  const formatWindowDateTime = (value?: string | null) => (
    value
      ? `${formatDate(value)} ${formatTime(value)}`
      : '—'
  );

  useEffect(() => {
    if (isOpen && !wasOpenRef.current) {
      const nextDate = date || toLocalDateString(new Date());
      pendingOpenDateRef.current = nextDate;
      setActivityOpenedAt(Date.now());
      setActiveTab('review');
      setOrderTypeFilter('all');
      setPaymentMethodFilter('all');
      setError(null);
      setSubmitResult(null);
      setPaymentBlockers([]);
      setPrinting(false);
      setSubmitting(false);
      setResolvingBlockerKey(null);
      setSetAsideConfirmation(null);
      setRetryingFiscalQueue(false);
      setExportDialogIntent(null);
      setZReport(null);
      setZReportReceivedAt(null);
      setPhoneShiftsRead(null);
      setLoading(true);
      setSelectedDate(nextDate);
      setIsUsingLiveDefaultDate(!lockDate);
    }

    if (!isOpen) {
      pendingOpenDateRef.current = null;
    }

    wasOpenRef.current = isOpen;
  }, [date, isOpen, lockDate]);

  useEffect(() => {
    if (!isOpen || !branchId || !selectedDate) return;
    if (pendingOpenDateRef.current && pendingOpenDateRef.current !== selectedDate) return;

    pendingOpenDateRef.current = null;

    let active = true;
    const shouldAutoRefresh = isUsingLiveDefaultDate && !lockDate;
    const reloadAfterRecord = recordReloadScopeRef.current === statusScopeRef.current;
    recordReloadScopeRef.current = null;
    const reloadAfterSend = sendReloadScopeRef.current === statusScopeRef.current;
    sendReloadScopeRef.current = null;

    const logLoadFailure = (failure: unknown) => console.warn(
      reloadAfterRecord
        ? '[ZReportModal] Report refresh after recording payment failed:'
        : '[ZReportModal] Report load failed:',
      failure,
    );
    const loadFailureText = (failure: unknown) => reloadAfterRecord
      ? t('modals.zReport.recordPaymentReloadFailed')
      : formatZReportLoadFailure(failure, t);

    const load = async (silent = false) => {
      if (!silent) {
        setLoading(true);
        setError(null);
        if (reloadAfterSend) setResolveFeedback(null);
        setPaymentBlockers([]);
      }

      try {
        const result = await bridge.reports.generateZReport({ branchId, date: selectedDate });
        if (!silent && result?.success === false) logLoadFailure(result);
        if (!active) return;

        if (result?.success === false) {
          const paymentIntegrityPayload = extractPaymentIntegrityPayload(result);
          if (!silent) {
            setPaymentBlockers(paymentIntegrityPayload?.blockers || []);
            if (extractSyncCloseoutPayload(result)) setSyncBlocker(formatOperatorFacingError(result, t('modals.zReport.syncNeedsRetry'), t));
            setError(loadFailureText(result));
          } else {
            console.warn('[ZReportModal] Silent live refresh failed:', result);
          }
          return;
        }

        const report = normalizeZReportData(result?.data || result);
        setZReport(report || null);
        setZReportReceivedAt(Date.now());

        if (shouldAutoRefresh && typeof report?.date === 'string' && report.date.trim()) {
          setSelectedDate((prev) => (prev === report.date ? prev : report.date));
        }

        if (!silent) {
          if (reloadAfterSend && report?.date) {
            setSyncBlocker(null);
            setSubmitResult(null);
            // Repair requests are outside the regular sync queue.
            if (!report.repairReplayPending && !report.repairHandChecks?.length) {
              setResolveFeedback({ row: 'sync', message: t('modals.zReport.nextStep.syncFinished') });
            }
          }
          setPaymentBlockers([]);
          setError(null);
        }
      } catch (e: unknown) {
        if (!silent) logLoadFailure(e);
        if (!active) return;

        if (silent) {
          console.warn('[ZReportModal] Silent live refresh failed:', e);
          return;
        }

        if (extractSyncCloseoutPayload(e)) setSyncBlocker(formatOperatorFacingError(e, t('modals.zReport.syncNeedsRetry'), t));
        setError(loadFailureText(e));
      } finally {
        if (!active || silent) return;
        setLoading(false);
      }
    };

    void load(false);

    if (!shouldAutoRefresh) {
      return () => {
        active = false;
      };
    }

    const handleShiftUpdated = () => {
      void load(true);
    };

    const intervalId = setInterval(() => {
      void load(true);
    }, 30000);

    onEvent('shift-updated', handleShiftUpdated);

    return () => {
      active = false;
      clearInterval(intervalId);
      offEvent('shift-updated', handleShiftUpdated);
    };
  }, [bridge, branchId, isOpen, isUsingLiveDefaultDate, lockDate, reportReloadVersion, selectedDate, t]);

  // "Record cash" / "Record card" (item F, 30/09/2026; parity with Android's
  // "Record the payment"): recording money no one collected is a sensitive
  // action. Confirmed first, then approved like the other money actions on
  // this terminal (cashier or manager shift + PIN); the till keys it
  // `z-record:<order>:<cents>` and audits who recorded it, with
  // `charged: false`. Nothing is ever charged.
  // The report scope the record was started on: a late answer for a branch or
  // day the operator has left is dropped, like every other async result here.
  const recordScopeRef = useRef<number | null>(null);
  const handleRecordBlockerOutcome = useCallback(
    (
      blocker: UnsettledPaymentBlocker,
      method: 'cash' | 'card',
      outcome: RecordPaymentBlockerOutcome,
    ) => {
      const startedScope = recordScopeRef.current;
      recordScopeRef.current = null;
      if (startedScope !== null && statusScopeRef.current !== startedScope) return;
      const reloadAfterRecord = () => {
        recordReloadScopeRef.current = statusScopeRef.current;
        setReportReloadVersion((current) => current + 1);
      };
      const methodLabel = t(
        method === 'cash' ? 'modals.zReport.cash' : 'modals.zReport.card',
      ).toLowerCase();
      switch (outcome.kind) {
        case 'cancelled':
          return;
        case 'shift_required':
          setSubmitResult(
            t('modals.zReport.setAsideShiftRequired', {
              defaultValue:
                'A cashier or manager has to be checked in on this terminal to confirm it.',
            }),
          );
          return;
        case 'refused': {
          const paymentIntegrityPayload = extractPaymentIntegrityPayload(outcome.result);
          if (paymentIntegrityPayload?.blockers?.length) {
            setPaymentBlockers(paymentIntegrityPayload.blockers);
          }
          setSubmitResult(
            recordBlockerFailureText(
              outcome.result,
              blocker.orderId,
              method,
              t,
            ),
          );
          reloadAfterRecord();
          return;
        }
        case 'failed': {
          const paymentIntegrityPayload = extractPaymentIntegrityPayload(outcome.error);
          if (paymentIntegrityPayload?.blockers?.length) {
            setPaymentBlockers(paymentIntegrityPayload.blockers);
          }
          setSubmitResult(
            recordBlockerFailureText(
              outcome.error,
              blocker.orderId,
              method,
              t,
            ),
          );
          return;
        }
        case 'already_recorded':
          setError(null);
          setSubmitResult(
            t('modals.zReport.recordAlreadyRecorded', {
              orderNumber: getPaymentBlockerOrderNumber(blocker),
              method: methodLabel,
              defaultValue:
                'This {{method}} payment for {{orderNumber}} was already recorded. Nothing was added.',
            }),
          );
          reloadAfterRecord();
          return;
        case 'recorded':
          setError(null);
          setSubmitResult(
            t('modals.zReport.resolveBlockerSuccess', {
              orderNumber: getPaymentBlockerOrderNumber(blocker),
              method: methodLabel,
            }),
          );
          reloadAfterRecord();
      }
    },
    [t],
  );

  const recordBlocker = useRecordPaymentBlocker({
    runWithPrivilegedConfirmation,
    record: (blocker, method, amountCents) => {
      recordScopeRef.current = statusScopeRef.current;
      setSubmitResult(null);
      return bridge.reports.resolvePaymentBlocker({
        orderId: blocker.orderId,
        method,
        amountCents,
      });
    },
    onOutcome: handleRecordBlockerOutcome,
    setBusyKey: setResolvingBlockerKey,
    formatMoney,
  });
  // The panel's "Record cash" / "Record card": opens the confirmation.
  const handleResolveBlocker = recordBlocker.requestRecord;

  // "Money given back to the customer" for a set-aside payment. Asked first in
  // a confirmation dialog, then authorized like a money action on this
  // terminal (cashier or manager shift + PIN). Local only: the server never
  // recorded the payment. The report is read again so the blocker only
  // disappears once a fresh check no longer finds it.
  const checkRepairPayment = async (paymentId: string) => {
    setResolvingBlockerKey(paymentId);
    setSubmitResult(null);
    try {
      await runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action: () => bridge.payments.resolveSetAsidePayment({ paymentId, outcome: 'repair_checked', resolvedBy: recordedActor }),
        title: t('repairs.money.handCheck.action'),
        subtitle: t('modals.zReport.setAsideApprovalSubtitle'),
      });
    } catch (error) {
      if (!isPrivilegedConfirmationCancelled(error)) {
        setSubmitResult(t(isPrivilegedShiftRequired(error) ? 'modals.zReport.setAsideShiftRequired' : 'repairs.money.actionFailed'));
      }
    } finally {
      setResolvingBlockerKey(null);
      setReportReloadVersion(current => current + 1);
    }
  };

  const handleConfirmSetAsideReturned = useCallback(async () => {
    const blocker = setAsideConfirmation;
    const paymentId = blocker?.reviewPayment?.paymentId;
    if (!blocker || !paymentId) {
      setSetAsideConfirmation(null);
      return;
    }
    setSetAsideConfirmation(null);
    setResolvingBlockerKey(setAsideResolvingKey(paymentId));
    setSubmitResult(null);
    try {
      const resolvedBy = recordedActor;
      const result = await runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action: () =>
          bridge.payments.resolveSetAsidePayment({
            paymentId,
            outcome: confirmedDue ? 'excess_returned' : 'returned_to_customer',
            ...(confirmedDue ? { confirmedDueCents: confirmedDue } : {}),
            resolvedBy,
          }),
        title: confirmedDue ? t('paymentReview.difference.action') : t('modals.zReport.setAsideApprovalTitle', {
          defaultValue: 'Confirm the money was given back',
        }),
        subtitle: t('modals.zReport.setAsideApprovalSubtitle', {
          defaultValue: 'Enter the cashier or manager PIN to confirm it.',
        }),
      });
      setSubmitResult(
        result?.alreadyResolved && result.outcome === 'excess_returned' && result.keptCents && result.returnedCents
          ? [
            t('modals.zReport.setAsideAlreadyResolved'),
            t('paymentReview.difference.done', {
              kept: formatCurrency(result.keptCents / 100, reportCurrency),
              amount: formatCurrency(result.returnedCents / 100, reportCurrency),
            }),
          ].join('\n')
          : result?.alreadyResolved
          ? t('modals.zReport.setAsideAlreadyResolved', {
            defaultValue: 'This payment was already recorded as given back.',
          })
          : confirmedDue ? t(blocker.reviewPayment?.method === 'cash'
            ? 'paymentReview.difference.cashHint' : 'paymentReview.difference.cardHint',
            { amount: formatCurrency(result?.returnedCents != null ? result.returnedCents / 100 : returnAmount, reportCurrency) }) : t('modals.zReport.setAsideResolved', {
            defaultValue: 'Recorded as given back to the customer. It stays out of the totals.',
          }),
      );
    } catch (e: unknown) {
      if (isPrivilegedShiftRequired(e)) {
        setSubmitResult(
          t('modals.zReport.setAsideShiftRequired', {
            defaultValue:
              'A cashier or manager has to be checked in on this terminal to confirm it.',
          }),
        );
      } else if (isPrivilegedConfirmationCancelled(e)) {
        // The operator closed the PIN prompt: nothing was recorded.
      } else {
        setSubmitResult(
          confirmedDue ? t((e instanceof Error ? e.message : e) === 'BALANCE_CHANGED'
            ? 'paymentReview.difference.changed'
            : 'paymentReview.difference.refresh') : t('modals.zReport.setAsideResolveFailed', {
            error: extractErrorMessage(e, t('modals.zReport.unknownError'), t),
            defaultValue: 'Could not record it: {{error}}',
          }),
        );
      }
    } finally {
      setResolvingBlockerKey(null);
      setReportReloadVersion((current) => current + 1);
    }
  }, [recordedActor, bridge, runWithPrivilegedConfirmation, setAsideConfirmation, confirmedDue, reportCurrency, returnAmount, t]);

  // "Save payment again" for a card charged on this till whose payment is not
  // saved yet: the same write and key, no new charge. The report is read
  // again so the blocker only disappears on a fresh check (30/09/2026).
  const handleSaveUnsavedAgain = useCallback(async (blocker: UnsettledPaymentBlocker) => {
    const idempotencyKey = blocker.unsavedPayment?.idempotencyKey;
    if (!idempotencyKey) return;
    setResolvingBlockerKey(unsavedSavingKey(idempotencyKey));
    setSubmitResult(null);
    try {
      const result = await bridge.payments.saveUnsavedPayments({ idempotencyKey });
      const setAside = Array.isArray(result?.setAside) ? result.setAside : [];
      if (Number(result?.saved || 0) > 0) {
        setSubmitResult(t('modals.zReport.unsavedSaved', { defaultValue: 'Payment saved.' }));
      } else if (setAside.length > 0) {
        setSubmitResult(
          formatSetAsidePaymentMessage(setAside[0], t, formatMoney)
            ?? t('modals.zReport.unsavedSaved', { defaultValue: 'Payment saved.' }),
        );
      } else {
        setSubmitResult(
          t('modals.zReport.unsavedStillNotSaved', {
            defaultValue:
              'Still not saved on this till. Do not charge again. Try again, or give the money back to the customer and confirm it here.',
          }),
        );
      }
    } catch (e: unknown) {
      setSubmitResult(
        t('modals.zReport.unsavedStillNotSaved', {
          defaultValue:
            'Still not saved on this till. Do not charge again. Try again, or give the money back to the customer and confirm it here.',
        }),
      );
      console.warn('[ZReportModal] Save payment again failed:', e);
    } finally {
      setResolvingBlockerKey(null);
      setReportReloadVersion((current) => current + 1);
    }
  }, [bridge, formatMoney, t]);

  // "Money given back to the customer" for a card charged and never saved:
  // asked first in a confirmation dialog, then authorized like the other
  // money actions (cashier or manager shift + PIN). The audit is written
  // before the record goes; the order is left as it is.
  const handleConfirmUnsavedReturned = useCallback(async () => {
    const blocker = unsavedConfirmation;
    const idempotencyKey = blocker?.unsavedPayment?.idempotencyKey;
    setUnsavedConfirmation(null);
    if (!blocker || !idempotencyKey) {
      return;
    }
    setResolvingBlockerKey(unsavedResolvingKey(idempotencyKey));
    setSubmitResult(null);
    try {
      const resolvedBy = recordedActor;
      const result = await runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action: () =>
          bridge.payments.resolveUnsavedPayment({
            idempotencyKey,
            outcome: 'returned_to_customer',
            resolvedBy,
          }),
        title: t('modals.zReport.unsavedApprovalTitle', {
          defaultValue: 'Confirm the money was given back',
        }),
        subtitle: t('modals.zReport.unsavedApprovalSubtitle', {
          defaultValue: 'Enter the cashier or manager PIN to confirm it.',
        }),
      });
      const outcome = result?.result;
      setSubmitResult(
        outcome === 'saved'
          ? t('modals.zReport.unsavedSavedAfterAll', {
            defaultValue: 'This payment was saved after all: there is nothing to give back.',
          })
          : outcome === 'resolved'
            ? t('modals.zReport.unsavedResolved', {
              defaultValue: 'Recorded as given back to the customer. The payment will not be saved.',
            })
            : t('modals.zReport.unsavedAlreadyResolved', {
              defaultValue: 'This payment was already recorded as given back.',
            }),
      );
    } catch (e: unknown) {
      if (isPrivilegedShiftRequired(e)) {
        setSubmitResult(
          t('modals.zReport.setAsideShiftRequired', {
            defaultValue:
              'A cashier or manager has to be checked in on this terminal to confirm it.',
          }),
        );
      } else if (isPrivilegedConfirmationCancelled(e)) {
        // The operator closed the PIN prompt: nothing was recorded.
      } else {
        setSubmitResult(
          t('modals.zReport.unsavedResolveFailed', {
            error: extractErrorMessage(e, t('modals.zReport.unknownError'), t),
            defaultValue: 'Could not record it: {{error}}',
          }),
        );
      }
    } finally {
      setResolvingBlockerKey(null);
      setReportReloadVersion((current) => current + 1);
    }
  }, [recordedActor, bridge, runWithPrivilegedConfirmation, t, unsavedConfirmation]);

  // A manager can close any held correction native proves never applied.
  // The same proof runs before approval and again under the native lock.
  const handleCloseHeldEdit = useCallback(async (blocker: UnsettledPaymentBlocker, discard = false) => {
    setResolvingBlockerKey(heldEditClosingKey(blocker.orderId));
    setSubmitResult(null);
    try {
      const result: any = discard ? await bridge.orders.applyEditSettlement({
        orderId: blocker.orderId, items: [], action: { type: 'none' },
        reconcile: { decision: 'discard_by_cashier', scope: 'order', moneyChangedHands: false },
      } as any) : await runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action: () =>
          bridge.orders.applyEditSettlement({
            orderId: blocker.orderId,
            items: [],
            action: { type: 'none' },
            reconcile: {
              decision: 'close_without_money',
              scope: 'order',
              reason: String(t('modals.zReport.heldEditCloseReason', {
                defaultValue: 'Correction closed from the Z checks by a manager without recording money',
              })),
            },
          } as any),
        title: t('modals.zReport.heldEditApprovalTitle', {
          defaultValue: 'Close the correction without money',
        }),
        subtitle: t('modals.zReport.heldEditApprovalSubtitle', {
          defaultValue:
            'Check the bank POS and the drawer first. A staff member with the right to void payments enters their own PIN. Nothing is charged or returned.',
        }),
      });
      if (result?.success !== true || result?.state !== 'reconciled') {
        throw new Error('EDIT_RECONCILIATION_NOT_PROVEN');
      }
      setSubmitResult(
        t('modals.zReport.heldEditClosed', {
          defaultValue: 'The correction was closed. No money was recorded.',
        }),
      );
    } catch (e: unknown) {
      if (isPrivilegedShiftRequired(e)) {
        setSubmitResult(
          t('modals.zReport.setAsideShiftRequired', {
            defaultValue:
              'A cashier or manager has to be checked in on this terminal to confirm it.',
          }),
        );
      } else if (isPrivilegedConfirmationCancelled(e)) {
        // The operator closed the PIN prompt: nothing was recorded.
      } else {
        setSubmitResult(
          privilegedActionFeedback(e, t) ?? (discard ? t(`modals.menu.${editRefusalMessageKey(String(e))}`) : t('modals.zReport.heldEditCloseFailed', {
            defaultValue: 'The correction could not be closed. It stays held; nothing was recorded.',
          })),
        );
      }
    } finally {
      setDiscardHeldEdit(null);
      setResolvingBlockerKey(null);
      setReportReloadVersion((current) => current + 1);
    }
  }, [bridge, runWithPrivilegedConfirmation, t]);

  const closeTwintReturn = useCallback(() => {
    setTwintReturn(null);
    setTwintReturnReference('');
    setTwintReturnPin('');
    setTwintReturnError(null);
  }, []);

  // "Returned via TWINT outside the POS" for a TWINT receipt that can never be
  // saved: a manager's own PIN and a reference, also while a cashier is still
  // on shift (an order it left unpaid holds that checkout). Nothing is charged
  // or refunded here; the audit is written before the receipt goes, and it
  // counts nowhere.
  const handleConfirmTwintReturned = useCallback(async () => {
    const blocker = twintReturn;
    const idempotencyKey = blocker?.unsavedPayment?.idempotencyKey;
    if (!blocker || !idempotencyKey) {
      closeTwintReturn();
      return;
    }
    const reference = twintReturnReference.trim();
    if (reference.length < 3 || reference.length > 200) {
      setTwintReturnError(t('twintPayment.returned.referenceRequired', {
        defaultValue: 'Enter the TWINT refund reference or a note (3 to 200 characters).',
      }));
      return;
    }
    const managerPin = twintReturnPin.trim();
    if (managerPin.length < 4) {
      setTwintReturnError(t('twintPayment.returned.pinRequired', {
        defaultValue: 'A manager enters their own PIN to confirm it.',
      }));
      return;
    }
    closeTwintReturn();
    setResolvingBlockerKey(unsavedResolvingKey(idempotencyKey));
    setSubmitResult(null);
    try {
      const resolvedBy = recordedActor;
      const result = await runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action: () => resolveReturnedTwintReceipt({ idempotencyKey, reference, resolvedBy, managerPin }),
        title: t('twintPayment.returned.title', { defaultValue: 'TWINT receipt returned outside the POS' }),
      });
      setSubmitResult(
        result?.result === 'saved'
          ? t('modals.zReport.unsavedSavedAfterAll', {
            defaultValue: 'This payment was saved after all: there is nothing to give back.',
          })
          : t('twintPayment.returned.success', {
            defaultValue: 'Recorded as returned through TWINT outside the POS. It stays out of sales and drawer cash.',
          }),
      );
    } catch (e: unknown) {
      const message = e instanceof Error ? e.message : String(e);
      if (isPrivilegedConfirmationCancelled(e)) {
        // The manager closed the PIN prompt: nothing was recorded.
      } else if (message.includes('TWINT_RETURN_MANAGER_APPROVAL_REQUIRED') || /Invalid PIN/i.test(message)) {
        setSubmitResult(t('twintPayment.returned.wrongPin', {
          defaultValue: "That PIN can't confirm it. A manager with the right to approve it enters their own PIN. Nothing was recorded.",
        }));
      } else if (message.includes('TWINT_RECEIPT_SAVE_STILL_POSSIBLE')) {
        setSubmitResult(t('twintPayment.returned.saveFirst', {
          defaultValue: 'This TWINT receipt can still be saved. Save the original receipt first.',
        }));
      } else if (message.includes('TWINT_RETURN_REFERENCE_REQUIRED')) {
        setSubmitResult(t('twintPayment.returned.referenceRequired', {
          defaultValue: 'Enter the TWINT refund reference or a note (3 to 200 characters).',
        }));
      } else {
        setSubmitResult(
          t('modals.zReport.unsavedResolveFailed', {
            error: extractErrorMessage(e, t('modals.zReport.unknownError'), t),
            defaultValue: 'Could not record it: {{error}}',
          }),
        );
      }
    } finally {
      setResolvingBlockerKey(null);
      setReportReloadVersion((current) => current + 1);
    }
  }, [recordedActor, closeTwintReturn, runWithPrivilegedConfirmation, t, twintReturn, twintReturnPin, twintReturnReference]);

  const title = useMemo(() => t('modals.zReport.title', { date: selectedDate }), [selectedDate, t]);
  const resolvedBusinessDate = zReport?.date || selectedDate;
  const resolvedPeriod = useMemo(() => resolveZReportPeriod(zReport), [zReport]);
  useEffect(() => {
    if (!isOpen) return undefined;
    let current = true;
    const applyNetworkStatus = (payload: unknown) => {
      if (!current || !payload || typeof payload !== 'object') return;
      const isOnline = (payload as { isOnline?: unknown }).isOnline;
      if (typeof isOnline === 'boolean') setNetworkOnline(isOnline);
    };
    onEvent<unknown>('network:status', applyNetworkStatus);
    setDatabaseUnavailable(false);
    const probe = bridge.sync?.getNetworkStatus?.('closeout');
    if (probe && typeof probe.then === 'function') {
      // Unknown stays unknown: the checklist keeps its report-based line.
      void probe.then((status) => {
        if (current) setDatabaseUnavailable(status?.ready === false);
        applyNetworkStatus(status);
      }).catch(() => undefined);
    }
    return () => {
      current = false;
      offEvent<unknown>('network:status', applyNetworkStatus);
    };
  }, [bridge, isOpen, reportReloadVersion]);
  useEffect(() => {
    if (!isOpen) return undefined;
    let acceptSnapshot = true;
    const applyStatus = (status: { remoteAuthPaused?: boolean }) => {
      if (typeof status?.remoteAuthPaused !== 'boolean') return;
      acceptSnapshot = false;
      setAuthPaused(status.remoteAuthPaused);
    };
    const pause = () => applyStatus({ remoteAuthPaused: true });
    const credentialsUpdated = () => applyStatus({ remoteAuthPaused: false });
    onEvent('terminal-auth-paused', pause);
    onEvent('terminal-auth-resumed', applyStatus);
    onEvent('terminal-credentials-updated', credentialsUpdated);
    onEvent('sync:status', applyStatus);
    // The local snapshot can arrive after a newer pause or resume.
    void bridge.sync?.getStatus?.()?.then((status) => {
      if (acceptSnapshot) applyStatus(status);
    }).catch(() => undefined);
    return () => {
      acceptSnapshot = false;
      offEvent('terminal-auth-paused', pause);
      offEvent('terminal-auth-resumed', applyStatus);
      offEvent('terminal-credentials-updated', credentialsUpdated);
      offEvent('sync:status', applyStatus);
    };
  }, [bridge, isOpen]);
  // TWINT receipts a manager recorded as returned outside the POS during this
  // Z's window: shown for what they are, never in sales, TWINT or drawer cash.
  useEffect(() => {
    let current = true;
    setTwintReturned([]);
    if (!isOpen || !resolvedPeriod.start) return () => { current = false; };
    void listTwintReturnedOutsidePos(resolvedPeriod.start)
      .then((rows) => { if (current) setTwintReturned(rows); })
      .catch(() => { /* Informational only: an unreadable list shows nothing. */ });
    return () => { current = false; };
  }, [isOpen, resolvedPeriod.start, reportReloadVersion]);
  const twintReturnedCents = useMemo(
    () => twintReturned.reduce((sum, row) => sum + (Number.isSafeInteger(row.amountCents) ? row.amountCents : 0), 0),
    [twintReturned],
  );
  // Gift card close (native gift_close_report_v1) is read from the frozen report only; nothing here
  // recomputes a drawer. Pending, missing or unreadable proof keeps the day not final.
  const giftCloseBlocksFinal = !giftClose.allowsFinal;
  const giftCloseDrawer = giftClose.drawer;
  // Final print reprints the stored z_reports row by id; a live preview has no id and cannot print.
  const persistedZReportId = resolvePersistedZReportId(zReport);
  const canPrintFinalReport = Boolean(persistedZReportId) && !giftCloseBlocksFinal;
  // Phones always hand over to the Main (founder rule 13/10/2026): the Z
  // cannot run while a phone shift of the unit is open. Read from the server
  // for the window this till is about to close (the live day or the pending
  // local submit: every report without a stored id, since native dates those
  // by their POS day whatever date is picked): on open, every 30 s and on
  // `shift-updated`. Never for a stored Z the date field shows, never on a
  // till that cannot run the Z. The latest read decides: a failed read is
  // "unavailable", never "no phone shifts".
  const phoneShiftsSince = readinessSinceFromPeriodStart(zReport?.periodStart);
  const phoneShiftsKey = isOpen
    && canExecuteZReport
    && Boolean(zReport)
    && !persistedZReportId
    ? `${branchId}|${phoneShiftsSince ?? ''}`
    : null;
  useEffect(() => {
    if (!phoneShiftsKey) return undefined;
    let active = true;
    const read = async () => {
      const seq = ++phoneShiftsSeqRef.current;
      setPhoneShiftsReading(true);
      // A good read is remembered on this device: the offline cashier close
      // and a quiet store without phones rely on it (review 14/10/2026).
      const { result, lastGood } = await readUnitShiftReadinessRemembered(bridge.shifts, null, phoneShiftsSince);
      if (!active || seq !== phoneShiftsSeqRef.current) return;
      setPhoneShiftsRead({ key: phoneShiftsKey, result, lastGood });
      setPhoneShiftsReading(false);
    };
    void read();
    const intervalId = setInterval(() => { void read(); }, 30000);
    const handleShiftUpdated = () => { void read(); };
    onEvent('shift-updated', handleShiftUpdated);
    return () => {
      active = false;
      clearInterval(intervalId);
      offEvent('shift-updated', handleShiftUpdated);
    };
  }, [bridge, phoneShiftsKey, phoneShiftsReadVersion, phoneShiftsSince, reportReloadVersion]);
  const retryPhoneShifts = useCallback(() => {
    setPhoneShiftsReadVersion((current) => current + 1);
  }, []);
  type GiftCloseTextKey = Exclude<keyof typeof GIFT_CLOSE_LABELS, 'recovery' | 'errors'>;
  const giftCloseText = (key: GiftCloseTextKey): string =>
    t(`modals.zReport.giftClose.${key}`, { defaultValue: GIFT_CLOSE_LABELS[key] });
  const formatGiftMoney = (cents: number, currency?: string | null) =>
    formatCurrency(cents / 100, currency || null);
  const giftCloseRecoveryMessage = (blocker: ZReportGiftCloseBlocker | null): string => {
    if (!blocker) {
      return t('modals.zReport.giftClose.recovery.unreadable', {
        defaultValue: GIFT_CLOSE_LABELS.recovery.unreadable,
      });
    }
    const key = giftCloseRecoveryKey(blocker.code);
    return t(`modals.zReport.giftClose.recovery.${key}`, {
      staff: giftCloseStaffLabel(blocker),
      defaultValue: GIFT_CLOSE_LABELS.recovery[key],
    });
  };
  const giftCloseNotices: string[] = giftClose.state === 'unreadable'
    ? [giftCloseRecoveryMessage(null)]
    : giftClose.blockers.length > 0
      ? giftClose.blockers.map((blocker) => giftCloseRecoveryMessage(blocker))
      : giftCloseBlocksFinal
        ? [giftCloseRecoveryMessage({ code: 'unknown' })]
        : [];
  const giftCloseStatusLabel = giftClose.state === 'final'
    ? giftCloseText('proofFinal')
    : giftClose.state === 'unreadable'
      ? giftCloseText('proofUnreadable')
      : giftCloseText('proofNotFinal');
  const printUnavailableHint = !zReport
    ? undefined
    : giftCloseBlocksFinal
      ? giftCloseText('blocked')
      : !persistedZReportId
        ? t('modals.zReport.finalPrintUnavailable', { defaultValue: GIFT_CLOSE_LABELS.finalPrintUnavailable })
        : undefined;
  const summarySales = zReport?.sales || { totalOrders: 0, totalSales: 0, cashSales: 0, cardSales: 0 };
  const summaryCashDrawer: ZReportData['cashDrawer'] = zReport?.cashDrawer || {
    totalVariance: 0,
    totalCashDrops: 0,
    unreconciledCount: 0,
    openingTotal: 0,
    driverCashGiven: 0,
    driverCashReturned: 0,
  };
  const summaryExpenses: Partial<ZReportData['expenses']> = zReport?.expenses || { total: 0, items: [] };
  const liveModeLabel = isUsingLiveDefaultDate && !lockDate
    ? t('modals.zReport.liveCurrentWindow')
    : t('modals.zReport.historicalPreview');
  // Round 322: the working day reads as a friendly, localized date in the header (not a raw ISO string),
  // with a small chip telling the cashier whether it is the live current day or a past day they picked.
  // Round 351 (live QA): the chip MUST be derived from the SAME date shown in the header
  // (resolvedBusinessDate) compared to the terminal-local today -- NOT from isUsingLiveDefaultDate. When the
  // report payload returns a different (past) date than the live-default selectedDate, the chip would otherwise
  // say "Today" for a past business day. It now says "Today" only when the displayed date is valid and equals
  // today; a returned past zReport.date shows "Past day" even if isUsingLiveDefaultDate is true.
  const businessDateValue = parseLocalDateString(resolvedBusinessDate);
  const isBusinessDateValid = !Number.isNaN(businessDateValue.getTime());
  const localToday = toLocalDateString(new Date());
  const isLiveDay = !lockDate && isBusinessDateValid && resolvedBusinessDate === localToday;
  // Founder 31/10: the day runs from the first check-in to the Z, not to midnight. The live report of a
  // day that began before today is still the open day -- never «Past day», and never «Today» either.
  const isOpenPastDay = !isLiveDay && !lockDate && isUsingLiveDefaultDate && isBusinessDateValid && resolvedBusinessDate < localToday;
  const friendlyBusinessDate = !isBusinessDateValid
    ? resolvedBusinessDate
    : formatDate(businessDateValue, { weekday: 'long', day: 'numeric', month: 'long', year: 'numeric' });

  const getRoleBadgeClasses = (role?: string) => {
    switch (String(role || '').toLowerCase()) {
      case 'driver':
        return 'border-(--modal-glass-card-border) liquid-glass-modal-text-muted';
      case 'cashier':
      case 'manager':
      case 'server':
      case 'waiter':
        return 'border-(--modal-glass-card-border) liquid-glass-modal-text-muted';
      default:
        return 'border-(--modal-glass-card-border) liquid-glass-modal-text-muted';
    }
  };

  const getShiftStatusBadgeClasses = (status?: string) => {
    switch (String(status || '').toLowerCase()) {
      case 'active':
        return 'border-(--modal-glass-card-border) text-emerald-800 dark:text-emerald-100';
      case 'closed':
        return 'border-(--modal-glass-card-border) liquid-glass-modal-text-muted';
      default:
        return 'border-(--modal-glass-card-border) text-amber-800 dark:text-amber-100';
    }
  };

  const getHandoverBadgeClasses = (handover: ZReportPhoneShiftHandover | null) => {
    switch (handover) {
      case 'received':
        return 'border-(--modal-glass-card-border) text-emerald-800 dark:text-emerald-100';
      case 'pending':
      case 'not_counted':
        return 'border-(--modal-glass-card-border) text-amber-800 dark:text-amber-100';
      default:
        return 'border-(--modal-glass-card-border) liquid-glass-modal-text-muted';
    }
  };

  const formatShiftStatus = (staff: any) => {
    const status = String(staff?.shiftStatus || (staff?.checkOut ? 'closed' : 'active')).toLowerCase();
    if (status === 'active') {
      return t('common.status.active', { defaultValue: 'Active' });
    }
    if (status === 'closed') {
      return t('modals.zReport.closed', { defaultValue: 'Closed' });
    }
    return status || '—';
  };

  const toFiniteNumberOrNull = (value: unknown): number | null => {
    if (value === null || value === undefined || value === '') return null;
    const numeric = Number(value);
    return Number.isFinite(numeric) ? numeric : null;
  };

  const resolveStaffReturnAmount = (staff: any): number => {
    const candidates = [
      staff?.driver?.cashToReturn,
      staff?.returnedToDrawerAmount,
      staff?.drawer?.expected,
    ];
    for (const candidate of candidates) {
      const numeric = toFiniteNumberOrNull(candidate);
      if (numeric !== null) return numeric;
    }
    return 0;
  };

  const resolveDrawerExpectedAmount = (drawer: any): number => {
    const explicit = toFiniteNumberOrNull(drawer?.expected);
    if (explicit !== null) return explicit;
    return (
      Number(drawer?.opening || 0) +
      Number(drawer?.cashSales || 0) -
      Number(drawer?.refunds || 0) -
      Number(drawer?.drops || 0) -
      Number(drawer?.staffPayments || 0) -
      Number(drawer?.driverCashGiven || 0) +
      Number(drawer?.driverCashReturned || 0)
    );
  };

  const getDrawerStatusBadge = (drawer: any) => {
    if (drawer?.reconciled) {
      return {
        label: t('modals.zReport.reconciled'),
        className: 'border-(--modal-glass-card-border) text-emerald-800 dark:text-emerald-100',
      };
    }
    if (!drawer?.closedAt) {
      return {
        label: t('common.status.active', { defaultValue: 'Active' }),
        className: 'border-(--modal-glass-card-border) liquid-glass-modal-text-muted',
      };
    }
    return {
      label: t('modals.zReport.needsAttention'),
      className: 'border-(--modal-glass-card-border) text-amber-800 dark:text-amber-100',
    };
  };

  const orderTypeFilterOptions = [
    { value: 'all' as const, label: t('modals.zReport.filters.allTypes') },
    ...(reportSections.delivery ? [{ value: 'delivery' as const, label: t('modals.zReport.filters.delivery') }] : []),
    { value: 'dine-in' as const, label: t('modals.zReport.filters.dineIn') },
    { value: 'pickup' as const, label: t('modals.zReport.filters.pickup') },
    // «Υπηρεσίες»: its own chip, shown only on a day with service sales (like its Z line), so other Zs look unchanged.
    ...(dayOrderDetails.some((order) => order?.orderType === 'service')
      ? [{ value: 'service' as const, label: t('modals.zReport.orderTypes.services') }]
      : []),
  ];

  const paymentMethodFilterOptions = [
    { value: 'all' as const, label: t('modals.zReport.filters.allPayments') },
    { value: 'cash' as const, label: t('modals.zReport.filters.cash') },
    { value: 'card' as const, label: t('modals.zReport.filters.card') },
    ...(reportSections.twint ? [{ value: 'twint' as const, label: 'TWINT' }] : []),
    { value: 'platform' as const, label: t('modals.zReport.filters.platform') },
  ];

  const handleRefreshReport = useCallback(() => {
    setSubmitResult(null);
    setError(null);
    setReportReloadVersion((current) => current + 1);
  }, []);

  // Both exports open the picker of stored Zs (founder, 14/10/2026: the Z export is based on
  // the Z's real data). The open day's live preview is offered there only as a provisional file.
  const handleExportReport = useCallback(() => {
    setExportDialogIntent('report');
  }, []);

  const handleExportOrdersReport = useCallback(() => {
    setExportDialogIntent('orders');
  }, []);

  const handlePrintReport = useCallback(async () => {
    // Final print only reprints the persisted z_reports row (native verifies it exists). There is no
    // renderer snapshot print: a preview without a stored id, or with unconfirmed gift proof, cannot print.
    if (!zReport || !persistedZReportId || giftCloseBlocksFinal) return;
    const statusScope = statusScopeRef.current;
    setPrinting(true);
    try {
      const result = await bridge.reports.printZReport({
        zReportId: persistedZReportId,
        terminalName: typeof zReport.terminalName === 'string' ? zReport.terminalName : undefined,
      });
      if (result?.success === false) {
        // The catch below wraps this reason in "Print failed: {{error}}"; using that
        // same key here would print the sentence twice.
        throw new Error(result?.error || t('modals.zReport.printNotQueued', 'the printer did not take it'));
      }
      if (statusScopeRef.current !== statusScope) return;
      setSubmitResult(t('modals.zReport.printQueued', 'Z-Report print queued'));
    } catch (err) {
      console.error('[ZReportModal] Z-Report print error:', err);
      if (statusScopeRef.current !== statusScope) return;
      setSubmitResult(
        t('modals.zReport.printFailed', {
          defaultValue: `Print failed: ${err instanceof Error ? err.message : 'unknown error'}`,
          error: err instanceof Error ? err.message : 'unknown error',
        }),
      );
    } finally {
      if (statusScopeRef.current === statusScope) setPrinting(false);
    }
  }, [bridge, giftCloseBlocksFinal, persistedZReportId, t, zReport]);

  // A phone, named for the cashier: a deactivated or removed phone says so.
  const describePhone = useCallback((shift: Pick<UnitShift, 'terminal_name' | 'terminal_id' | 'terminal_active'>) => {
    const phoneState = unitShiftPhoneState(shift);
    if (phoneState === 'active') return unitShiftPhoneLabel(shift);
    const marker = phoneState === 'deactivated'
      ? t('phoneShifts.phoneDeactivated', { defaultValue: 'phone deactivated' })
      : t('phoneShifts.phoneRemoved', { defaultValue: 'phone removed' });
    return `${unitShiftPhoneLabel(shift)} (${marker})`;
  }, [t]);
  // An open phone shift: staff · role · phone · check-in time.
  const describeOpenPhoneShift = useCallback((shift: UnitShift) => [
    unitShiftStaffLabel(shift),
    shift.role_type ? translateRoleName(t, shift.role_type) : null,
    describePhone(shift),
    shift.check_in_time
      ? t('phoneShifts.checkedInAt', {
        time: formatTime(shift.check_in_time, { hour: '2-digit', minute: '2-digit' }),
        defaultValue: 'checked in {{time}}',
      })
      : null,
  ].filter(Boolean).join(' · '), [describePhone, t]);

  // The native Z stage refused over phone shifts (founder rule 13/10/2026):
  // name them in the store's language, never the server's English text, hold
  // the commit on the named list at once, and read the report and the phone
  // shifts again (a fresh preview also moves a live window's end to now).
  const applyUnitShiftsRefusal = useCallback((refusal: UnitShiftsZRefusal) => {
    if (refusal.kind === 'open') {
      const hint = refusalWorkCardHintKey(refusal, workCard.data?.enabled === true);
      setSubmitResult((refusal.openShifts.length > 0
        ? t('modals.zReport.phoneShifts.refusedOpen', {
          shifts: refusal.openShifts.map(describeOpenPhoneShift).join('; '),
          defaultValue:
            'The day was not closed: phone shifts are still open: {{shifts}}. Close each one on the phone, or from Staff on this register.',
        })
        : t('modals.zReport.phoneShifts.refusedOpenUnnamed', {
          defaultValue:
            'The day was not closed: a phone shift is still open. Close it on the phone, or from Staff on this register.',
        })) + (hint ? `\n${t(hint)}` : ''));
    } else {
      setSubmitResult(t('modals.zReport.phoneShifts.refusedUnavailable', {
        defaultValue:
          'The day was not closed: the phone shifts could not be checked. Check the connection and try again.',
      }));
    }
    const key = phoneShiftsKey;
    if (key && (refusal.kind === 'unavailable' || refusal.openShifts.length > 0)) {
      setPhoneShiftsRead((current) => {
        if (refusal.kind === 'unavailable') {
          return {
            key,
            result: { kind: 'unavailable', status: null, code: 'Z_REPORT_UNIT_SHIFTS_UNAVAILABLE', error: refusal.error ?? 'unavailable' },
          };
        }
        const base = current?.key === key && current.result.kind === 'ready' ? current.result.readiness : null;
        return {
          key,
          result: {
            kind: 'ready',
            readiness: {
              mainTerminalId: base?.mainTerminalId ?? null,
              checkedAt: base?.checkedAt ?? null,
              since: base?.since ?? null,
              openShifts: refusal.openShifts,
              closedShifts: base?.closedShifts ?? [],
              pendingReturns: base?.pendingReturns ?? [],
              terminals: base?.terminals ?? [],
            },
          },
        };
      });
    }
    setReportReloadVersion((current) => current + 1);
  }, [describeOpenPhoneShift, phoneShiftsKey, t, workCard.data?.enabled]);

  const rememberSyncBlocker = (failure: unknown) => {
    if (!extractSyncCloseoutPayload(failure)) return;
    setSyncBlocker(formatOperatorFacingError(failure, t('modals.zReport.syncNeedsRetry'), t));
  };

  const handleSubmitReport = async () => {
    // Unconfirmed gift card proof keeps the day open; native refuses it too, so never bypass that.
    if (giftCloseBlocksFinal) return;
    const statusScope = statusScopeRef.current;
    setSubmitResult(null);
    setPaymentBlockers([]);
    setSubmitting(true);
    try {
      console.log('[ZReportModal] Starting Z-Report submission...', { branchId, date: selectedDate });
      const res: LocalCloseAwareSubmitResponse = await bridge.reports.submitZReport({ branchId, date: selectedDate });
      const isInitiatingScope = statusScopeRef.current === statusScope;

      // The fiscal close-day guard refuses with a code + parameters; the
      // operator reads it in the store's language, never the native English
      // fallback (29/09/2026). The reload shows the queued receipts.
      const fiscalCloseMessage = formatFiscalCloseBlockedError(res, t, formatFiscalBusinessDay);
      if (fiscalCloseMessage) {
        console.warn('[ZReportModal] Z-Report held by queued fiscal receipts:', res);
        setSubmitResult(fiscalCloseMessage);
        setReportReloadVersion((current) => current + 1);
        return;
      }

      const unitShiftsRefusal = extractUnitShiftsZRefusal(res);
      if (unitShiftsRefusal) {
        console.warn('[ZReportModal] Z-Report held by phone shifts:', res);
        if (isInitiatingScope) applyUnitShiftsRefusal(unitShiftsRefusal);
        return;
      }

      if (res?.success === false) {
        if (!isInitiatingScope) return;
        if (requiresRepairEvidence(res)) {
          setActiveTab('review');
          setSubmitResult(t('repairs.money.replayPending'));
          setReportReloadVersion(current => current + 1);
          return;
        }
        rememberSyncBlocker(res);
        const paymentIntegrityPayload = extractPaymentIntegrityPayload(res);
        setPaymentBlockers(paymentIntegrityPayload?.blockers || []);
        const giftCloseError = classifyGiftCloseFinalizationError(res);
        const errorMessage = giftCloseError
          ? t(`modals.zReport.giftClose.errors.${giftCloseError}`, {
            defaultValue: GIFT_CLOSE_LABELS.errors[giftCloseError],
          })
          : formatOperatorFacingError(
            res,
            res?.error || res?.message || t('modals.zReport.unknownError'),
            t,
          );
        console.error('[ZReportModal] IPC error response:', { error: errorMessage, fullResponse: res });
        setSubmitResult(t('modals.zReport.submitFailed', { error: errorMessage }));
        return;
      }

      if (res?.success && res?.localDayClosed) {
        if (isInitiatingScope) setPaymentBlockers([]);
        console.log('[ZReportModal] Z-Report submitted successfully:', {
          id: res?.zReportId,
          cleanup: res?.cleanup,
          syncState: res?.syncState,
        });

        // Offline week (founder 21/10/2026): without a connection the day
        // closes on this till and its Z is sent once the server is back.
        const closedLocally = res?.localClose === true;
        const successMessage = closedLocally
          ? t('zReportOffline.localCloseDone', {
            date: res?.reportDate || selectedDate,
            defaultValue:
              'The day of {{date}} is closed on this till without a connection. Its Z is sent to the server once the connection is back; nothing is lost. You can start the next day.',
          })
          : res?.syncState === 'applied'
            ? t('modals.zReport.submitSuccessSynced')
            : isPendingLocalSubmit
              ? t('modals.zReport.pendingLocalSubmitQueued')
              : t('modals.zReport.submitSuccessQueued');
        // The day is closed either way; only the visible message stays bound to the initiating report.
        if (isInitiatingScope) setSubmitResult(successMessage);

        try { await bridge.auth.logout(); } catch { }
        try { clearBusinessDayStorage(); } catch { }
        try { clearShift(); } catch { }

        // A local close gets time to be read before the day restarts.
        setTimeout(() => { window.location.reload(); }, closedLocally ? LOCAL_CLOSE_RELOAD_DELAY_MS : 900);
      } else {
        if (!isInitiatingScope) return;
        const errorMessage = formatOperatorFacingError(
          res,
          res?.error || res?.message || t('modals.zReport.unknownError'),
          t,
        );
        console.error('[ZReportModal] Unexpected response format:', res);
        setSubmitResult(t('modals.zReport.submitFailed', { error: errorMessage }));
      }
    } catch (e: unknown) {
      console.error('[ZReportModal] Submit error caught:', e);
      if (statusScopeRef.current !== statusScope) return;
      if (requiresRepairEvidence(e)) {
        setActiveTab('review');
        setSubmitResult(t('repairs.money.replayPending'));
        setReportReloadVersion(current => current + 1);
        return;
      }
      rememberSyncBlocker(e);
      const fiscalCloseMessage = formatFiscalCloseBlockedError(e, t, formatFiscalBusinessDay);
      if (fiscalCloseMessage) {
        setSubmitResult(fiscalCloseMessage);
        setReportReloadVersion((current) => current + 1);
        return;
      }
      const unitShiftsRefusal = extractUnitShiftsZRefusal(e);
      if (unitShiftsRefusal) {
        applyUnitShiftsRefusal(unitShiftsRefusal);
        return;
      }
      const paymentIntegrityPayload = extractPaymentIntegrityPayload(e);
      setPaymentBlockers(paymentIntegrityPayload?.blockers || []);
      const giftCloseError = classifyGiftCloseFinalizationError(e);
      const errorMessage = giftCloseError
        ? t(`modals.zReport.giftClose.errors.${giftCloseError}`, {
          defaultValue: GIFT_CLOSE_LABELS.errors[giftCloseError],
        })
        : extractErrorMessage(
          e,
          t('modals.zReport.submissionFailed'),
          t,
        );
      setSubmitResult(t('modals.zReport.submitFailed', { error: errorMessage }));
    } finally {
      if (statusScopeRef.current === statusScope) setSubmitting(false);
    }
  };

  // "Send the fiscal receipts again": reset the queued fiscal rows' backoff
  // and run the queue now, then re-read the report. Scheduling a retry is not
  // proof of anything: the row stays listed until a fresh read shows it gone.
  const handleRetryFiscalQueue = useCallback(async () => {
    setRetryingFiscalQueue(true);
    setSubmitResult(null);
    try {
      const syncQueue = getSyncQueueBridge();
      await syncQueue.retryModule('fiscal');
      try {
        await syncQueue.processQueue();
      } catch (processError) {
        // The background sync keeps trying; the re-read below reports what is left.
        console.warn('[ZReportModal] Fiscal queue run after retry failed:', processError);
      }
      setSubmitResult(
        t('modals.zReport.fiscalQueue.retryRequested', {
          defaultValue: 'Sending the fiscal submissions again. The list updates once they are accepted.',
        }),
      );
    } catch (e: unknown) {
      setSubmitResult(
        t('modals.zReport.fiscalQueue.retryFailed', {
          error: extractErrorMessage(e, t('modals.zReport.unknownError'), t),
          defaultValue: 'Could not send the fiscal submissions again: {{error}}',
        }),
      );
    } finally {
      setRetryingFiscalQueue(false);
      setReportReloadVersion((current) => current + 1);
    }
  }, [t]);

  // Reconciliation from the report itself (1.4.114+). Until now the modal only
  // learned about payment-integrity breaks when a SUBMIT was rejected, so a
  // preview of a broken day looked perfectly healthy — the founder's Z showed
  // order-level €1.636,16 against payment-level €1.105,73 with a green check
  // list. The builder now ships its findings with the report, so the break is
  // visible before anyone presses «Κλείσιμο».
  const integrity = zReport?.integrity;
  const reviewReasons = useMemo(() => (
    Array.isArray(integrity?.findingsByReason) ? integrity.findingsByReason : []
  ).map((reason) => ({
    ...reason,
    label: /^[a-z0-9_]+$/.test(reason.reasonCode)
      ? t(`modals.zReport.reconciliationReason.${reason.reasonCode}`, { defaultValue: '' })
      : '',
  })), [integrity?.findingsByReason, t]);
  const reportedReviewReasons = useRef(new Set<string>());
  const reportedReviewSources = useRef(new Set<string>());

  useEffect(() => {
    const sources = Array.isArray(integrity?.unclassifiedPlatforms) ? integrity.unclassifiedPlatforms : [];
    const reconciliationVisible = isOpen && activeTab === 'review' && integrity && (
      integrity.blockingFindings > 0
      || Math.abs(integrity.unexplainedDifference ?? integrity.difference ?? 0) >= 0.01
      || (integrity.refundedOrders?.orders ?? 0) > 0
      || (integrity.carriedOverFromClosedDays?.orders ?? 0) > 0
      || sources.length > 0
    );
    if (!reconciliationVisible) {
      reportedReviewReasons.current.clear();
      reportedReviewSources.current.clear();
      return;
    }
    const currentReasons = new Set(reviewReasons.filter(({ label }) => !label).map(({ reasonCode }) => reasonCode));
    const currentSources = new Set(sources.map(({ source }) => source));
    for (const reasonCode of currentReasons) {
      if (!reportedReviewReasons.current.has(reasonCode)) {
        console.warn('[ZReportModal] Missing localized Review reason:', reasonCode);
      }
    }
    for (const source of currentSources) {
      if (!reportedReviewSources.current.has(source)) {
        console.warn('[ZReportModal] Unclassified order source in Review:', source);
      }
    }
    reportedReviewReasons.current = currentReasons;
    reportedReviewSources.current = currentSources;
  }, [activeTab, integrity, isOpen, reviewReasons]);

  const integrityFindings = useMemo(
    () => (Array.isArray(integrity?.findings) ? integrity.findings : []),
    [integrity],
  );
  // Submit-time rejections and preview findings describe the same orders;
  // merge on orderId + reasonCode (+ the set-aside payment, one blocker each)
  // so a rejected submit does not double-list.
  const effectivePaymentBlockers = useMemo(() => {
    const merged = new Map<string, UnsettledPaymentBlocker>();
    for (const blocker of [...integrityFindings, ...paymentBlockers]) {
      if (!blocker?.orderId) continue;
      merged.set(paymentBlockerKey(blocker), blocker);
    }
    return [...merged.values()];
  }, [integrityFindings, paymentBlockers]);
  const blockingPaymentIssues = useMemo(
    () => effectivePaymentBlockers.filter((blocker) => blocker.severity !== 'warning'),
    [effectivePaymentBlockers],
  );

  const paymentBlockerByOrderId = new Map(effectivePaymentBlockers.map((blocker) => [blocker.orderId, blocker]));
  const reportOrderNumber = (order: ZReportDayOrder) => {
    const blocker = paymentBlockerByOrderId.get(order.id);
    return (blocker ? getPaymentBlockerOrderNumber(blocker) : '') || formatGridOrderNumber({
      ...order,
      orderNumber: order.orderNumber === order.id ? undefined : order.orderNumber,
    });
  };

  const closeoutDrawerVariance = summaryCashDrawer.totalVariance ?? 0;
  const closeoutUnreconciledDrawers = summaryCashDrawer.unreconciledCount ?? 0;
  const closeoutPendingExpenses = summaryExpenses.pendingCount ?? 0;
  const needsDriverCheckout = (zReport?.driverEarnings?.unsettledCount ?? 0) > 0;
  const unsettledDriverNames = (zReport?.driverEarnings?.breakdown ?? [])
    .filter((driver) => driver.unsettled && driver.name && driver.name !== driver.driverId)
    .map((driver) => driver.name);
  const closeoutHasVariance = Math.abs(closeoutDrawerVariance) >= 0.01;
  const activeShiftCount = staffReportsSorted.filter((staff) => !staff.checkOut && staff.shiftStatus !== 'closed').length;
  const closedShiftCount = staffReportsSorted.filter((staff) => Boolean(staff.checkOut) || staff.shiftStatus === 'closed').length;
  const totalShiftCount = zReport?.shiftCount ?? zReport?.shifts?.total ?? staffReportsSorted.length;
  const driverCount = zReport?.driverEarnings?.breakdown?.length ?? zReport?.shifts?.driver ?? 0;
  const completedDeliveries = zReport?.driverEarnings?.completedDeliveries ?? zReport?.driverEarnings?.totalDeliveries ?? 0;
  const hasActiveStaffShifts = activeShiftCount > 0;
  const cashDrawerBlocksCloseout = !hasActiveStaffShifts && (closeoutUnreconciledDrawers > 0 || closeoutHasVariance);
  // Fiscal receipts of this window still queued under an active (or unknown)
  // plugin hold the Z, exactly as the native guard will at submit. A branch
  // the server reports as fiscally inactive is never held (29/09/2026).
  const fiscalQueue = resolveFiscalQueue(zReport);
  const fiscalQueueBlocking = Boolean(fiscalQueue?.blocking) && (fiscalQueue?.count ?? 0) > 0;
  const fiscalQueueCount = fiscalQueueBlocking ? fiscalQueue?.count ?? 0 : 0;
  const fiscalQueueDate = fiscalQueue?.reportDate ? formatFiscalBusinessDay(fiscalQueue.reportDate) : '';
  // Phone shifts (founder rule 13/10/2026). Not read yet for this window:
  // pending, never ready. Unavailable: blocking, never "none open". A frozen
  // (issued) Z window counts only the phone shifts that checked in by its
  // cutoff, as the native Z stage does; a live window counts every one.
  // Unsupported (old server, not a Main): no check, as natively.
  const phoneShiftsResult = phoneShiftsKey && phoneShiftsRead?.key === phoneShiftsKey
    ? phoneShiftsRead.result
    : null;
  const phoneShiftsReadiness = phoneShiftsResult?.kind === 'ready' ? phoneShiftsResult.readiness : null;
  const phoneShiftsCutoffMs = frozenZCutoffMs({
    lockDate,
    periodEnd: resolvedPeriod.end,
    receivedAt: zReportReceivedAt,
  });
  const phoneShiftsLastGood = phoneShiftsKey && phoneShiftsRead?.key === phoneShiftsKey
    ? phoneShiftsRead.lastGood?.readiness ?? null
    : null;
  const rememberedOpen = databaseUnavailable && phoneShiftsResult?.kind === 'unavailable'
    ? phoneShiftsLastGood?.openShifts : undefined;
  const openPhoneShifts = (phoneShiftsReadiness?.openShifts ?? rememberedOpen ?? [])
    .filter((shift) => unitShiftHoldsZ(shift, phoneShiftsCutoffMs));
  const pendingPhoneReturns = phoneShiftsReadiness?.pendingReturns ?? [];
  // Phone staff for the Staff tab: the live window lists the phone shifts
  // that closed OR were received in it (re-review 15/10/2026), a stored Z
  // the ones it reported.
  const phoneShiftsWindowStartMs = phoneShiftsSince ? Date.parse(phoneShiftsSince) : Number.NaN;
  const phoneShiftStaffRows: PhoneShiftStaffRow[] = phoneShiftsKey
    ? (phoneShiftsReadiness?.closedShifts ?? [])
      .filter((shift) => closedShiftInZWindow(
        shift,
        Number.isFinite(phoneShiftsWindowStartMs) ? phoneShiftsWindowStartMs : null,
        phoneShiftsCutoffMs,
      ))
      .map(phoneShiftRowFromReadiness)
    : (zReport?.phoneShifts ?? []).map(phoneShiftRowFromStoredZ);
  const phoneShiftsChecking = Boolean(phoneShiftsKey) && !phoneShiftsResult;
  // A unit without phones (a kiosk is not one) and nothing open or pending
  // shows no phone row at all (review 14/10/2026). When the read fails, the
  // last good read decides that; the native Z stage still checks at commit.
  const phoneShiftsQuietWithoutPhones = Boolean(phoneShiftsLastGood)
    && !unitHasPhones(phoneShiftsLastGood!)
    && unitIsQuiet(phoneShiftsLastGood!);
  const phoneShiftsUnavailable = phoneShiftsResult?.kind === 'unavailable' && !phoneShiftsQuietWithoutPhones;
  const phoneShiftsBlockCloseout = (phoneShiftsUnavailable && !databaseUnavailable) || openPhoneShifts.length > 0;
  const repairChecks = zReport?.repairHandChecks ?? [];
  const repairPending = Boolean(zReport?.repairReplayPending);
  const closeoutIssueCount =
    repairChecks.length + Number(repairPending) +
    blockingPaymentIssues.length +
    (syncBlocker ? 1 : 0) +
    (fiscalQueueBlocking ? 1 : 0) +
    (phoneShiftsBlockCloseout ? 1 : 0) +
    (pendingPhoneReturns.length > 0 ? 1 : 0) +
    (hasActiveStaffShifts ? 1 : 0) +
    (cashDrawerBlocksCloseout ? closeoutUnreconciledDrawers : 0) +
    closeoutPendingExpenses +
    (needsDriverCheckout ? 1 : 0) +
    (cashDrawerBlocksCloseout && closeoutHasVariance ? 1 : 0) +
    (showMainTerminalWarning ? 1 : 0) +
    (giftCloseBlocksFinal ? 1 : 0) +
    (error ? 1 : 0);
  const closeoutReady = Boolean(zReport) && !loading && !phoneShiftsChecking && closeoutIssueCount === 0;
  const closeoutHasHardSubmitBlocker =
    repairChecks.length > 0 || repairPending ||
    !Boolean(zReport) ||
    lockedTerminal ||
    loading ||
    Boolean(error) ||
    fiscalQueueBlocking ||
    giftCloseBlocksFinal ||
    phoneShiftsChecking ||
    phoneShiftsBlockCloseout ||
    hasActiveStaffShifts ||
    (cashDrawerBlocksCloseout && closeoutUnreconciledDrawers > 0) ||
    Boolean(syncBlocker) ||
    blockingPaymentIssues.length > 0;
  const closeoutNeedsCashierCheckout =
    !loading &&
    !syncBlocker &&
    !closeoutReady &&
    cashDrawerBlocksCloseout &&
    !closeoutHasVariance &&
    blockingPaymentIssues.length === 0 &&
    !fiscalQueueBlocking &&
    !phoneShiftsChecking &&
    !phoneShiftsBlockCloseout &&
    pendingPhoneReturns.length === 0 &&
    closeoutPendingExpenses === 0 &&
    !needsDriverCheckout &&
    !showMainTerminalWarning &&
    !giftCloseBlocksFinal &&
    !error;
  const closeoutNeedsStaffCheckout =
    !loading &&
    !syncBlocker &&
    !closeoutReady &&
    hasActiveStaffShifts &&
    blockingPaymentIssues.length === 0 &&
    !fiscalQueueBlocking &&
    !phoneShiftsChecking &&
    !phoneShiftsBlockCloseout &&
    pendingPhoneReturns.length === 0 &&
    closeoutPendingExpenses === 0 &&
    !needsDriverCheckout &&
    !showMainTerminalWarning &&
    !giftCloseBlocksFinal &&
    !error;
  const closeoutStatusLabel = loading
    ? t('modals.zReport.closeoutLoading')
    : serverReachable === false
      ? t('zReportOffline.status', { defaultValue: 'No connection: the day closes once it is back' })
    : closeoutReady
      ? t('modals.zReport.readyToClose')
      // Nothing else to fix while the phone shifts are still being read.
      : phoneShiftsChecking && closeoutIssueCount === 0
        ? t('modals.zReport.closeoutLoading')
      : closeoutNeedsStaffCheckout
        ? t('modals.zReport.allStaffCheckoutTitle')
        : closeoutNeedsCashierCheckout
        ? t('modals.zReport.clarity.cashDrawerCheckoutAction', { defaultValue: 'Close cashier shift' })
        : t('modals.zReport.needsAttention');

  // Round 323: a zero-variance unreconciled drawer is NOT a money discrepancy -- it just means the cashier
  // has not finished checkout/reconciliation yet. Split the cash-drawer copy so that case reads as a calm
  // "cashier checkout needed" instead of a scary variance warning. Blocking + counts are unchanged.
  const cashDrawerNeedsAttention = cashDrawerBlocksCloseout;
  const closeoutChecklistItems: Array<{
    key: string;
    label: string;
    description: string;
    state: CloseoutChecklistState;
    actionLabel?: string;
    /** One line per thing the row names (an open phone shift, a till to receive). */
    details?: string[];
  }> = [
    {
      key: 'sync',
      label: t('modals.zReport.adminSync'),
      description: loading
        ? t('modals.zReport.syncChecking')
        : serverReachable === false
          ? t('zReportOffline.checklist', {
            defaultValue: 'No connection to the server. Keep selling; close the day once the connection is back.',
          })
          : error
            ? t('modals.zReport.syncNeedsRetry')
            : syncBlocker ?? t('modals.zReport.syncReady'),
      state: loading ? 'pending' : serverReachable === false || error || syncBlocker ? 'error' : 'ready',
    },
    {
      key: 'payments',
      label: t('modals.zReport.paymentsCaptured'),
      description: blockingPaymentIssues.length > 0
        ? t('modals.zReport.paymentsNeedAction', { count: blockingPaymentIssues.length })
        : t('modals.zReport.paymentsReady'),
      state: blockingPaymentIssues.length > 0 ? 'error' : 'ready',
    },
    // Only when receipts are actually waiting: a store without a fiscal
    // plugin never sees a fiscal row in its checklist.
    ...(fiscalQueueBlocking
      ? [
        {
          key: 'fiscal',
          label: t('modals.zReport.fiscalQueue.label', { defaultValue: 'Fiscal submissions' }),
          description: fiscalQueueDate
            ? t('modals.zReport.fiscalQueue.pending', {
              count: fiscalQueueCount,
              date: fiscalQueueDate,
              defaultValue:
                '{{count}} fiscal submission(s) of {{date}} have not reached the fiscal service yet. You can keep selling; the day closes once they are sent.',
            })
            : t('modals.zReport.fiscalQueue.pendingNoDate', {
              count: fiscalQueueCount,
              defaultValue:
                '{{count}} fiscal submission(s) have not reached the fiscal service yet. You can keep selling; the day closes once they are sent.',
            }),
          state: 'error' as CloseoutChecklistState,
          actionLabel: t('modals.zReport.fiscalQueue.retryAction', { defaultValue: 'Send again' }),
        },
      ]
      : []),
    ...(giftClose.state === 'none'
      ? []
      : [{
        key: 'gift-close',
        label: giftCloseText('title'),
        // Unconfirmed or unreadable gift card proof is a hard blocker with a concrete next step.
        description: giftCloseBlocksFinal
          ? [...giftCloseNotices.slice(0, 1), giftCloseText('blocked')].join(' ')
          : t('modals.zReport.giftClose.checklistFinal', {
            amount: formatGiftMoney(giftCloseDrawer?.giftLiabilityCashCents ?? 0, giftClose.currency),
            defaultValue: GIFT_CLOSE_LABELS.checklistFinal,
          }),
        state: (giftCloseBlocksFinal ? 'error' : 'ready') as CloseoutChecklistState,
      }]),
    // Phones hand over to the Main (founder rule 13/10/2026): every open
    // phone shift is named and holds the Z. No row where the check does not
    // apply (a stored or past day, an old server, a till that is not a Main).
    ...(phoneShiftsKey && phoneShiftsResult?.kind !== 'unsupported' && !phoneShiftsQuietWithoutPhones
      ? [{
        key: 'phone-shifts',
        label: t('phoneShifts.title', { defaultValue: 'Phone shifts' }),
        description: phoneShiftsChecking
          ? t('modals.zReport.phoneShifts.checking', { defaultValue: 'Checking the phone shifts…' })
          : phoneShiftsUnavailable
            ? t('phoneShifts.unavailable', {
              defaultValue: 'Phone shifts could not be checked. Check the connection and try again.',
            })
            : openPhoneShifts.length > 0
              ? t('modals.zReport.phoneShifts.openDescription', {
                count: openPhoneShifts.length,
                defaultValue: openPhoneShifts.length === 1
                  ? '{{count}} phone shift is still open. Close it before closing the day.'
                  : '{{count}} phone shifts are still open. Close them before closing the day.',
              })
              : t('modals.zReport.phoneShifts.noneOpen', { defaultValue: 'No phone shift is open.' }),
        state: (phoneShiftsChecking
          ? 'pending'
          : phoneShiftsBlockCloseout ? 'error' : 'ready') as CloseoutChecklistState,
        actionLabel: openPhoneShifts.length > 0
          ? t('modals.zReport.phoneShifts.closeAction', {
            defaultValue: 'Close it on the phone, or from Staff on this register',
          })
          : undefined,
        details: [...openPhoneShifts.map(describeOpenPhoneShift), ...(workCardOpenShiftsHintKey(workCard.data?.enabled === true, openPhoneShifts.length > 0) ? [t('workCard.zHint')] : [])],
      }]
      : []),
    // Closed phone tills whose cash this register has not taken yet: a
    // warning, never a blocker. The server keeps listing them (31 days).
    ...(pendingPhoneReturns.length > 0
      ? [{
        key: 'phone-returns',
        label: t('modals.zReport.phoneShifts.pendingReturnsTitle', { defaultValue: 'Phone cash to receive' }),
        description: t('modals.zReport.phoneShifts.pendingReturnsDescription', {
          defaultValue:
            'Closed phone tills whose cash this register has not received yet. Receive it here; until then it stays listed, also the next day.',
        }),
        state: 'warning' as CloseoutChecklistState,
        details: pendingPhoneReturns.map((entry) => t('modals.zReport.phoneShifts.returnLine', {
          staff: unitShiftStaffLabel(entry),
          phone: describePhone(entry),
          amount: formatCurrency(unitShiftCashToReceive(entry), phoneShiftCurrency(entry.currency, reportCurrency)),
          defaultValue: '{{staff}} · {{phone}} · to receive {{amount}}',
        })),
      }]
      : []),
    {
      key: 'cash-drawer',
      label: t('modals.zReport.cashDrawer'),
      // Three calm cases: (1) variance present -> money review wording with the amount; (2) both
      // unreconciled AND variance -> short checkout + variance line; (3) unreconciled with zero variance
      // -> plain "the cashier just needs to finish checkout", NOT a discrepancy warning.
      description: !cashDrawerNeedsAttention
        ? t('modals.zReport.cashDrawerReady')
        : closeoutHasVariance
          ? (closeoutUnreconciledDrawers > 0
            ? t('modals.zReport.cashDrawerCheckoutAndVariance', { variance: formatMoney(closeoutDrawerVariance) })
            : t('modals.zReport.cashDrawerNeedsReview', { variance: formatMoney(closeoutDrawerVariance) }))
          : t('modals.zReport.cashDrawerCheckoutNeeded'),
      // Zero-variance unresolved drawers want a calm "checkout" action; a real variance wants "reconcile".
      // Either way the state stays amber/warning -- never a red money/sync error.
      actionLabel: cashDrawerNeedsAttention
        ? (closeoutHasVariance
          ? t('modals.zReport.clarity.cashDrawerReconcileAction', { defaultValue: 'Reconcile drawer' })
          : t('modals.zReport.clarity.cashDrawerCheckoutAction', { defaultValue: 'Close cashier shift' }))
        : undefined,
      state: cashDrawerNeedsAttention ? 'warning' : 'ready',
    },
    {
      key: 'expenses',
      label: t('modals.zReport.expenses'),
      description: closeoutPendingExpenses > 0
        ? t('modals.zReport.expensesNeedReview', { count: closeoutPendingExpenses })
        : t('modals.zReport.expensesReady'),
      state: closeoutPendingExpenses > 0 ? 'warning' : 'ready',
    },
    ...(needsDriverCheckout ? [{
      key: 'driver-checkout',
      label: t('modals.zReport.driverCheckoutTitle'),
      description: t('modals.zReport.driverCheckoutNeeded'),
      state: 'warning' as const,
      details: unsettledDriverNames,
    }] : []),
    {
      key: 'staff',
      label: t('modals.zReport.staff'),
      description: hasActiveStaffShifts
        ? t('modals.zReport.allStaffCheckoutSubtitle', { count: activeShiftCount })
        : showMainTerminalWarning
        ? t('modals.zReport.staffNeedsMainTerminal')
        : t('modals.zReport.staffReady'),
      actionLabel: hasActiveStaffShifts
        ? t('modals.zReport.allStaffCheckoutTitle')
        : undefined,
      state: hasActiveStaffShifts || showMainTerminalWarning ? 'warning' : 'ready',
    },
  ];

  // Prioritize rows that actually hold the close. Other checklist warnings still inform the cashier.
  const firstBlocker = closeoutChecklistItems.find(({ key }) => {
    switch (key) {
      case 'sync': return Boolean(syncBlocker);
      case 'payments': return blockingPaymentIssues.length > 0;
      case 'fiscal': return fiscalQueueBlocking;
      case 'phone-shifts': return phoneShiftsBlockCloseout;
      case 'cash-drawer': return cashDrawerBlocksCloseout && closeoutUnreconciledDrawers > 0;
      case 'staff': return hasActiveStaffShifts;
      default: return false;
    }
  });
  const primaryIssue = firstBlocker ?? closeoutChecklistItems.find((item) => item.state !== 'ready') ?? null;
  const closeoutSubtitle = lockedTerminal
    ? (showMainTerminalWarning
      ? t('terminal.messages.zReportMainOnly', 'Z-Report can only be executed from Main POS terminal')
      : t('common.loading', 'Loading...'))
    : loading
      ? t('modals.zReport.closeoutLoading')
      : closeoutReady
        ? t('modals.zReport.clarity.readyHint', { defaultValue: 'Everything checks out -- submit to admin.' })
        : closeoutNeedsStaffCheckout
          ? t('modals.zReport.allStaffCheckoutSubtitle', { count: activeShiftCount })
          : closeoutNeedsCashierCheckout
            ? t('modals.zReport.cashDrawerCheckoutNeeded')
            : primaryIssue?.description ?? t('modals.zReport.reviewBeforeClose');
  const canCommitZReport =
    !closeoutHasHardSubmitBlocker &&
    !submitting &&
    !Boolean(resolvingBlockerKey);
  const canResolveZReport = Boolean(firstBlocker) && !loading && !lockedTerminal
    && !giftCloseBlocksFinal && !submitting && !resolvingBlockerKey;
  // Only collapse a duplicate when the top action opens that exact shift workflow.
  const singleStaffAction = canResolveZReport && firstBlocker?.key === 'staff'
    && closeoutNeedsStaffCheckout && activeShiftCount === 1 && closeoutIssueCount === 1
    && serverReachable !== false;
  const submitButtonLabel = singleStaffAction
    ? t('modals.staffShift.manageActiveShift')
    : canResolveZReport
      ? t('modals.zReport.resolveBlockers')
      : t('modals.zReport.commitZReport');

  const showResolveFeedback = (row: string, message: string) => {
    setActiveTab('review');
    setResolveFeedback({ row, message });
  };
  const sendFinancialData = async () => {
    if (serverReachable === false) {
      showResolveFeedback('sync', t('modals.zReport.nextStep.restoreConnection'));
      return;
    }
    showResolveFeedback('sync', t('modals.zReport.nextStep.sending'));
    const scope = statusScopeRef.current;
    if (financialSendScopeRef.current === scope) return;
    financialSendScopeRef.current = scope;
    setSendingFinancialData(true);
    try {
      const result = await getSyncQueueBridge().processQueue();
      if (statusScopeRef.current !== scope) return;
      if (result.success && result.failed === 0 && result.conflicts === 0) {
        const summary = await bridge.sync.getUnsyncedFinancialSummary();
        if (statusScopeRef.current !== scope) return;
        if (summary?.closeoutPending !== 0) {
          showResolveFeedback('sync', t('modals.zReport.nextStep.syncRemaining'));
          return;
        }
        sendReloadScopeRef.current = scope;
        setReportReloadVersion((version) => version + 1);
      } else {
        showResolveFeedback('sync', t('modals.zReport.nextStep.syncRemaining'));
      }
    } catch {
      if (statusScopeRef.current === scope) {
        showResolveFeedback('sync', t('modals.zReport.nextStep.syncRemaining'));
      }
    } finally {
      if (statusScopeRef.current === scope && financialSendScopeRef.current === scope) {
        financialSendScopeRef.current = null;
        setSendingFinancialData(false);
      }
    }
  };

  const openStaffShifts = () => {
    onClose();
    window.dispatchEvent(new Event(PHONE_SHIFT_STAFF_OPEN_EVENT));
  };

  const checklistActions: Record<string, { onClick: () => void; disabled: boolean; label: string } | undefined> = {
    sync: syncBlocker ? {
      onClick: () => { void sendFinancialData(); },
      disabled: sendingFinancialData || serverReachable === false,
      label: t('modals.zReport.sendFinancialData'),
    } : undefined,
    fiscal: {
      onClick: () => { void handleRetryFiscalQueue(); },
      disabled: retryingFiscalQueue,
      label: t('modals.zReport.fiscalQueue.retryAction'),
    },
    'phone-shifts': phoneShiftsUnavailable ? {
      onClick: retryPhoneShifts,
      disabled: phoneShiftsReading,
      label: t('phoneShifts.retry', { defaultValue: 'Retry' }),
    } : { onClick: openStaffShifts, disabled: false, label: t('modals.zReport.phoneShifts.closeAction', { defaultValue: 'Close it on the phone, or from Staff on this register' }) },
    'cash-drawer': {
      onClick: openStaffShifts,
      disabled: false,
      label: closeoutHasVariance
        ? t('modals.zReport.clarity.cashDrawerReconcileAction')
        : t('modals.zReport.clarity.cashDrawerCheckoutAction'),
    },
    staff: { onClick: openStaffShifts, disabled: false, label: t('modals.zReport.allStaffCheckoutTitle') },
  };

  const resolveFirstBlocker = () => {
    if (!firstBlocker) return;
    const { key, description } = firstBlocker;
    const action = checklistActions[key];
    if (action && !action.disabled) {
      setActiveTab('review');
      setResolveFeedback(null);
      action.onClick();
      return;
    }
    if (key === 'sync') {
      showResolveFeedback(key, t(serverReachable === false
        ? 'modals.zReport.nextStep.restoreConnection' : 'modals.zReport.nextStep.sending'));
      return;
    }
    if (key === 'fiscal' || key === 'phone-shifts') {
      showResolveFeedback(key, t(`modals.zReport.nextStep.${key === 'fiscal' ? 'fiscal_queue_not_empty' : 'phone_shifts_unavailable'}`));
      return;
    }
    const blocker = blockingPaymentIssues[0];
    if (!blocker) {
      showResolveFeedback(key, description);
      return;
    }
    const row = paymentBlockerKey(blocker);
    const reason = blocker.reasonCode;
    const orderStatus = blocker.orderStatus?.toLowerCase();
    // A paid order whose local payment row is missing (`missing_local_payment_row`)
    // is never a card record here: the till keeps no method for an order without
    // payment rows (orders.payment_method was dropped in v55), so it takes the
    // next-step path below.
    const cardSale = reason === 'missing_card_payment' || reason === 'partial_card_payment';
    const unpaidOrder = ['no_persisted_payment', 'partial_cash_payment', 'partial_card_payment',
      'missing_cash_payment', 'missing_card_payment', 'split_payment_incomplete'].includes(reason);
    if ((cardSale || unpaidOrder) && canRecordPaymentBlocker(blocker)
      && !['cancelled', 'canceled', 'refunded'].includes(orderStatus ?? '')) {
      if (cashierOperationsLocked && !activeShift) {
        openStaffShifts();
        return;
      }
      if (cardSale && activeShift) {
        handleResolveBlocker(blocker, 'card');
        return;
      }
      if (!cashierOperationsLocked && !cardSale && typeof bridge.orders?.getById === 'function') {
        showResolveFeedback(row, t('common.loading'));
        setBlockedOrderId(blocker.orderId);
        return;
      }
      showResolveFeedback(row, t('modals.zReport.nextStep.startCashierShift'));
      return;
    }
    const nextStepKeys: Record<string, string> = {
      payments_need_review: 'payments_need_review',
      payments_not_saved: 'payments_not_saved',
      edit_settlement_not_saved: 'edit_settlement_not_saved',
      missing_local_payment_row: 'paid_orders_without_payment',
    };
    const nextStepKey = nextStepKeys[reason];
    showResolveFeedback(row, nextStepKey ? t(`modals.zReport.nextStep.${nextStepKey}`)
      : getLocalizedPaymentBlockerFix(blocker, t, formatMoney, '') || t('modals.zReport.nextStep.refresh'));
  };

  const handlePrimaryAction = () => {
    if (canResolveZReport) {
      resolveFirstBlocker();
      return;
    }
    if (canCommitZReport) void handleSubmitReport();
  };
  // Short, localized status word for each Check-tab row (icon + label + status).
  const closeoutStateLabel = (state: CloseoutChecklistState): string => {
    if (state === 'ready') return t('modals.zReport.clarity.statusReady', { defaultValue: 'Ready' });
    if (state === 'error') return t('modals.zReport.clarity.statusAction', { defaultValue: 'Action needed' });
    if (state === 'pending') return t('modals.zReport.clarity.statusChecking', { defaultValue: 'Checking…' });
    return t('modals.zReport.clarity.statusAttention', { defaultValue: 'Needs attention' });
  };

  const visibleStaffReports = staffReportsSorted.filter(staff => staff.role !== 'driver' || reportSections.drivers);
  const totalOrders = summarySales.totalOrders ?? 0;
  const cashCollected = summarySales.cashSales ?? 0;
  const cardCollected = summarySales.cardSales ?? 0;
  const twintCollected = resolveZReportTwintTotal(zReport);
  // THE-437: money the delivery platform is holding for us (prepaid online
  // orders, and COD its own riders collected). Revenue, but never drawer cash.
  const platformOnlineCollected = summarySales.platformOnlineSales ?? 0;
  const platformCodCollected = summarySales.platformCodSales ?? 0;
  const totalSales = summarySales.totalSales ?? 0;
  const repairSales = zReport?.sales?.byType?.repair?.total ?? zReport?.sales?.repairSales;
  const hasRepairs = Boolean(repairSales || zReport?.sales?.byType?.repair?.count || zReport?.sales?.repairOrders);
  const discountTotal = typeof zReport?.sales?.discountsTotal_cents === 'number'
    ? zReport.sales.discountsTotal_cents / 100 : zReport?.sales?.discountsTotal;
  // Founder (06/09/2026): «θέλω να δείχνει όλα τα κέρδη — και αυτά πραγματικά έσοδα
  // είναι». The headline is the whole day's revenue — store AND platform orders —
  // never the staff shifts' collected subset: on the 05/09 close the staff sum read
  // 428.54 / 56 orders while the day was 629.49 / 72 (16 efood orders the platform
  // settles). Cash-only money is shown separately as «money in the till» below.
  const platformCollected = platformOnlineCollected + platformCodCollected;
  // Payment-level figures from the same Z summary as the tiles: cash + card +
  // platform online + platform COD + other tender (daySummary.total). An
  // order-level total (sales.totalSales = gross − discounts) would disagree
  // with the tiles as soon as an order is still uncollected or a payment was
  // refunded, so the headline and its split read the money actually collected.
  const otherTenderCollected = zReport?.paymentsBreakdown?.other?.total ?? 0;
  const collectedTotal = zReport?.daySummary?.total
    ?? (cashCollected + cardCollected + twintCollected + platformCollected + otherTenderCollected);
  const expensesTotal = summaryCashDrawer.totalExpenses ?? summaryExpenses.total ?? 0;
  const drawerOpening = summaryCashDrawer.openingTotal ?? 0;
  const drawerDrops = summaryCashDrawer.totalCashDrops ?? 0;
  const staffPaymentsTotal = summaryCashDrawer.staffPaymentsTotal ?? summaryExpenses.staffPaymentsTotal ?? 0;
  const driverCashGiven = summaryCashDrawer.driverCashGiven ?? 0;
  const driverCashReturned = summaryCashDrawer.driverCashReturned ?? 0;
  // Branch revenue already includes waiter receipts. Adding their handover to
  // that revenue counts the same cash twice. Native owns the drawer expectation;
  // retain the flow fallback only for older reports without a drawer snapshot.
  const recordedDrawerExpected = typeof summaryCashDrawer.expected_cents === 'number'
    && Number.isSafeInteger(summaryCashDrawer.expected_cents)
    ? summaryCashDrawer.expected_cents / 100
    : typeof summaryCashDrawer.expected === 'number' && Number.isFinite(summaryCashDrawer.expected)
      ? summaryCashDrawer.expected : null;
  const drawerRefunds = summaryCashDrawer.totalRefunds ?? 0;
  const drawerRepairCash = summaryCashDrawer.repairCash ?? 0;
  const drawerReceipts = summaryCashDrawer.cashSales ?? cashCollected;
  const drawerCashNet = drawerReceipts - drawerRefunds;
  const expectedCash = giftCloseDrawer
    ? giftCloseDrawer.expectedCents / 100
    : recordedDrawerExpected ?? (drawerOpening +
      drawerCashNet -
      expensesTotal -
      staffPaymentsTotal -
      drawerDrops -
      driverCashGiven +
      driverCashReturned);
  const otherCollected = otherTenderCollected;
  // Founder 01/11 («βάλε τα χρώματα στους αριθμούς που εκφράζουν την κατάσταση, όπως κάναμε με το checkout και
  // τα έξοδα»): money in green, money out red, staff payouts yellow; the opening and the expectation stay neutral.
  // Founder 26/11: a zero amount states nothing and reads grey on both tills; a zero that is itself a state
  // may keep its colour. One helper for numbers and for formatted money ("CHF 0.00", "0 · CHF 0.00").
  const zeroMoneyTone = 'text-gray-600 dark:text-gray-300';
  const amountTone = (value: number | string | null | undefined, tone = strongTextClass, zeroKeepsColor = false) => {
    const digits = typeof value === 'string' ? value.replace(/\D/g, '') : null;
    const isZero = digits === null ? typeof value === 'number' && Math.round(Math.abs(value) * 100) === 0 : /^0+$/.test(digits);
    return isZero && !zeroKeepsColor ? zeroMoneyTone : tone;
  };
  const moneyInTone = 'text-emerald-600 dark:text-emerald-300';
  const moneyOutTone = 'text-rose-600 dark:text-rose-300';
  const payoutTone = 'text-yellow-700 dark:text-yellow-400';
  // Cash + Card + Platforms (+ Other tender) = the headline, by construction.
  const revenueSplitTiles = [
    { key: 'cash', label: t('modals.zReport.cashInTill'), value: formatMoney(cashCollected), amount: cashCollected, Glyph: CashHandIcon },
    { key: 'card', label: t('modals.zReport.cardTotalLabel'), value: formatMoney(cardCollected), amount: cardCollected, Glyph: CardsIcon },
    ...(reportSections.twint ? [{ key: 'twint', label: 'TWINT', value: formatMoney(twintCollected), amount: twintCollected }] : []),
    ...(platformCollected !== 0 ? [{ key: 'platforms', label: t('modals.zReport.platformsTotal'), value: formatMoney(platformCollected), amount: platformCollected }] : []),
    ...(otherCollected >= 0.005
      ? [{ key: 'other', label: t('modals.zReport.otherTender'), value: formatMoney(otherCollected), amount: otherCollected }]
      : []),
  ];
  const tenderReconciliation = (zReport as (ZReportData & {
    tenderReconciliation?: { version: number; lines: Array<{
      tender: string; receivedCents: number; refundedCents: number; keptCents: number;
    }> };
  }) | null)?.tenderReconciliation;
  const tenderLines = tenderReconciliation?.version === 1 && Array.isArray(tenderReconciliation.lines)
    ? tenderReconciliation.lines : null;
  const late = zReport?.lateOrders;
  const lateLine = late && late.count > 0 && (
    <p className="mt-2 text-sm">
      {[
        t('modals.zReport.lateOrders', {
          number: late.count,
          defaultValue: 'Orders that arrived after the day was closed: {{number}}',
        }),
        late.cash && `${t('modals.zReport.cash')} ${formatMoney(late.cash)}`,
        late.card && `${t('modals.zReport.card')} ${formatMoney(late.card)}`,
      ].filter(Boolean).join(' · ')}
    </p>
  );
  const renderTenderLines = () => tenderLines && (
    <div className="z-tender-lines space-y-2">
      {tenderLines.map((line) => (
        <div key={line.tender} data-testid={`z-tender-${line.tender}`} className={`rounded-xl border p-3 ${dashboardTileClass}`}>
          <div className={`mb-2 text-sm font-bold ${strongTextClass}`}>
            {line.tender === 'other' ? t('modals.zReport.otherTender') : localizeZReportPaymentLabel(
              line.tender === 'platformOnline' ? 'platform_online' : line.tender === 'platformCod' ? 'platform_cod' : line.tender, t)}
          </div>
          <div className="grid grid-cols-3 gap-3 text-sm">
            {(['received', 'refunded', 'kept'] as const).map((key) => (
              <div key={key} className="min-w-0">
                <div className={`wrap-break-word text-xs font-semibold ${softTextClass}`}>{t(`modals.zReport.tenderReconciliation.${key}`)}</div>
                <div className={`wrap-break-word font-bold tabular-nums ${amountTone(line[`${key}Cents`] / 100, key === 'refunded' || line[`${key}Cents`] < 0 ? moneyOutTone : moneyInTone)}`}>
                  {formatMoney(line[`${key}Cents`] / 100)}
                </div>
              </div>
            ))}
          </div>
        </div>
      ))}
    </div>
  );
  const totalCashInAdjustments = driverCashReturned;
  const cashOutRows = [
    { key: 'refunds', label: t('modals.zReport.cashRefunds'), amount: drawerRefunds, tone: moneyOutTone },
    { key: 'expenses', label: t('modals.zReport.totalExpenses'), amount: expensesTotal, tone: moneyOutTone },
    { key: 'staff', label: t('modals.zReport.staffPayments'), amount: staffPaymentsTotal, tone: payoutTone },
    { key: 'drops', label: t('modals.zReport.drops'), amount: drawerDrops, tone: moneyOutTone },
    { key: 'driver', label: t('modals.zReport.driverCashGiven'), amount: driverCashGiven, tone: moneyOutTone },
  ];
  // Founder 31/10: the Check tab's cash card follows the drawer only, from the opening to what it should
  // hold. Card, TWINT and platform money never pass through the drawer; they sit in the revenue split.
  // The variance shows once a drawer is counted: an open drawer's 0,00 is not a result.
  const drawerCounted = closeoutHasVariance
    || (Array.isArray(zReport?.drawers) ? zReport.drawers : []).some((drawer) => Boolean(drawer?.closedAt || drawer?.reconciled));
  const drawerTerms = [
    { key: 'start', label: t('modals.zReport.opening'), amount: drawerOpening, tone: strongTextClass },
    { key: 'cash', label: t('modals.zReport.cashSales'), amount: drawerReceipts - drawerRepairCash, tone: moneyInTone },
    ...(drawerRepairCash ? [{ key: 'repairCash', label: t('modals.zReport.repairCash'), amount: drawerRepairCash, tone: moneyInTone }] : []),
    ...cashOutRows.filter(({ amount }) => amount !== 0).map(row => ({ ...row, amount: -row.amount })),
    ...(totalCashInAdjustments ? [{ key: 'returned', label: t('modals.zReport.driverCashReturned'), amount: totalCashInAdjustments, tone: moneyInTone }] : []),
    ...(giftCloseDrawer ? [
      ...(giftCloseDrawer.ordinaryAdjustmentCents ? [{
        key: 'giftOrdinaryAdjustment', label: giftCloseText('ordinaryAdjustment'),
        amount: giftCloseDrawer.ordinaryAdjustmentCents / 100, tone: strongTextClass,
      }] : []),
      { key: 'giftLiabilityCash', label: giftCloseText('giftLiabilityCash'), amount: giftCloseDrawer.giftLiabilityCashCents / 100, tone: strongTextClass },
    ] : []),
  ];
  const moneyFlowRows = [
    ...drawerTerms.map(({ amount, ...row }) => ({
      ...row,
      value: `${row.key !== 'start' && amount > 0 ? '+' : ''}${formatMoney(amount)}`,
      tone: amountTone(amount, row.tone),
    })),
    { key: giftCloseDrawer ? 'giftExpected' : 'expected',
      label: giftCloseDrawer ? giftCloseText('expected') : t('modals.zReport.expectedCash'),
      value: formatMoney(expectedCash), tone: amountTone(expectedCash, moneyInTone) },
    ...(drawerCounted
      ? [{ key: 'variance', label: t('modals.zReport.variance'), value: formatMoney(closeoutDrawerVariance), tone: amountTone(closeoutDrawerVariance, closeoutHasVariance ? moneyOutTone : moneyInTone) }]
      : []),
  ];
  const drawerRows = Array.isArray(zReport?.drawers) ? zReport.drawers : [];
  const drawerTermsMatchExpected = drawerTerms.reduce((sum, term) => sum + Math.round(term.amount * 100), 0)
    === Math.round(expectedCash * 100);
  const expenseRows = Array.isArray(summaryExpenses.items) ? summaryExpenses.items : [];
  // Round 304: the four tabs read like guided steps -- each carries a short icon + label. The Check
  // step keeps the 'review' key and the clarity.tabReview label (its EN value is now "Check"; el/de/fr/it
  // already read "Check"/"Verify").
  const reportTabs: Array<{
    key: typeof activeTab;
    label: string;
    icon: React.ComponentType<{ className?: string }>;
    badge?: number;
  }> = [
    { key: 'review', label: t('modals.zReport.clarity.tabReview', { defaultValue: 'Check' }), icon: ListChecks, badge: closeoutIssueCount },
    { key: 'money', label: t('modals.zReport.clarity.tabMoney', { defaultValue: 'Money' }), icon: CashHandIcon },
    { key: 'staff', label: t('modals.zReport.staff'), icon: Users },
    { key: 'orders', label: t('modals.zReport.orders'), icon: Receipt, badge: dayOrderDetailCount },
  ];
  const filteredOrderDetails = filterOrders(dayOrderDetails);
  const dashboardPanelClass = 'liquid-glass-modal-text';
  const dashboardInsetClass = `${modalInsetClassName} ${strongTextClass}`;
  const dashboardTileClass = 'pos-glass-form-card liquid-glass-modal-text';

  const renderChecklistIcon = (state: CloseoutChecklistState) => {
    if (state === 'ready') {
      return <CheckCircle className="h-4 w-4 text-emerald-500" />;
    }
    if (state === 'error') {
      return <XCircle className="h-4 w-4 text-rose-500" />;
    }
    if (state === 'pending') {
      return <RefreshCw className={`h-4 w-4 ${softTextClass}`} />;
    }
    return <AlertTriangle className="h-4 w-4 text-yellow-700 dark:text-yellow-400" />;
  };

  // Every dialog the Z window opens (the set-aside, unsaved and TWINT-return confirms, Record
  // cash/card, the manager PIN, the export picker) renders beside it, outside its glass modal.
  // The recovery context puts them on the Z window's layer: without it they sat at the default
  // modal layer, under the Z window, wherever it is opened outside GlobalCashierGate.
  return (
    <CashierRecovery>
    <LiquidGlassModal
      recoveryAccess
      isOpen={isOpen}
      onClose={onClose}
      title={title}
      className={modalShellClassName}
      header={(
        <header
          data-z-report-command-header
          className={`flex shrink-0 items-center justify-between gap-3 bg-transparent px-4 py-3 ${strongTextClass}`}
        >
          {/* Round 322: a calm, human identity block -- "Close day" + the working day as a FRIENDLY
              localized date (e.g. "Wednesday, 25 June 2026"), never a raw ISO string. A small chip says
              whether it is today's live day or a past day. The verdict ("ready"/"needs attention") lives
              ONLY in the status card below, so the header no longer repeats it. */}
          <div className="flex min-w-0 items-center gap-3">
            <span className="z-day-mark" aria-hidden="true">Z</span>
            <div className="min-w-0">
              <h2 className={`text-2xl font-bold tracking-tight ${strongTextClass}`}>
                {t('modals.zReport.clarity.assistantTitle', { defaultValue: 'Close day' })}
              </h2>
              <div className="mt-1 flex flex-wrap items-center gap-2">
                <span className={`wrap-break-word text-sm font-bold ${softTextClass}`}>{friendlyBusinessDate}</span>
                <span
                  data-z-report-day-chip
                  className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-[11px] font-bold ${isLiveDay || isOpenPastDay ? 'border-(--modal-glass-card-border) text-emerald-700 dark:text-emerald-200' : 'border-(--modal-glass-card-border) liquid-glass-modal-text-muted'}`}
                >
                  {isLiveDay || isOpenPastDay ? <CheckCircle className="h-3 w-3" /> : <CalendarDays className="h-3 w-3" />}
                  {isLiveDay
                    ? t('modals.zReport.clarity.dayLive', { defaultValue: 'Today' })
                    : isOpenPastDay
                      ? t('modals.zReport.clarity.dayOpen', { defaultValue: 'Open day' })
                      : t('modals.zReport.clarity.dayHistorical', { defaultValue: 'Past day' })}
                </span>
              </div>
            </div>
          </div>

          {/* Round 316: the header is now JUST identity + close. Refresh / Print / CSV are no longer a
              competing command bar up here -- they moved into the details panel's tab row as a quiet
              secondary cluster, so the first thing the operator sees is the day, the status, and the steps. */}
          <button
            type="button"
            onClick={onClose}
            className="liquid-glass-modal-close shrink-0"
            aria-label={t('common.actions.close')}
          >
            <X className="h-5 w-5" aria-hidden="true" />
          </button>
        </header>
      )}
      size="full"
      contentClassName={modalContentClassName}
      closeOnBackdrop={true}
      closeOnEscape={true}
    >
      <div
        data-z-report-workbench
        className="z-report-content flex min-h-0 flex-1 flex-col overflow-hidden"
      >
        <TillClockNotice className="mb-3 rounded-2xl" />
        <AnimatePresence initial={false}>{(loading || error) && (
          <ZReportReveal as="div" key="z-reveal-1" {...revealMotion} className="mb-3 shrink-0">
            <AnimatePresence initial={false}>{loading && (
              <ZReportReveal as="div" key="z-reveal-2" {...revealMotion} className={`rounded-2xl border px-4! py-3! text-sm font-bold ${dashboardInsetClass}`}>
                {t('modals.zReport.loading')}
              </ZReportReveal>
            )}</AnimatePresence>
            <AnimatePresence initial={false}>{error && (
              <ZReportReveal as="div" key="z-reveal-3" {...revealMotion} className="rounded-2xl pos-glass-form-card px-4! py-3! text-sm font-bold text-red-700 dark:text-red-200">
                {error}
              </ZReportReveal>
            )}</AnimatePresence>
          </ZReportReveal>
        )}</AnimatePresence>

        {/* === Round 320: ONE calm "Close day assistant" panel -- it answers the single question a cashier
            has ("Can I close the day now?") instead of three competing step cards. It holds, top to bottom:
            the compact business-day control + a quiet window/terminal detail line; a large ready/blocked/
            locked verdict with an issue count and one primary action. Money, staff and order ledgers
            live behind the secondary detail tabs. === */}
        <div data-z-report-close-assistant className="flex shrink-0 flex-col gap-2.5">
          <div
            data-z-report-decision-panel
            className="rounded-2xl pos-glass-form-card"
            data-ready={closeoutReady && !loading && !lockedTerminal}
          >
            {/* The verdict ("Can I close now?") + the single Commit Z report action. */}
            <div className="z-verdict">
              <div className="flex min-w-0 items-start gap-3">
                {loading ? (
                  <RefreshCw className={`mt-1 h-7 w-7 shrink-0 animate-spin ${softTextClass}`} />
                ) : lockedTerminal ? (
                  <Lock className={`mt-1 h-7 w-7 shrink-0 ${softTextClass}`} />
                ) : closeoutReady ? (
                  <CheckCircle className="mt-1 h-8 w-8 shrink-0 text-emerald-700 dark:text-emerald-400" />
                ) : (
                  <AlertTriangle className="mt-1 h-8 w-8 shrink-0 text-yellow-700 dark:text-yellow-400" />
                )}
                <div className="min-w-0">
                  <div className={`wrap-break-word text-xl font-bold leading-tight ${strongTextClass}`}>{closeoutStatusLabel}</div>
                  <div className={`mt-1 max-w-3xl wrap-break-word text-sm font-semibold leading-5 ${mutedTextClass}`}>
                    {closeoutSubtitle}
                  </div>
                </div>
              </div>

              {/* Resolve known blockers here, or commit when the closeout can proceed. */}
              <div data-z-report-primary-action className="shrink-0">
                <button
                  type="button"
                  onClick={handlePrimaryAction}
                  className={`inline-flex min-h-[48px] w-full items-center justify-center rounded-2xl border px-6 text-base font-bold transition sm:w-auto ${
                    canCommitZReport || singleStaffAction
                      ? 'liquid-glass-modal-button pos-modal-primary active:scale-[0.99]'
                      : canResolveZReport
                        ? 'pos-glass-field cursor-pointer shadow-sm active:scale-[0.99]'
                        : 'cursor-not-allowed border-slate-900/[0.14] bg-slate-900/5 text-slate-500 opacity-70 dark:border-white/[0.14] dark:bg-white/8 dark:text-white/55'
                  }`}
                  disabled={!canCommitZReport && !canResolveZReport}
                  aria-busy={submitting}
                >
                  {submitButtonLabel}
                </button>
              </div>
            </div>

            {resolveFeedback && (
              <p role="status" className={`mt-3 text-sm font-semibold ${strongTextClass}`}>{resolveFeedback.message}</p>
            )}

            {/* Technical detail tucked behind a small summary: change the working day, and see From/Until +
                terminal in plain words. Closed by default so the first view stays calm. */}
            <details data-z-report-day-details className="group">
              <summary className={`pos-glass-tap-card flex min-h-touch cursor-pointer list-none items-center gap-2 px-3 text-xs font-bold ${strongTextClass} [&::-webkit-details-marker]:hidden`}>
                <ChevronDown className="h-4 w-4 shrink-0 transition-transform group-open:rotate-180" />
                <span>{t('modals.zReport.clarity.detailsSummary', { defaultValue: 'Details' })}</span>
              </summary>
              <div className="mt-2 flex flex-col gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <span className={`flex items-center gap-1.5 text-xs font-bold ${softTextClass}`}>
                    <CalendarDays className="h-4 w-4" />
                    {t('modals.zReport.clarity.dayStepTitle', { defaultValue: 'Business day' })}
                  </span>
                  <KitDateField
                    type="date" required
                    value={selectedDate}
                    onChange={(e) => {
                      setIsUsingLiveDefaultDate(false);
                      setSelectedDate(e.target.value);
                    }}
                    className={`min-h-touch flex-1 rounded-xl border px-3 py-2 text-center text-sm font-bold outline-hidden sm:flex-none ${glassControlClass}`}
                    aria-label={t('modals.zReport.selectBusinessDay')}
                    disabled={lockDate}
                  />
                </div>
                <div className={`wrap-break-word text-[11px] font-semibold ${softTextClass}`}>
                  {t('modals.zReport.clarity.from', { defaultValue: 'From' })}: {formatWindowDateTime(resolvedPeriod.start)} · {t('modals.zReport.clarity.until', { defaultValue: 'Until' })}: {formatWindowDateTime(resolvedPeriod.end)} · {t('modals.zReport.terminal')}: {zReport?.terminalName || '—'}
                </div>
              </div>
            </details>

            <AnimatePresence initial={false}>{submitResult && (
              <ZReportReveal as="div" key="z-reveal-4" {...revealMotion} className="mt-3 rounded-2xl pos-glass-form-card p-3! text-xs font-bold leading-5 text-emerald-800 dark:text-emerald-200">
                {submitResult}
              </ZReportReveal>
            )}</AnimatePresence>
          </div>
        </div>

        {/* === Details: progressive-disclosure ledgers behind tabs (Money / Staff / Orders / Issues) === */}
        <div
          data-z-report-details
          className={`mt-3 flex min-h-0 flex-1 flex-col overflow-hidden rounded-2xl border ${dashboardPanelClass}`}
        >
            {/* Round 316: detail step tabs (the progressive-disclosure ledgers) share their row with the
                quiet secondary tools cluster (Refresh / Print / CSV) that used to crowd the header. Tabs lead
                on the left; the tools sit right, deliberately muted -- reachable, never competing with the
                three close-day steps above. */}
            <div className="z-toolbar shrink-0">
            {/* Keep the report tools beside the tabs and the print hint below. */}
            <div className="z-controls">
              <motion.div layoutScroll className="z-tabs order-tab-strip scrollbar-hide">
                <div className="grid flex-1 gap-1 sm:grid-cols-4">
                {reportTabs.map((tab) => {
                  const TabIcon = tab.icon;
                  return (
                  <button
                    key={tab.key}
                    type="button"
                    onClick={() => {
                      if (activeTab !== tab.key && reviewScrollRef.current) {
                        reviewScrollRef.current.scrollTop = 0;
                      }
                      setActiveTab(tab.key);
                    }}
                    aria-pressed={activeTab === tab.key}
                    className={`order-tab relative inline-flex min-h-touch items-center justify-center gap-2 text-sm font-bold ${
                      activeTab === tab.key
                        ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                        : strongTextClass
                    }`}
                  >
                    {activeTab === tab.key && (
                      <motion.span
                        aria-hidden="true"
                        className="order-tab-gold absolute inset-0"
                        layoutId={reduceMotion ? undefined : tabHighlight}
                        transition={{ duration: 0.32, ease: [0.22, 0.85, 0.22, 1] }}
                      />
                    )}
                    <TabIcon className={tab.key === 'money' ? 'h-5 w-5' : 'h-4 w-4'} />
                    <span>{tab.label}</span>
                    {/* Founder 01/11: a count is a plain number, no pill; what still needs a look reads amber. */}
                    {typeof tab.badge === 'number' && tab.badge > 0 && (
                      <span data-z-tab-count className={`text-sm font-black tabular-nums ${activeTab === tab.key ? 'text-(--pos-s-sel-fg)' : tab.key === 'review' ? 'text-(--pos-s-warn)' : 'text-(--pos-s-muted)'}`}>{tab.badge}</span>
                    )}
                  </button>
                  );
                })}
                </div>
              </motion.div>
              <div
                data-z-report-utility-tools
                className="flex items-center justify-end gap-1"
              >
                {[
                  { key: 'refresh', label: t('modals.zReport.refresh'), icon: RefreshCw, onClick: handleRefreshReport, disabled: loading },
                  { key: 'print', label: t('modals.zReport.print'), icon: Printer, onClick: handlePrintReport, disabled: printing || !canPrintFinalReport, hint: printUnavailableHint },
                  // Stored Zs export even while the live preview cannot load.
                  { key: 'export', label: t('modals.zReport.exportCSV'), icon: UploadCloud, onClick: handleExportReport, disabled: false },
                ].map((action) => {
                  const Icon = action.icon;
                  return (
                    <button
                      key={action.key}
                      type="button"
                      onClick={action.onClick}
                      disabled={action.disabled}
                      className={`pos-glass-field inline-flex h-11 min-w-11 min-h-touch items-center gap-1.5 rounded-lg px-2.5 text-[11px] font-bold ${softTextClass} transition ${action.disabled ? 'cursor-not-allowed opacity-50' : ''}`}
                      aria-label={action.label}
                    >
                      <Icon className={`h-4 w-4 ${action.key === 'refresh' && loading ? 'animate-spin' : ''}`} />
                      <span className="hidden lg:inline">{action.label}</span>
                    </button>
                  );
                })}
              </div>
            </div>
              {/* Why Print is unavailable, visible: a title tooltip never shows on a touch till. */}
              <AnimatePresence initial={false}>{printUnavailableHint && (
                <ZReportReveal as="p" key="z-reveal-5" {...revealMotion} data-z-print-hint className={`mt-2 text-right text-[11px] font-semibold ${softTextClass}`}>
                  {printUnavailableHint}
                </ZReportReveal>
              )}</AnimatePresence>
            </div>

            <div ref={reviewScrollRef} data-z-report-center-scroll className="min-h-0 flex-1 overflow-y-auto p-4 pb-6 scroll-pb-6 scrollbar-hide">
              {activeTab === 'money' && (
                <ZReportReveal as="div" key="z-reveal-6" {...tabMotion} data-z-report-modern-summary className="space-y-3">
                  {/* Round 316: the two money facts that used to sit on the first screen (Total sales +
                      Expected cash) now lead the Money tab, so they stay one tap away without crowding the
                      close-day steps. */}
                  <div data-z-report-money-glance className="grid grid-cols-2 gap-3">
                    <div className={`rounded-2xl border p-3! ${dashboardTileClass}`}>
                      <div className={`flex items-center gap-1.5 text-[11px] font-bold ${softTextClass}`}><CashHandIcon className="h-3.5 w-3.5" />{t('modals.zReport.clarity.totalSales', { defaultValue: 'Total sales' })}</div>
                      <div className={`mt-0.5 wrap-break-word text-lg font-bold ${amountTone(totalSales, moneyInTone)}`}>{formatMoney(totalSales)}</div>
                    </div>
                    <div className={`rounded-2xl border p-3! ${dashboardTileClass}`}>
                      <div className={`flex items-center gap-1.5 text-[11px] font-bold ${softTextClass}`}><ShieldCheck className="h-3.5 w-3.5" />{t('modals.zReport.clarity.expectedCash', { defaultValue: 'Expected cash' })}</div>
                      <div className={`mt-0.5 wrap-break-word text-lg font-bold ${amountTone(expectedCash, moneyInTone)}`}>{formatMoney(expectedCash)}</div>
                    </div>
                  </div>
                  {(hasRepairs || discountTotal !== undefined) && (
                    <dl className={`rounded-2xl border p-4! space-y-2 ${dashboardInsetClass}`}>
                      {hasRepairs && (
                        <div className="flex justify-between gap-3">
                          <dt className={softTextClass}>{t('modals.zReport.repairSettlements')}</dt>
                          <dd className={amountTone(repairSales ?? 0, moneyInTone)}>{formatMoney(repairSales ?? 0)}</dd>
                        </div>
                      )}
                      {discountTotal !== undefined && (
                        <div className="flex justify-between gap-3">
                          <dt className={softTextClass}>{t('modals.zReport.salesDiscounts')}</dt>
                          <dd className={amountTone(discountTotal, moneyOutTone)}>{formatMoney(discountTotal)}</dd>
                        </div>
                      )}
                    </dl>
                  )}
                  {renderTenderLines()}
                  {lateLine}
                  <section data-z-report-money-reconciliation className="space-y-3">
                    <div>
                      <h3 className={`text-2xl font-bold ${strongTextClass}`}>{t('modals.zReport.moneyReconciliation')}</h3>
                    </div>

                    <div className={`rounded-2xl border p-4! ${dashboardInsetClass}`}>
                      <div className="flex flex-wrap items-center gap-x-4 gap-y-3 text-sm font-bold">
                        {drawerTerms.map(({ key, label, amount, tone }, index) => (
                          <div key={key} className="flex items-center gap-2" data-z-report-gift-close-term={key === 'giftLiabilityCash' ? '' : undefined}>
                            {index > 0 && <span className={softTextClass}>{amount < 0 ? '\u2212' : '+'}</span>}
                            <div>
                              <div className={softTextClass}>{label}</div>
                              <div className={amountTone(amount, tone)}>{formatMoney(index === 0 ? amount : Math.abs(amount))}</div>
                            </div>
                          </div>
                        ))}
                        <div className="flex items-center gap-2">
                          {drawerTermsMatchExpected && <span className={softTextClass}>=</span>}
                          <div>
                            <div className={softTextClass}>{t('modals.zReport.expected')}</div>
                            <div className={amountTone(expectedCash, moneyInTone)}>{formatMoney(expectedCash)}</div>
                          </div>
                        </div>
                      </div>
                    </div>
                  </section>
                  <AnimatePresence initial={false}>{giftClose.state !== 'none' && (
                    <ZReportReveal as="section" key="z-reveal-7" {...revealMotion}
                      data-z-report-gift-close
                      data-gift-close-state={giftClose.state}
                      className={`space-y-3 rounded-2xl border p-4! ${giftCloseBlocksFinal ? 'pos-glass-form-card' : dashboardInsetClass}`}
                    >
                      <div className="flex flex-wrap items-start justify-between gap-2">
                        <div className="min-w-0">
                          <h3 className={`text-lg font-bold ${strongTextClass}`}>{giftCloseText('title')}</h3>
                          <div className={`mt-1 wrap-break-word text-xs font-semibold leading-5 ${mutedTextClass}`}>{giftCloseText('outsideSales')}</div>
                        </div>
                        <span
                          data-z-report-gift-close-status
                          className={`shrink-0 rounded-full border px-2.5 py-1 text-xs font-bold ${giftCloseBlocksFinal
                            ? 'border-(--modal-glass-card-border) text-rose-700 dark:text-rose-200'
                            : 'border-(--modal-glass-card-border) text-emerald-800 dark:text-emerald-100'}`}
                        >
                          {giftCloseStatusLabel}
                        </span>
                      </div>
                      {/* One row per gift-bound drawer, in its own currency, exactly as the confirmed proof froze it. */}
                      {giftClose.originals.map((original) => (
                        <article
                          key={`${original.shiftId}:${original.drawerId}`}
                          data-z-report-gift-close-original
                          className={`rounded-xl border p-3! ${dashboardTileClass}`}
                        >
                          <div className="flex flex-wrap items-center justify-between gap-2">
                            <span className={`truncate text-sm font-bold ${strongTextClass}`}>{giftCloseStaffLabel(original)}</span>
                            <span data-z-report-gift-close-currency className={`text-[11px] font-bold ${softTextClass}`}>
                              {giftCloseText('currency')}: {original.currency}
                            </span>
                          </div>
                          <div className="mt-2 grid grid-cols-2 gap-2 md:grid-cols-5">
                            {[
                              { key: 'ordinaryExpected', label: giftCloseText('ordinaryExpected'), cents: original.ordinaryExpected_cents },
                              { key: 'giftLiabilityCash', label: giftCloseText('giftLiabilityCash'), cents: original.giftLiabilityCash_cents },
                              { key: 'expected', label: giftCloseText('expected'), cents: original.expected_cents },
                              { key: 'counted', label: giftCloseText('counted'), cents: original.counted_cents },
                              { key: 'variance', label: giftCloseText('variance'), cents: original.variance_cents },
                            ].map((row) => (
                              <div key={row.key} className="min-w-0">
                                <div className={`truncate text-[11px] font-bold ${softTextClass}`}>{row.label}</div>
                                <div className={`mt-0.5 truncate text-sm font-bold ${amountTone(row.cents)}`}>{formatGiftMoney(row.cents, original.currency)}</div>
                              </div>
                            ))}
                          </div>
                          <div className={`mt-2 wrap-break-word text-[11px] font-semibold ${softTextClass}`}>
                            {giftCloseText('confirmedAt')}: {formatWindowDateTime(original.provenance.confirmedAt)}
                          </div>
                        </article>
                      ))}
                      <AnimatePresence initial={false}>{giftCloseBlocksFinal && (
                        <ZReportReveal as="div" key="z-reveal-8" {...revealMotion} data-z-report-gift-close-blocked className="space-y-1 text-xs font-bold leading-5 text-rose-700 dark:text-rose-200">
                          {giftCloseNotices.map((notice, index) => (
                            <div key={index}>{notice}</div>
                          ))}
                          <div>{giftCloseText('blocked')}</div>
                        </ZReportReveal>
                      )}</AnimatePresence>
                    </ZReportReveal>
                  )}</AnimatePresence>
                </ZReportReveal>
              )}

              {(activeTab === 'review' || activeTab === 'money' || activeTab === 'staff' || activeTab === 'orders') && (
                <ZReportReveal as="div" key="z-reveal-9" {...revealMotion} data-z-report-modern-details className="space-y-3">
                  {activeTab === 'money' && (
                    <ZReportReveal as="section" key="z-reveal-10" {...tabMotion} className="z-ledgers">
                      <div className="z-drawers">
                        <h3 className={`text-lg font-bold ${strongTextClass}`}>{t('modals.zReport.drawerLedger')}</h3>
                        <div className="mt-4 space-y-3">
                          {drawerRows.length > 0 ? drawerRows.map((drawer) => {
                            const expected = resolveDrawerExpectedAmount(drawer);
                            const variance = Number(drawer.variance || 0);
                            const status = getDrawerStatusBadge(drawer);
                            const stats = [
                              { key: 'opening', label: t('modals.zReport.opening'), value: drawer.opening, tone: strongTextClass },
                              { key: 'cash', label: t('modals.zReport.cashSales'), value: drawer.cashSales, tone: moneyInTone },
                              { key: 'card', label: t('modals.zReport.cardSales'), value: drawer.cardSales, tone: moneyInTone },
                              { key: 'drops', label: t('modals.zReport.drops'), value: drawer.drops, tone: moneyOutTone },
                              { key: 'given', label: t('modals.zReport.driverCashGiven'), value: drawer.driverCashGiven, tone: moneyOutTone },
                              { key: 'returned', label: t('modals.zReport.driverCashReturned'), value: drawer.driverCashReturned, tone: moneyInTone },
                              { key: 'staff', label: t('modals.zReport.staffPayments'), value: drawer.staffPayments, tone: payoutTone },
                              { key: 'variance', label: t('modals.zReport.variance'), value: variance, tone: moneyOutTone },
                            ];

                            return (
                              <article key={drawer.id} className={`rounded-xl border p-4! ${dashboardTileClass}`}>
                                <div className="flex flex-wrap items-start justify-between gap-3">
                                  <div className="min-w-0">
                                    <div className={`truncate text-base font-bold ${strongTextClass}`}>{drawer.staffName || '-'}</div>
                                    <div className={`mt-1 text-xs font-semibold ${softTextClass}`}>
                                      {formatWindowDateTime(drawer.openedAt)}{drawer.closedAt ? ` - ${formatWindowDateTime(drawer.closedAt)}` : ''}
                                    </div>
                                  </div>
                                  <span className={`rounded-full border px-2.5 py-1 text-xs font-bold ${status.className}`}>{status.label}</span>
                                </div>

                                <div className="z-drawer-total">
                                  <div className={`text-sm font-semibold ${softTextClass}`}>{t('modals.zReport.expected')}</div>
                                  <div className={`text-2xl font-bold tabular-nums ${amountTone(expected, moneyInTone)}`}>{formatMoney(expected)}</div>
                                </div>

                                <div className="z-stat-lines">
                                  {stats.map((row) => (
                                    <div key={row.key} className="min-w-0">
                                      <div className={`wrap-break-word text-xs font-bold leading-4 ${softTextClass}`}>{row.label}</div>
                                      <div className={`mt-1 wrap-break-word text-base font-bold ${amountTone(Number(row.value ?? 0), row.tone)}`}>{formatMoney(row.value)}</div>
                                    </div>
                                  ))}
                                </div>
                              </article>
                            );
                          }) : (
                            <div className="pos-glass-form-card p-6! text-center text-sm font-semibold liquid-glass-modal-text-muted">{t('modals.zReport.noDrawers')}</div>
                          )}
                        </div>
                      </div>

                      <AnimatePresence initial={false}>{reportSections.expenses && (
                      <ZReportReveal as="div" key="z-reveal-11" {...revealMotion} className="z-expenses">
                        <h3 className={`text-lg font-bold ${strongTextClass}`}>{t('modals.zReport.expenseLedger')}</h3>
                        <div className="mt-4 space-y-2">
                          {expenseRows.length > 0 ? expenseRows.map((expense) => (
                            <div key={expense.id} className={`grid grid-cols-[minmax(0,1fr)_auto] gap-3 rounded-2xl border p-3! ${dashboardTileClass}`}>
                              <div className="min-w-0">
                                <div className="truncate text-sm font-bold">{expense.description}</div>
                                <div className={`mt-1 text-xs font-semibold ${softTextClass}`}>{expense.staffName || expense.expenseType || '-'}</div>
                              </div>
                              <div className={`text-right text-sm font-bold ${amountTone(expense.amount)}`}>{formatMoney(expense.amount)}</div>
                            </div>
                          )) : (
                            <div className="pos-glass-form-card p-6! text-center text-sm font-semibold liquid-glass-modal-text-muted">{t('modals.zReport.noExpenseDetails')}</div>
                          )}
                        </div>
                      </ZReportReveal>
                      )}</AnimatePresence>
                    </ZReportReveal>
                  )}

                  {activeTab === 'staff' && (
                    <ZReportReveal as="section" key="z-reveal-12" {...tabMotion} className="z-staff-ledger">
                      <h3 className={`text-lg font-bold ${strongTextClass}`}>{t('modals.zReport.staffPerformance')}</h3>
                      <div className="mt-4">
                        {visibleStaffReports.length > 0 ? (
                          /* Round 321: only go two-column when there is more than one staff report -- a lone
                             staff card then uses the full content width instead of rendering as a half-width
                             column with an empty second track and a hard vertical split. */
                          <div className={`grid gap-3 ${visibleStaffReports.length > 1 ? 'xl:grid-cols-2' : 'grid-cols-1'}`}>
                            {visibleStaffReports.map((staff) => {
                              const shiftWindow = resolveShiftWindow(staff);
                              const statusLabel = formatShiftStatus(staff);
                              const statusValue = String(staff.shiftStatus || (staff.checkOut ? 'closed' : 'active'));
                              const activityLabel = String(staff.role || '').toLowerCase() === 'driver'
                                ? t('modals.zReport.deliveries')
                                : t('modals.zReport.orders');
                              const collections = (staff as typeof staff & { netCollections?: {
                                totalCents: number; refundedCents: number; tipsCents: number;
                                tenders: Array<{ tender: string; receivedCents: number }>;
                              } }).netCollections;
                              const driverCount = staff.driver && statusValue === 'closed'
                                ? toFiniteNumberOrNull(staff.drawer?.closing ?? staff.returnedToDrawerAmount)
                                : null;
                              const driverVariance = staff.driver && statusValue === 'closed'
                                ? toFiniteNumberOrNull(staff.drawer?.variance)
                                : null;
                              // A driver shows the lines of their own checkout slip, each amount
                              // once. A Z closed before it stored them keeps its figures below.
                              const driverCheckout = zReportDriverCheckout(staff);
                              const statRows = driverCheckout ? driverCheckoutRows(t, driverCheckout, formatMoney).map(row => ({
                                key: row.key, label: row.label, value: row.value,
                                tone: row.key !== 'variance' && row.cents < 0 ? moneyOutTone : strongTextClass,
                              })) : [
                                { key: 'activity', label: activityLabel, value: resolveShiftActivityCount(staff), tone: strongTextClass },
                                ...(collections ? [
                                  { key: 'collections', label: t('modals.staffShift.netCollections', 'Net collections'), value: formatMoney(collections.totalCents / 100), tone: strongTextClass },
                                  ...collections.tenders.filter(line => line.receivedCents !== 0).map(line => ({
                                    key: line.tender,
                                    label: line.tender === 'twint' ? 'TWINT' : line.tender === 'cash' ? t('modals.zReport.cash')
                                      : line.tender === 'card' ? t('modals.zReport.card') : t('payment.methods.other', 'Other'),
                                    value: formatMoney(line.receivedCents / 100), tone: strongTextClass,
                                  })),
                                  ...(collections.refundedCents ? [{ key: 'refunds', label: t('features.refunds', 'Refunds'), value: formatMoney(-collections.refundedCents / 100), tone: moneyOutTone }] : []),
                                  ...(collections.tipsCents ? [{ key: 'tips', label: t('modals.staffShift.ofWhichTips', 'of which tips'), value: formatMoney(collections.tipsCents / 100), tone: strongTextClass }] : []),
                                ] : [
                                { key: 'sales', label: t('modals.zReport.sales'), value: formatMoney(resolveShiftEarnedTotal(staff)), tone: strongTextClass },
                                { key: 'cash', label: t('modals.zReport.cash'), value: formatMoney(staff.orders?.cashAmount), tone: strongTextClass },
                                { key: 'card', label: t('modals.zReport.card'), value: formatMoney(staff.orders?.cardAmount), tone: strongTextClass },
                                ...(staff.orders?.twintAmount ? [{ key: 'twint', label: 'TWINT', value: formatMoney(staff.orders.twintAmount), tone: strongTextClass }] : []),
                                ]),
                                { key: 'return', label: t('modals.zReport.cashToReturn'), value: formatMoney(resolveStaffReturnAmount(staff)), tone: strongTextClass },
                                ...(driverCount === null ? [] : [
                                  { key: 'count', label: t('modals.zReport.closing'), value: formatMoney(driverCount), tone: strongTextClass },
                                ]),
                                ...(driverVariance === null ? [] : [
                                  { key: 'variance', label: t('modals.zReport.variance'), value: formatMoney(driverVariance), tone: strongTextClass },
                                ]),
                              ];
                              const keptTips = Number(staff.driver?.keptTips ?? (staff.keptTips?.totalCents ?? 0) / 100);
                              const drawerPayout = Number(staff.driver?.drawerPayout ?? (staff.keptTips?.payoutCents ?? 0) / 100);
                              return (
                                <article key={staff.staffShiftId} className={`rounded-xl border p-4! ${dashboardTileClass}`}>
                                  <div className="flex flex-wrap items-start justify-between gap-3">
                                    <div className="min-w-0">
                                      <div className={`truncate text-base font-bold ${strongTextClass}`}>{staff.staffName || staff.staffId}</div>
                                      <div className={`mt-1 text-xs font-semibold ${softTextClass}`}>
                                        {formatWindowDateTime(shiftWindow.start)}{staff.checkOut ? ` - ${formatWindowDateTime(shiftWindow.end)}` : ''}
                                      </div>
                                    </div>
                                    <div className="flex shrink-0 flex-wrap justify-end gap-2">
                                      <span className={`rounded-full border px-2.5 py-1 text-xs font-bold ${getRoleBadgeClasses(staff.role)}`}>{translateRoleName(t, staff.role || '')}</span>
                                      <span className={`rounded-full border px-2.5 py-1 text-xs font-bold ${getShiftStatusBadgeClasses(statusValue)}`}>{statusLabel}</span>
                                    </div>
                                  </div>

                                  <div className="z-stat-lines">
                                    {statRows.map((row) => (
                                      <div key={row.key} className="min-w-0">
                                        <div className={`wrap-break-word text-xs font-bold leading-4 ${softTextClass}`}>{row.label}</div>
                                        <div className={`mt-1 wrap-break-word text-base font-bold ${amountTone(row.value, row.tone, row.key === 'variance')}`}>{row.value}</div>
                                      </div>
                                    ))}
                                  </div>
                                  {!driverCheckout && keptTips > 0 && (
                                    <p className={'mt-3 text-sm font-semibold ' + strongTextClass}>
                                      <span>{staff.keptTips ? t('modals.staffShift.driverTipsKept', 'Tips kept') : t('modals.zReport.driverKeptTips', 'Tips kept by the driver')}:</span>{' '}
                                      {formatMoney(keptTips)}
                                    </p>
                                  )}
                                  {!driverCheckout && drawerPayout > 0 && (
                                    <p className={'mt-1 text-sm font-semibold ' + strongTextClass}>
                                      <span>{t('modals.staffShift.drawerPayout', 'Drawer payout')}:</span>{' '}
                                      {formatMoney(drawerPayout)}
                                    </p>
                                  )}
                                </article>
                              );
                            })}
                          </div>
                        ) : (
                          <div className="pos-glass-form-card p-6! text-center text-sm font-semibold liquid-glass-modal-text-muted">{t('modals.zReport.noStaffReports')}</div>
                        )}
                      </div>
                      {/* Phone staff after the local staff (founder rule 13/10/2026): what each phone
                          shift sold and how its till was handed over. Never part of the totals above. */}
                      <AnimatePresence initial={false}>{(phoneShiftStaffRows.length > 0 || (phoneShiftsKey && phoneShiftsUnavailable)) && (
                        <ZReportReveal as="div" key="z-reveal-13" {...revealMotion} data-z-report-phone-shifts-staff className="mt-5">
                          <h4 className={`text-base font-bold ${strongTextClass}`}>{t('phoneShifts.title', { defaultValue: 'Phone shifts' })}</h4>
                          {phoneShiftStaffRows.length === 0 ? (
                            <div className={`mt-2 wrap-break-word text-xs font-semibold leading-5 ${mutedTextClass}`}>
                              {t('phoneShifts.unavailable', {
                                defaultValue: 'Phone shifts could not be checked. Check the connection and try again.',
                              })}
                            </div>
                          ) : (
                            <div className={`mt-3 grid gap-3 ${phoneShiftStaffRows.length > 1 ? 'xl:grid-cols-2' : 'grid-cols-1'}`}>
                              {phoneShiftStaffRows.map((row) => {
                                const rowCurrency = phoneShiftCurrency(row.currency, reportCurrency);
                                const money = (value: number | null) => (value === null ? '—' : formatCurrency(value, rowCurrency));
                                const phoneMarker = row.phoneState === 'deactivated'
                                  ? t('phoneShifts.phoneDeactivated', { defaultValue: 'phone deactivated' })
                                  : row.phoneState === 'removed'
                                    ? t('phoneShifts.phoneRemoved', { defaultValue: 'phone removed' })
                                    : null;
                                const statRows = [
                                  { key: 'orders', label: t('modals.zReport.orders'), value: row.ordersCount === null ? '—' : String(row.ordersCount), tone: strongTextClass },
                                  { key: 'sales', label: t('modals.zReport.sales'), value: money(row.salesTotal), tone: strongTextClass },
                                  { key: 'cash', label: t('modals.zReport.cash'), value: money(row.cashSales), tone: strongTextClass },
                                  { key: 'card', label: t('modals.zReport.card'), value: money(row.cardSales), tone: strongTextClass },
                                  { key: 'counted', label: t('modals.zReport.phoneShifts.countedCash', { defaultValue: 'Counted cash' }), value: money(row.countedCash), tone: row.countedCash === null ? 'text-yellow-700 dark:text-yellow-400' : mutedTextClass },
                                  // The till's count against what it should hold: "+" over, "-" short.
                                  {
                                    key: 'variance',
                                    label: t('modals.zReport.variance'),
                                    value: row.cashVariance === null
                                      ? '—'
                                      : Math.abs(row.cashVariance) < 0.005
                                        ? formatCurrency(0, rowCurrency)
                                        : `${row.cashVariance > 0 ? '+' : '-'}${formatCurrency(Math.abs(row.cashVariance), rowCurrency)}`,
                                    tone: row.cashVariance !== null && Math.abs(row.cashVariance) >= 0.005
                                      ? 'text-rose-500'
                                      : row.cashVariance === null ? 'text-yellow-700 dark:text-yellow-400' : zeroMoneyTone,
                                  },
                                ];
                                return (
                                  <article key={row.id} data-z-report-phone-shift={row.id} className={`rounded-xl border p-4! ${dashboardTileClass}`}>
                                    <div className="flex flex-wrap items-start justify-between gap-3">
                                      <div className="min-w-0">
                                        <div className={`truncate text-base font-bold ${strongTextClass}`}>{row.staffName}</div>
                                        <div className={`mt-1 wrap-break-word text-xs font-semibold ${softTextClass}`}>
                                          {phoneMarker ? `${row.phoneName} (${phoneMarker})` : row.phoneName} · {formatWindowDateTime(row.checkIn)} - {formatWindowDateTime(row.checkOut)}
                                        </div>
                                      </div>
                                      <div className="flex shrink-0 flex-wrap justify-end gap-2">
                                        {row.role && (
                                          <span className={`rounded-full border px-2.5 py-1 text-xs font-bold ${getRoleBadgeClasses(row.role)}`}>{translateRoleName(t, row.role)}</span>
                                        )}
                                        <span data-z-report-phone-shift-handover={row.handover ?? 'unknown'} className={`rounded-full border px-2.5 py-1 text-xs font-bold ${getHandoverBadgeClasses(row.handover)}`}>
                                          {row.handover
                                            ? t(`phoneShifts.handover.${row.handover}`, { defaultValue: PHONE_SHIFT_HANDOVER_LABELS[row.handover] })
                                            : '—'}
                                        </span>
                                      </div>
                                    </div>

                                    <div className="z-stat-lines">
                                      {statRows.map((stat) => (
                                        <div key={stat.key} className="min-w-0">
                                          <div className={`wrap-break-word text-xs font-bold leading-4 ${softTextClass}`}>{stat.label}</div>
                                          <div className={`mt-1 wrap-break-word text-base font-bold ${amountTone(stat.value, stat.tone, stat.key === 'variance')}`}>{stat.value}</div>
                                        </div>
                                      ))}
                                    </div>
                                    {row.keptTips && row.keptTips.totalCents > 0 && (
                                      <p className={'mt-3 text-sm font-semibold ' + strongTextClass}>
                                        {t('modals.staffShift.driverTipsKept', 'Tips kept')} · {money(row.keptTips.totalCents / 100)}
                                      </p>
                                    )}
                                    {row.keptTips && row.keptTips.payoutCents > 0 && (
                                      <p className={'mt-1 text-sm font-semibold ' + strongTextClass}>
                                        {t('modals.staffShift.drawerPayout', 'Drawer payout')} · {money(row.keptTips.payoutCents / 100)}
                                      </p>
                                    )}
                                  </article>
                                );
                              })}
                            </div>
                          )}
                        </ZReportReveal>
                      )}</AnimatePresence>
                      {/* Tips that went to a stylist of the order (salon, 21/10/2026): one row per
                          staff member, shown only when there is one. Stylists without a shift show here only. */}
                      <AnimatePresence initial={false}>{staffTipRows.length > 0 && (
                        <ZReportReveal as="div" key="z-reveal-14" {...revealMotion} data-z-report-staff-tips className="mt-5">
                          <h4 className={`text-base font-bold ${strongTextClass}`}>{t('salonStaff.tipsByStaff', { defaultValue: 'Tips by staff' })}</h4>
                          <div className="mt-3 grid gap-2 sm:grid-cols-2">
                            {staffTipRows.map((tip) => (
                              <div key={tip.staffId || tip.staffName} data-z-report-staff-tip={tip.staffId} className="flex min-w-0 items-center justify-between gap-3 rounded-2xl pos-glass-form-card p-3!">
                                <span className={`truncate text-sm font-bold ${strongTextClass}`}>{tip.staffName || tip.staffId}</span>
                                <span className={`shrink-0 text-base font-bold ${strongTextClass}`}>{formatMoney(tip.amount)}</span>
                              </div>
                            ))}
                          </div>
                        </ZReportReveal>
                      )}</AnimatePresence>
                    </ZReportReveal>
                  )}

                  {activeTab === 'orders' && (
                    <ZReportReveal as="section" key="z-reveal-15" {...tabMotion} data-z-report-orders-list>
                      <div className="z-order-heading">
                        <h3>{t('modals.zReport.orderDetails')}</h3>
                        <span className="z-result-count" aria-live="polite" aria-atomic="true">
                          {orderTypeFilter !== 'all' || paymentMethodFilter !== 'all'
                            ? `${filteredOrderDetails.length} / ${dayOrderDetailCount}`
                            : dayOrderDetailCount}
                        </span>
                        {zReport?.dayOrdersTruncated ? (
                          <span className={`text-xs font-semibold ${softTextClass}`}>{t('modals.zReport.ordersListTruncated')}</span>
                        ) : null}
                        <button
                          type="button"
                          onClick={handleExportOrdersReport}
                          className="pos-solid-btn pos-solid-btn--sm"
                        >
                          <Download className="h-4 w-4" aria-hidden="true" />
                          {t('modals.zReport.exportOrdersCSV')}
                        </button>
                      </div>
                      <div className="z-order-filters">
                        <ZOrderFilter
                          label={t('modals.zReport.type')}
                          options={orderTypeFilterOptions}
                          value={orderTypeFilter}
                          onChange={setOrderTypeFilter}
                        />
                        <ZOrderFilter
                          label={t('modals.zReport.payment')}
                          options={paymentMethodFilterOptions}
                          value={paymentMethodFilter}
                          onChange={setPaymentMethodFilter}
                        />
                      </div>
                      {filteredOrderDetails.length > 0 ? (
                        <table className="z-orders" aria-label={t('modals.zReport.orderDetails')}>
                          <thead>
                            <tr>
                              <th scope="col">{t('modals.zReport.orderNumber')}</th>
                              <th scope="col">{t('modals.zReport.time')}</th>
                              <th scope="col">{t('modals.zReport.staff')}</th>
                              <th scope="col">{t('modals.zReport.type')}</th>
                              <th scope="col">{t('modals.zReport.payment')}</th>
                              <th scope="col">{t('modals.zReport.amount')}</th>
                            </tr>
                          </thead>
                          <tbody key={`${orderTypeFilter}-${paymentMethodFilter}`}>
                            {filteredOrderDetails.map((order, index) => (
                              <tr key={order.id || index}>
                                <th scope="row">
                                  {[reportOrderNumber(order), order.tableNumber || paymentBlockerByOrderId.get(order.id)?.tableNumber].filter(Boolean).join(' · ')}
                                </th>
                                <td className="z-order-time">{formatTime(order.createdAt)}</td>
                                <td className="z-order-staff">
                                  {[
                                    order.staffName,
                                    order.platform
                                      ? t('modals.zReport.platformOrderSource', { platform: order.platform })
                                      : null,
                                  ].filter(Boolean).join(' · ') || '—'}
                                </td>
                                <td className="z-order-type">{localizeZReportOrderType(order.orderType, t)}</td>
                                <td className="z-order-payment">
                                  <span>
                                    {order.paymentMethod === 'cash' && <CashHandIcon className="h-5 w-5 shrink-0" />}
                                    {order.paymentMethod === 'card' && <CardsIcon className="h-5 w-5 shrink-0" />}
                                    {localizeZReportPaymentLabel(order.paymentMethod, t)}
                                  </span>
                                </td>
                                <td className={`z-order-amount ${amountTone(order.amount)}`}>
                                  {formatCurrency(order.amount, order.currency ?? reportCurrency)}
                                </td>
                              </tr>
                            ))}
                          </tbody>
                        </table>
                      ) : (
                        <div role="status" className={`z-no-orders ${softTextClass}`}>
                          <Receipt className="h-7 w-7" aria-hidden="true" />
                          {t('modals.zReport.noOrdersMatchFilter')}
                        </div>
                      )}
                    </ZReportReveal>
                  )}

                  {activeTab === 'review' && (
                    <ZReportReveal as="div" key="z-reveal-16" {...tabMotion} className="space-y-3">
                      <section data-z-report-review-money-overview>
                        <dl data-z-report-earned-source className="z-review-counts">
                          {[
                            [t('modals.zReport.orders', { defaultValue: 'Orders' }), totalOrders],
                            [t('modals.zReport.totalShifts'), totalShiftCount],
                            [t('modals.zReport.openShifts'), activeShiftCount],
                            [t('modals.zReport.closedShifts'), closedShiftCount],
                          ].map(([label, value]) => (
                            <div key={label}>
                              <dt className={softTextClass}>{label}</dt>
                              <dd className={strongTextClass}>{value}</dd>
                            </div>
                          ))}
                        </dl>
                        <div className="z-review-totals">
                          <div className="z-review-sales min-w-0 rounded-2xl pos-glass-form-card">
                            <div className={`z-review-label ${softTextClass}`}>
                              {t('modals.zReport.tabs.overview', { defaultValue: 'Overview' })}
                            </div>
                            <div className="mt-2">
                              <div className="min-w-0">
                                <div className={`wrap-break-word text-sm font-bold ${mutedTextClass}`}>
                                  {t('modals.zReport.actualEarned')}
                                </div>
                                <div className={`z-review-amount wrap-break-word font-bold tabular-nums ${amountTone(collectedTotal, moneyInTone)}`}>
                                  {formatMoney(collectedTotal)}
                                </div>
                                {lateLine}
                                {tenderLines ? <div className="mt-3">{renderTenderLines()}</div> : <>
                                <div data-z-report-revenue-split className="mt-3 grid grid-cols-2 gap-2 sm:grid-cols-3">
                                  {revenueSplitTiles.map((tile) => (
                                    <div key={tile.key} className={`min-w-0 rounded-xl border p-2! ${dashboardTileClass}`}>
                                      <div className={`flex min-w-0 items-center gap-1.5 text-[11px] font-bold ${softTextClass}`}>
                                        {'Glyph' in tile && tile.Glyph ? <tile.Glyph className="h-4 w-4 shrink-0" /> : null}
                                        <span className="truncate">{tile.key === 'twint' ? <img src={twintLogo} alt="TWINT" className="h-5 mx-auto rounded-sm" /> : tile.label}</span>
                                      </div>
                                      <div className={`mt-0.5 truncate text-base font-bold ${amountTone(tile.amount, moneyInTone)}`}>{tile.value}</div>
                                    </div>
                                  ))}
                                </div>
                                <div className={`mt-1 wrap-break-word text-[11px] font-semibold ${softTextClass}`}>
                                  {t('modals.zReport.revenueSplitHint')}
                                </div>
                                </>}
                              </div>
                            </div>
                          </div>

                          {/* Founder 31/10 («έλεγξε το όλο»): one card for the drawer's cash, opening to expected.
                              It replaces four tall cards (one repeated the headline) and a strip that mixed card
                              money into the cash flow. */}
                          <div data-z-report-cash-flow className={`min-w-0 rounded-2xl border ${dashboardTileClass}`}>
                            <div className={`z-review-label ${softTextClass}`}>
                              {t('modals.zReport.cashFlow', { defaultValue: 'Cash Flow' })}
                            </div>
                            <dl className="z-drawer-rows">
                              {moneyFlowRows.map((row) => {
                                const result = row.key === 'expected' || row.key === 'giftExpected';
                                return (
                                  <div key={row.key} data-z-drawer-row={result ? 'expected' : row.key} className={`flex items-baseline justify-between gap-3 py-2 ${result ? 'text-base' : 'text-sm'}`}>
                                    <dt className={`min-w-0 wrap-break-word font-semibold ${result ? strongTextClass : softTextClass}`}>{row.label}</dt>
                                    <dd className={`shrink-0 font-bold tabular-nums ${amountTone(row.value, row.tone, row.key === 'variance')}`}>{row.value}</dd>
                                  </div>
                                );
                              })}
                            </dl>
                          </div>
                        </div>
                      </section>

                      {/* Round 312: the at-a-glance checks live in the compact checks row above the tabs. Here
                          we drill into ONLY the checks that still need action (so a clean day stays short),
                          keep the full payment-blocker resolve panel for real blockers, and show a brief
                          all-clear when the day is ready -- no green-tick walls. */}
                      <AnimatePresence initial={false}>{closeoutChecklistItems.filter((item) => item.state !== 'ready'
                        && !(item !== firstBlocker && item.description === closeoutSubtitle && !item.details?.length
                          && item.key !== 'phone-shifts' && item.key !== 'fiscal' && item.key !== 'driver-checkout')
                        && !(singleStaffAction && item.key === 'staff')).map((item) => {
                        const action = checklistActions[item.key];
                        const busy = (item.key === 'fiscal' && retryingFiscalQueue)
                          || (item.key === 'phone-shifts' && phoneShiftsReading)
                          || (item.key === 'sync' && sendingFinancialData);
                        return (
                        <ZReportReveal as="div" {...revealMotion} key={item.key} data-z-blocker-row={item.key} tabIndex={-1} className={`flex items-start gap-3 rounded-2xl border p-3! ${dashboardInsetClass}`}>
                          <div className="shrink-0">{renderChecklistIcon(item.state)}</div>
                          <div className="min-w-0 flex-1">
                            <div className={`wrap-break-word text-sm font-bold ${strongTextClass}`}>{item.label}</div>
                            <div className={`mt-0.5 wrap-break-word text-xs font-semibold leading-5 ${mutedTextClass}`}>{item.description}</div>
                            <AnimatePresence initial={false}>{item.details && item.details.length > 0 && (
                              <ZReportReveal as="ul" key="z-reveal-18" {...revealMotion} data-z-report-checklist-details={item.key} className="mt-1.5 space-y-0.5">
                                {item.details.map((line, index) => (
                                  <li key={`${item.key}-${index}`} className={`wrap-break-word text-xs font-bold leading-5 ${strongTextClass}`}>
                                    {line}
                                  </li>
                                ))}
                              </ZReportReveal>
                            )}</AnimatePresence>
                          </div>
                          {action ? (
                            <button
                              type="button"
                              data-z-report-phone-shifts-retry={item.key === 'phone-shifts' && phoneShiftsUnavailable ? '' : undefined}
                              data-z-report-fiscal-retry={item.key === 'fiscal' ? '' : undefined}
                              onClick={action.onClick}
                              disabled={action.disabled}
                              aria-busy={busy}
                              className={`inline-flex min-h-touch shrink-0 items-center gap-1.5 rounded-xl border px-3 text-xs font-bold transition ${glassControlClass} ${action.disabled ? 'cursor-not-allowed opacity-60' : ''}`}
                            >
                              {busy && <RefreshCw className="h-4 w-4 animate-spin" aria-hidden="true" />}
                              {action.label}
                            </button>
                          ) : (
                            <span
                              className={`inline-flex shrink-0 items-center gap-1.5 rounded-full border px-2.5 py-1 text-[11px] font-bold ${mutedTextClass}`}
                            >
                              <span aria-hidden="true" className={`h-1.5 w-1.5 rounded-full ${
                                item.state === 'error' ? 'bg-rose-500' : item.state === 'pending' ? 'bg-zinc-400' : 'bg-amber-500'
                              }`} />
                              {item.actionLabel ?? closeoutStateLabel(item.state)}
                            </span>
                          )}
                        </ZReportReveal>
                        );
                      })}</AnimatePresence>

                      {/* The queued fiscal receipts behind the fiscal blocker:
                          order and receipt number, attempts, last error. What
                          support needs, without the payload (29/09/2026). */}
                      <AnimatePresence initial={false}>{fiscalQueueBlocking && fiscalQueue && fiscalQueue.rows.length > 0 && (
                        <ZReportReveal as="section" key="z-reveal-19" {...revealMotion}
                          data-z-report-fiscal-queue
                          className="rounded-2xl pos-glass-form-card p-4!"
                        >
                          <div className={`mb-2 text-xs font-bold uppercase tracking-[0.12em] ${softTextClass}`}>
                            {t('modals.zReport.fiscalQueue.listTitle', {
                              count: fiscalQueueCount,
                              defaultValue: 'Fiscal submissions waiting ({{count}})',
                            })}
                          </div>
                          <div className="space-y-1">
                            {fiscalQueue.rows.map((row) => (
                              <div
                                key={row.queueItemId}
                                className={`flex flex-wrap items-center justify-between gap-2 text-xs font-semibold ${mutedTextClass}`}
                              >
                                <span className="min-w-0 truncate">
                                  {row.receiptNumber || row.orderId}
                                </span>
                                <span className="shrink-0 tabular-nums">
                                  {t('modals.zReport.fiscalQueue.attempts', {
                                    attempts: row.attempts,
                                    max: row.maxRetries,
                                    defaultValue: 'Attempts {{attempts}}/{{max}}',
                                  })}
                                </span>
                                {row.lastError && (
                                  <span className={`w-full wrap-break-word text-[11px] ${softTextClass}`}>
                                    {row.lastError}
                                  </span>
                                )}
                              </div>
                            ))}
                          </div>
                        </ZReportReveal>
                      )}</AnimatePresence>

                      {/* Reconciliation: the order side of the day next to the
                          payment side, and the money between them. The two are
                          never added together -- platform turnover already
                          lives inside both. Shown whenever they disagree or a
                          closed day's orders were held back, so a EUR 531 gap
                          can never again be invisible on a green checklist. */}
                      <AnimatePresence initial={false}>{integrity && (integrity.blockingFindings > 0
                        || Math.abs(integrity.unexplainedDifference ?? integrity.difference ?? 0) >= 0.01
                        || (integrity.refundedOrders?.orders ?? 0) > 0
                        || (integrity.chargedToRoom?.orders ?? 0) > 0
                        || (integrity.roomChargesCollected?.amount ?? 0) > 0
                        || (integrity.carriedOverFromClosedDays?.orders ?? 0) > 0
                        || (integrity.unclassifiedPlatforms?.length ?? 0) > 0) && (
                        <ZReportReveal as="section" key="z-reveal-20" {...revealMotion} className={`rounded-2xl border p-4! ${integrity.reconciled
                          ? dashboardInsetClass
                          : 'pos-glass-form-card'}`}>
                          <div className={`mb-2 text-xs font-bold uppercase tracking-[0.12em] ${softTextClass}`}>
                            {t('modals.zReport.reconciliationTitle', { defaultValue: 'Reconciliation' })}
                          </div>
                          <div className="grid grid-cols-2 gap-2 md:grid-cols-4">
                            <div className="min-w-0 pos-glass-form-card p-2.5!">
                              <div className={`truncate text-[11px] font-bold ${softTextClass}`}>
                                {t('modals.zReport.orderTurnover', { defaultValue: 'Order turnover' })}
                              </div>
                              <div className={`mt-1 truncate text-sm font-bold ${amountTone(integrity.orderTurnover ?? 0, moneyInTone)}`}>
                                {formatMoney(integrity.orderTurnover ?? 0)}
                              </div>
                            </div>
                            <div className="min-w-0 pos-glass-form-card p-2.5!">
                              <div className={`truncate text-[11px] font-bold ${softTextClass}`}>
                                {t('modals.zReport.paymentCoverage')}
                              </div>
                              <div className={`mt-1 truncate text-sm font-bold ${amountTone(integrity.paymentCoverage ?? 0, moneyInTone)}`}>
                                {formatMoney(integrity.paymentCoverage ?? 0)}
                              </div>
                            </div>
                            <div className="min-w-0 pos-glass-form-card p-2.5!">
                              <div className={`truncate text-[11px] font-bold ${softTextClass}`}>
                                {t('modals.zReport.reconciliationDifference', { defaultValue: 'Difference' })}
                              </div>
                              {/* Colour on what is UNEXPLAINED, not on raw
                                  arithmetic: a normal refund leaves a real
                                  difference and must not read as a gap. */}
                              <div className={`mt-1 truncate text-sm font-bold ${amountTone(integrity.difference ?? 0, Math.abs(integrity.unexplainedDifference ?? integrity.difference ?? 0) >= 0.01
                                ? 'text-rose-500'
                                : moneyInTone)}`}>
                                {formatMoney(integrity.difference ?? 0)}
                              </div>
                              <AnimatePresence initial={false}>{(integrity.refundedOrders?.orders ?? 0) > 0 && (
                                <ZReportReveal as="div" key="z-reveal-21" {...revealMotion} className={`mt-0.5 truncate text-[11px] font-semibold ${mutedTextClass}`}>
                                  {t('modals.zReport.reconciliationExplainedByRefunds', {
                                    amount: formatMoney(integrity.explainedDifference ?? 0),
                                    defaultValue: '{{amount}} explained by refunds',
                                  })}
                                </ZReportReveal>
                              )}</AnimatePresence>
                              {/* Hotel simulation #59: orders on guest folios are paid at
                                  checkout, not a missing payment. */}
                              <AnimatePresence initial={false}>{(integrity.chargedToRoom?.orders ?? 0) > 0 && (
                                <ZReportReveal as="div" key="z-reveal-21-room" {...revealMotion} className={`mt-0.5 truncate text-[11px] font-semibold ${mutedTextClass}`}>
                                  {t('modals.zReport.reconciliationChargedToRooms', {
                                    amount: formatMoney(integrity.chargedToRoom?.amount ?? 0),
                                    count: integrity.chargedToRoom?.orders ?? 0,
                                    defaultValue: '{{amount}} charged to rooms',
                                  })}
                                </ZReportReveal>
                              )}</AnimatePresence>
                              <AnimatePresence initial={false}>{(integrity.roomChargesCollected?.amount ?? 0) > 0 && (
                                <ZReportReveal as="div" key="z-reveal-21-room-in" {...revealMotion} className={`mt-0.5 truncate text-[11px] font-semibold ${mutedTextClass}`}>
                                  {t('modals.zReport.reconciliationRoomChargesCollected', {
                                    amount: formatMoney(integrity.roomChargesCollected?.amount ?? 0),
                                    defaultValue: '{{amount}} collected from room bills',
                                  })}
                                </ZReportReveal>
                              )}</AnimatePresence>
                            </div>
                            <div className="min-w-0 pos-glass-form-card p-2.5!">
                              <div className={`truncate text-[11px] font-bold ${softTextClass}`}>
                                {t('modals.zReport.reconciliationOrdersAffected', { defaultValue: 'Orders affected' })}
                              </div>
                              <div className={`mt-1 truncate text-sm font-bold ${amountTone(integrity.blockingFindings ?? 0, moneyOutTone)}`}>
                                {integrity.blockingFindings ?? 0}
                              </div>
                            </div>
                          </div>
                          <AnimatePresence initial={false}>{Array.isArray(integrity.findingsByReason) && integrity.findingsByReason.length > 0 && (
                            <ZReportReveal as="div" key="z-reveal-22" {...revealMotion} className="mt-3 space-y-1">
                              {reviewReasons.map((reason) => (
                                <div key={reason.reasonCode} className={`flex items-center justify-between text-xs font-semibold ${mutedTextClass}`}>
                                  <span className="truncate">
                                    {reason.label || t('modals.zReport.reconciliationReasonFallback')}
                                  </span>
                                  <span className="shrink-0 tabular-nums">
                                    {reason.orders} · {formatMoney(reason.difference)}
                                  </span>
                                </div>
                              ))}
                            </ZReportReveal>
                          )}</AnimatePresence>
                          <AnimatePresence initial={false}>{(integrity.carriedOverFromClosedDays?.orders ?? 0) > 0 && (
                            <ZReportReveal as="div" key="z-reveal-23" {...revealMotion} className={`mt-3 text-xs font-semibold leading-5 ${mutedTextClass}`}>
                              {t('modals.zReport.reconciliationCarriedOver', {
                                count: integrity.carriedOverFromClosedDays?.orders ?? 0,
                                amount: formatMoney(integrity.carriedOverFromClosedDays?.amount ?? 0),
                                defaultValue:
                                  '{{count}} order(s) worth {{amount}} belong to a day an earlier Z already closed and are excluded from these totals.',
                              })}
                            </ZReportReveal>
                          )}</AnimatePresence>
                          {/* These totals include orders whose source is unrecognized.
                              The payload supplies an internal identifier for diagnostics. */}
                          <AnimatePresence initial={false}>{(integrity.unclassifiedPlatforms?.length ?? 0) > 0 && (
                            <ZReportReveal as="div" key="z-reveal-24" {...revealMotion} className={`mt-3 text-xs font-semibold leading-5 ${mutedTextClass}`}>
                              <div>
                                {t('modals.zReport.reconciliationUnclassifiedSources')}
                              </div>
                              {(integrity.unclassifiedPlatforms ?? []).map((entry) => (
                                <div key={entry.source} className="mt-1 flex items-center justify-between">
                                  <span className="truncate">{t('modals.zReport.reconciliationUnclassifiedSource')}</span>
                                  <span className="shrink-0 tabular-nums">
                                    ×{entry.orders} · {formatMoney(entry.amount)}
                                  </span>
                                </div>
                              ))}
                            </ZReportReveal>
                          )}</AnimatePresence>
                        </ZReportReveal>
                      )}</AnimatePresence>

                      <AnimatePresence initial={false}>{Boolean(zReport?.discardedCorrections?.length) && (
                        <ZReportReveal as="section" key="z-reveal-25" {...revealMotion} data-testid="z-discarded-corrections" className={`rounded-2xl border p-4! ${modalInsetClassName}`}>
                          <h3 className="font-semibold">{t('modals.zReport.discardedCorrections')}</h3>
                          {zReport?.discardedCorrections?.map((entry, index) => (
                            <div key={index} className="mt-2 flex flex-wrap gap-2 text-sm">
                              <span>{entry.orderNumber ? formatGridOrderNumber({ orderNumber: entry.orderNumber }) : '—'}</span>
                              <span>{entry.action === 'none' ? '—' : t(`modals.menu.${entry.action === 'refund' ? 'editDiscardRefund' : 'editDiscardCollect'}`)}</span>
                              <span>{entry.method ? localizeZReportPaymentLabel(entry.method, t) : '—'}</span>
                              <span>{formatMoney(entry.amountCents / 100)}</span>
                              <span>{entry.actorName || '—'}</span>
                              <span>{formatTime(entry.at)}</span>
                            </div>
                          ))}
                        </ZReportReveal>
                      )}</AnimatePresence>

                      {repairPending && (
                        <div className="space-y-1">
                          <p className="font-bold">{t('repairs.money.replayPending')}</p>
                          <p>{t('repairs.money.contactSupport')}</p>
                        </div>
                      )}
                      {repairChecks.map(entry => (
                        <section key={entry.operationId} data-testid={`repair-hand-check-${entry.operationId}`}
                          className={`space-y-2 rounded-2xl border p-4! ${modalInsetClassName}`}>
                          <h3 className="font-bold">{t('repairs.money.handCheck.title')}</h3>
                          <p>{t('repairs.money.handCheck.body')}</p>
                          <p className="font-bold tabular-nums">{[
                            entry.repairNumber || entry.repairId, entry.staffName, formatWindowDateTime(entry.takenAt),
                            entry.direction === 'refund' ? t('repairs.money.refundAmount') : null,
                            entry.amountMinor != null ? formatMoney(entry.amountMinor / 100) : null,
                            entry.method === 'cash' ? t('modals.zReport.cash') : entry.method === 'card' ? t('modals.zReport.card') : null,
                            entry.method === 'digital_wallet' ? t('payment.methods.mobile') : entry.method === 'other' ? t('payment.methods.other') : null,
                          ].filter(Boolean).join(' · ')}</p>
                          <button type="button" disabled={Boolean(resolvingBlockerKey)}
                            className="min-h-touch rounded-2xl bg-(--pos-s-yellow) px-3 py-2 font-bold text-black active:scale-[0.98]"
                            onClick={() => void checkRepairPayment(entry.operationId)}>
                            {t('repairs.money.handCheck.action')}
                          </button>
                        </section>
                      ))}
                      {(zReport?.repairCheckedCount ?? 0) > 0 && (
                        <p data-testid="repair-checked-count">{t('repairs.money.handCheck.reportLine')} · {zReport?.repairCheckedCount}</p>
                      )}

                      <AnimatePresence initial={false}>{effectivePaymentBlockers.length > 0 && (
                        <ZReportReveal as="div" key="payment-blockers" {...revealMotion}><UnsettledPaymentBlockersPanel
                          blockers={effectivePaymentBlockers}
                          currency={reportCurrency}
                          title={t('modals.zReport.paymentIntegrityTitle', {
                            defaultValue: 'Orders to settle before the Z',
                          })}
                          helperText={t('modals.zReport.paymentIntegrityResolveHelper', {
                            defaultValue:
                              'Follow the instruction beside each order. Try closing the day again.',
                          })}
                          onResolveBlocker={handleResolveBlocker}
                          onResolveSetAsidePayment={(blocker, due) => {
                            setConfirmedDue(due);
                            setSetAsideConfirmation(blocker);
                          }}
                          onSaveUnsavedPayment={(blocker) => { void handleSaveUnsavedAgain(blocker); }}
                          onResolveUnsavedPayment={setUnsavedConfirmation}
                          onCloseHeldEdit={(blocker) => { void handleCloseHeldEdit(blocker); }}
                          onDiscardHeldEdit={setDiscardHeldEdit}
                          onResolveTwintReturned={(blocker) => { setTwintReturnReference(''); setTwintReturnPin(''); setTwintReturnError(null); setTwintReturn(blocker); }}
                          resolvingKey={resolvingBlockerKey}
                        /></ZReportReveal>
                      )}</AnimatePresence>

                      <AnimatePresence initial={false}>{twintReturned.length > 0 && (
                        <ZReportReveal as="div" key="z-reveal-27" {...revealMotion}
                          data-testid="z-twint-returned-outside-pos"
                          className={`rounded-2xl border px-4! py-3! text-sm ${modalInsetClassName}`}
                        >
                          <div className={`flex items-center justify-between gap-3 font-bold ${strongTextClass}`}>
                            <span>{t('twintPayment.returned.zLine', { defaultValue: 'TWINT receipts returned outside the POS' })}</span>
                            <span className="tabular-nums">
                              {twintReturned.length} · {formatCurrency(twintReturnedCents / 100, 'CHF')}
                            </span>
                          </div>
                          <p className={`mt-1 text-xs ${softTextClass}`}>
                            {t('twintPayment.returned.zNote', { defaultValue: 'Not counted in sales or drawer cash.' })}
                          </p>
                        </ZReportReveal>
                      )}</AnimatePresence>

                      <AnimatePresence initial={false}>{closeoutReady && (
                        <ZReportReveal as="div" key="z-reveal-28" {...revealMotion} className="rounded-2xl pos-glass-form-card p-4! text-center text-sm font-bold text-emerald-700 dark:text-emerald-200">
                          {t('modals.zReport.clarity.readyHint', { defaultValue: 'Everything checks out -- submit to admin.' })}
                        </ZReportReveal>
                      )}</AnimatePresence>
                      {zReport && activityOpenedAt > 0 && (
                        <ZOrderActivityChart report={zReport} orders={dayOrderDetails} openedAt={activityOpenedAt} />
                      )}
                    </ZReportReveal>
                  )}
                </ZReportReveal>
              )}
            </div>
        </div>
      </div>
    </LiquidGlassModal>
    {setAsideConfirmation && (
    <ConfirmDialog
      isOpen
      onClose={() => setSetAsideConfirmation(null)}
      onConfirm={() => { void handleConfirmSetAsideReturned(); }}
      variant="warning"
      title={confirmedDue ? t('paymentReview.difference.action') : t('modals.zReport.setAsideConfirmTitle', { defaultValue: 'Money given back?' })}
      message={confirmedDue ? t('paymentReview.difference.quote', { amount: formatMoney(returnAmount) })
        : t('modals.zReport.setAsideConfirmMessage', {
        amount: formatMoney(setAsideConfirmation?.reviewPayment?.amount ?? 0),
        method: getLocalizedPaymentMethod(setAsideConfirmation?.reviewPayment?.method ?? '', t),
        order: setAsideConfirmation ? getPaymentBlockerOrderNumber(setAsideConfirmation) : '',
        defaultValue:
          'Confirm that {{amount}} ({{method}}) for order {{order}} was given back to the customer. It stays out of the totals.',
      })}
      confirmText={t('modals.zReport.setAsideConfirmAction', { defaultValue: 'Confirm' })}
      cancelText={t('common.actions.cancel', { defaultValue: 'Cancel' })}
    />
    )}
    {unsavedConfirmation && (
    <ConfirmDialog
      isOpen
      onClose={() => setUnsavedConfirmation(null)}
      onConfirm={() => { void handleConfirmUnsavedReturned(); }}
      variant="warning"
      title={t('modals.zReport.unsavedConfirmTitle', { defaultValue: 'Money given back?' })}
      message={isNewOrderCheckoutBlocker(unsavedConfirmation)
        ? t('modals.zReport.unsavedConfirmMessageNewOrder', {
          amount: formatMoney(unsavedConfirmation?.unsavedPayment?.amount ?? 0),
          defaultValue:
            'Confirm that the {{amount}} charged for a new order this till never saved was given back to the customer. The order and its payment will not be saved.',
        })
        : t('modals.zReport.unsavedConfirmMessage', {
          amount: formatMoney(unsavedConfirmation?.unsavedPayment?.amount ?? 0),
          order: unsavedConfirmation ? getPaymentBlockerOrderNumber(unsavedConfirmation) : '',
          defaultValue:
            'Confirm that the {{amount}} charged for order {{order}} was given back to the customer. The payment will not be saved, and the order stays as it is.',
        })}
      confirmText={t('modals.zReport.unsavedConfirmAction', { defaultValue: 'Confirm' })}
      cancelText={t('common.actions.cancel', { defaultValue: 'Cancel' })}
    />
    )}
    {twintReturn && (
    <ConfirmDialog
      isOpen
      onClose={closeTwintReturn}
      onConfirm={() => { void handleConfirmTwintReturned(); }}
      variant="warning"
      title={t('twintPayment.returned.title', { defaultValue: 'TWINT receipt returned outside the POS' })}
      message={t('twintPayment.returned.body', {
        amount: formatCurrency((twintReturn.unsavedPayment?.amountCents ?? 0) / 100, twintReturn.unsavedPayment?.currency || 'CHF'),
        defaultValue:
          'Only if the customer got the {{amount}} back through TWINT outside the POS. Nothing is charged or refunded here. A manager confirms it and it is kept out of sales and drawer cash.',
      })}
      details={(
        <div className="pos-glass-form-card space-y-3">
          <label className="block space-y-2">
            <span className="block text-xs font-semibold liquid-glass-modal-text-muted">
              {t('twintPayment.returned.referenceLabel', { defaultValue: 'Reference (required)' })}
            </span>
            <input
              type="text"
              value={twintReturnReference}
              maxLength={200}
              autoComplete="off"
              data-testid="twint-return-reference"
              onChange={(event) => { setTwintReturnReference(event.target.value); setTwintReturnError(null); }}
              placeholder={t('twintPayment.returned.referencePlaceholder', { defaultValue: 'TWINT refund reference or note' })}
              className="liquid-glass-modal-input pos-glass-field min-h-touch w-full rounded-lg px-3 py-2"
            />
          </label>
          <label className="block space-y-2">
            <span className="block text-xs font-semibold liquid-glass-modal-text-muted">
              {t('twintPayment.returned.managerPin', { defaultValue: 'Manager PIN' })}
            </span>
            <input
              type="password"
              inputMode="numeric"
              value={twintReturnPin}
              maxLength={8}
              autoComplete="off"
              data-testid="twint-return-manager-pin"
              onChange={(event) => { setTwintReturnPin(event.target.value.replace(/\D/g, '')); setTwintReturnError(null); }}
              className="liquid-glass-modal-input pos-glass-field min-h-touch w-full rounded-lg px-3 py-2"
            />
          </label>
          {twintReturnError && <span role="alert" className="block text-red-600 dark:text-red-300">{twintReturnError}</span>}
        </div>
      )}
      confirmText={t('twintPayment.returned.confirm', { defaultValue: 'Confirm return' })}
      cancelText={t('common.actions.cancel', { defaultValue: 'Cancel' })}
    />
    )}
    {isOpen && exportDialogIntent && (
    <ZReportExportDialog
      isOpen
      onClose={() => setExportDialogIntent(null)}
      shownReport={zReport}
      intent={exportDialogIntent}
    />
    )}
    {isOpen && blockedOrderId && (
      <Suspense fallback={<p className="sr-only" role="status">{t('common.loading')}</p>}>
        <BlockedOrderDetails isOpen orderId={blockedOrderId} onClose={() => {
          setBlockedOrderId(null);
          setResolveFeedback(null);
          setReportReloadVersion((version) => version + 1);
        }} />
      </Suspense>
    )}
    {recordBlocker.confirmDialog}
    <DiscardEditConfirmation isOpen={discardHeldEdit !== null} onClose={() => setDiscardHeldEdit(null)}
      onDiscard={async () => { if (discardHeldEdit) await handleCloseHeldEdit(discardHeldEdit, true); }} />
    {confirmationModal}
    </CashierRecovery>
  );

};

export default ZReportModal;
