import type { KeptTips } from '../utils/kept-tips';
import type { DriverCollections } from '../../../../shared/reports/driver-checkout';
import type { ZVatBreakdown } from '../../../../shared/reports/z-vat-breakdown';
// Report-related types for the POS renderer

import type { ZReportIntegrity } from '../../lib/ipc-contracts';

export type { ZReportIntegrity };

/**
 * One row of the Z builder's day-level order list (`ZReportData.dayOrders`).
 * Platform orders (efood/wolt…) have no staff shift, so `staffName` is null
 * and `platform` names the source instead; `paymentMethod` uses the
 * `paymentsBreakdown` bucket names for platform-settled tenders
 * (`platform_online` / `platform_cod`).
 */
export interface ZReportDayOrder {
  currency?: string | null;
  id: string;
  orderNumber: string;
  orderType: string;
  tableNumber?: string | null;
  deliveryAddress?: string | null;
  amount: number;
  paymentMethod?: string | null;
  paymentStatus?: string | null;
  status: string;
  createdAt: string;
  platform?: string | null;
  platformFleet?: boolean;
  staffShiftId?: string | null;
  staffName?: string | null;
}

/** One queued fiscal receipt, as the Z preview lists it (no payload). */
export interface ZReportFiscalQueueRow {
  queueItemId: string;
  orderId: string;
  receiptNumber?: string | null;
  status: string;
  attempts: number;
  maxRetries: number;
  createdAt: string;
  lastAttempt?: string | null;
  nextRetryAt?: string | null;
  lastError?: string | null;
}

/** `ZReportData.fiscalQueue`: the fiscal close-day guard's view of the Z. */
export interface ZReportFiscalQueue {
  count: number;
  /** `active` | `inactive` | `unknown` — the verdict the guard applied. */
  activeVerdict: string;
  blocking: boolean;
  branchId: string;
  reportDate: string;
  periodStartAt: string;
  cutoffAt?: string | null;
  rows: ZReportFiscalQueueRow[];
}

/** How a phone till was handed over to the Main (founder rule 13/10/2026). */
export type ZReportPhoneShiftHandover = 'received' | 'pending' | 'none' | 'not_counted';

/**
 * One phone shift of the Main's unit, as a committed Z stores it
 * (`report_json.phoneShifts`, written by the native Z stage from the
 * readiness `closed_shifts`; founder rule 13/10/2026: phones always hand over
 * to the Main). Phone staff never enter `staffReports` or any total. Amounts
 * may be null; `<name>_cents` is authoritative when present.
 */
export interface ZReportPhoneShift {
  keptTips?: KeptTips;
  staffShiftId: string;
  staffId?: string | null;
  staffName?: string | null;
  role?: string | null;
  terminalId?: string | null;
  terminalName?: string | null;
  /** `false` for a deactivated phone, `null` when its terminal row is gone. */
  terminalActive?: boolean | null;
  checkIn?: string | null;
  checkOut?: string | null;
  status?: 'closed' | 'abandoned' | null;
  currency?: string | null;
  ordersCount?: number | null;
  salesTotal?: number | null;
  salesTotal_cents?: number | null;
  cashSales?: number | null;
  cashSales_cents?: number | null;
  cardSales?: number | null;
  cardSales_cents?: number | null;
  openingCash?: number | null;
  openingCash_cents?: number | null;
  countedCash?: number | null;
  countedCash_cents?: number | null;
  expectedCash?: number | null;
  expectedCash_cents?: number | null;
  cashVariance?: number | null;
  cashVariance_cents?: number | null;
  /** `null` when the stored value is not a known state. */
  handover?: ZReportPhoneShiftHandover | null;
  closedBy?: 'main' | 'phone' | null;
  receivedAt?: string | null;
}

export interface TodayStatistics {
  totalOrders: number;
  totalSales: number;
  cashSales: number;
  cardSales: number;
  avgOrderValue?: number;
  completionRate?: number;
}

export interface SalesTrendData {
  date: string; // ISO date
  orders: number;
  revenue: number;
  avgOrderValue: number;
}

export interface TopItemData {
  menuItemId?: string;
  categoryId?: string | null;
  name: string;
  quantity: number;
  revenue: number;
  percentage?: number;
}

export interface StaffPerformance {
  currency?: string | null;
  staffId: string;
  name: string;
  role?: string;
  hours?: number;
  orders?: number;
  sales?: number;
  variance?: number;
  expenses?: number;
  deliveries?: number;
}

export interface HourlySalesData {
  hour: number;
  orders: number;
  revenue: number;
}

export interface PaymentMethodBreakdown {
  cash: {
    count: number;
    total: number;
  };
  card: {
    count: number;
    total: number;
  };
  twint?: { count: number; total: number };
  other?: { count: number; total: number };
}

export interface OrderTypeBreakdown {
  delivery: {
    count: number;
    total: number;
  };
  instore: {
    count: number;
    total: number;
  };
}

/**
 * One gift-bound drawer close frozen into the Z report (native `gift_close_report_v1`).
 * Every figure comes from the adopted canonical proof; `expected = ordinaryExpected +
 * giftLiabilityCash` and `variance = counted - expected`. Money stays in `currency`.
 */
export interface ZReportGiftCloseOriginal {
  shiftId: string;
  drawerId: string;
  staffId: string;
  staffName: string | null;
  /** Proof public terminal id. */
  terminalId: string;
  currency: string;
  ordinaryExpected: number;
  ordinaryExpected_cents: number;
  giftLiabilityCash: number;
  giftLiabilityCash_cents: number;
  expected: number;
  expected_cents: number;
  counted: number;
  counted_cents: number;
  variance: number;
  variance_cents: number;
  ordinaryAdjustment_cents: number;
  drawerVersion?: number | string | null;
  provenance: {
    contract: 'gift_closing_v1' | string;
    status: 'confirmed' | string;
    localClosedAt?: string | null;
    canonicalClosedAt?: string | null;
    confirmedAt?: string | null;
    adoptedAt?: string | null;
  };
}

export type ZReportGiftCloseBlockerCode =
  | 'GIFT_CLOSE_PROOF_PENDING'
  | 'GIFT_CLOSE_PROOF_UNAVAILABLE'
  | 'GIFT_CLOSE_PROOF_MISMATCH'
  | 'GIFT_CLOSE_JOURNAL_MISSING'
  | 'GIFT_OPENING_UNCONFIRMED';

/** A gift-bound drawer close without confirmed canonical proof; it holds the Z report open. */
export interface ZReportGiftCloseBlocker {
  code: ZReportGiftCloseBlockerCode | string;
  shiftId?: string | null;
  drawerId?: string | null;
  staffId?: string | null;
  staffName?: string | null;
  pendingReason?: string | null;
}

/**
 * `reportJson.giftFinancialClose`: present only when the window has a gift-bound drawer or
 * blocker. Gift card cash is a drawer liability, never sales, tender or tax. Persisted
 * reports are always `ready` with no blockers.
 */
export interface ZReportGiftFinancialClose {
  contract: 'gift_close_report_v1' | string;
  ready: boolean;
  giftLiabilityCash: number;
  giftLiabilityCash_cents: number;
  ordinaryAdjustment: number;
  ordinaryAdjustment_cents: number;
  originals: ZReportGiftCloseOriginal[];
  blockers: ZReportGiftCloseBlocker[];
}

/** Preview/readiness gift close summary (`giftCloseReadiness` / `giftCloseProof`). */
export interface ZReportGiftCloseReadiness {
  ready: boolean;
  count?: number;
  confirmedCount?: number;
  message?: string | null;
  details?: ZReportGiftCloseBlocker[];
}

export interface ZReportData {
  vatBreakdown?: ZVatBreakdown;
  discardedCorrections?: Array<{ orderNumber: string | null; action: string; method: string | null; amountCents: number; actorName: string | null; at: string }>;
  /** Immutable aggregate unit; missing or mixed historical evidence stays null. */
  currency?: string | null;
  date: string; // ISO date (yyyy-mm-dd)
  shiftId?: string;
  terminalId?: string;
  terminalName?: string;
  shiftCount?: number;
  shifts: {
    total: number;
    cashier: number;
    driver: number;
  };
  sales: {
    totalOrders: number;
    totalSales: number;
    cashSales: number;
    cardSales: number;
    twintSales?: number;
    twintPaymentCount?: number;
    retainedTwintSales?: number;
    discountsTotal?: number;
    discountsTotal_cents?: number;
    repairSales?: number;
    repairOrders?: number;
    /** THE-437: platform-held money — prepaid online platform orders. */
    platformOnlineSales?: number;
    /** THE-437: COD collected by the platform's own rider (banks it to us). */
    platformCodSales?: number;
    cashPercent?: number;
    cardPercent?: number;
    counts?: { cashOrders: number; cardOrders: number };
    byType?: {
      repair?: { count?: number; total?: number };
      instore?: { cash?: { count: number; total: number }; card?: { count: number; total: number } };
      delivery?: { cash?: { count: number; total: number }; card?: { count: number; total: number } };
    };
  };
  cashDrawer: {
    totalVariance: number;
    totalCashDrops: number;
    unreconciledCount: number;
    openingTotal?: number;
    driverCashGiven?: number;
    driverCashReturned?: number;
    /** Gross receipts and cash refunds collected by these drawers, before staff returns. */
    cashSales?: number;
    totalRefunds?: number;
    repairCash?: number;
    totalExpenses?: number;
    staffPaymentsTotal?: number;
    /** Canonical expected drawer cash; with a gift close it already includes gift card cash once. */
    expected?: number;
    expected_cents?: number;
    closing?: number;
    closing_cents?: number;
    totalVariance_cents?: number;
    /** Gift close components (present only with `giftFinancialClose`). */
    ordinaryExpected?: number;
    ordinaryExpected_cents?: number;
    giftLiabilityCash?: number;
    giftLiabilityCash_cents?: number;
    ordinaryAdjustment?: number;
    ordinaryAdjustment_cents?: number;
    driverCashBreakdown?: Array<{
      driverName: string;
      driverShiftId: string;
      roleType?: string;
      startingAmount: number;
      cashCollected: number;
      cardAmount?: number;
      cashToReturn: number;
      expenses: number;
    }>;
    waiterCashBreakdown?: Array<{
      driverName: string;
      driverShiftId: string;
      roleType?: string;
      startingAmount: number;
      cashCollected: number;
      cardAmount?: number;
      cashToReturn: number;
      expenses: number;
    }>;
  };
  /**
   * Expenses summary - excludes staff_payment type items to avoid double-counting.
   * Staff payments are tracked separately in staffAnalytics and expenses.staffPaymentsTotal.
   */
  expenses: {
    /** Total expenses excluding staff_payment type */
    total: number;
    pendingCount: number;
    /**
     * Total staff payments from staff_payments table (or legacy shift_expenses).
     * For detailed breakdown, use staffAnalytics array instead.
     */
    staffPaymentsTotal?: number;
    /** Expense items excluding staff_payment type (those are in staffAnalytics) */
    items?: Array<{ id: string; amount: number; description: string; expenseType?: string; staffName?: string; createdAt?: string }>;
  };
  driverEarnings: {
    totalDeliveries: number;
    completedDeliveries?: number;
    cancelledDeliveries?: number;
    totalEarnings: number;
    unsettledCount: number;
    cashCollectedTotal?: number;
    cardAmountTotal?: number;
    cashToReturnTotal?: number;
    /** The drivers' checkout lines added up. Absent in a Z closed by an older till. */
    collections?: DriverCollections;
    breakdown?: Array<{ driverId: string; name: string; deliveries: number; earnings: number; unsettled?: boolean; cashCollected?: number; cardAmount?: number; cashToReturn?: number }>;
  };
  drawers?: Array<{
    id: string;
    staffShiftId: string;
    staffName?: string;
    opening: number;
    expected?: number;
    closing?: number;
    variance?: number;
    cashSales?: number;
    cardSales?: number;
    driverCashGiven?: number;
    driverCashReturned?: number;
    drops?: number;
    staffPayments?: number;
    openedAt: string;
    closedAt?: string;
    reconciled?: number;
  }>;
  // Added: per-staff personal Z and day summary
  staffReports?: Array<{
    keptTips?: KeptTips;
    staffShiftId: string;
    staffId: string;
    staffName: string;
    role: string;
    checkIn?: string;
    checkOut?: string;
    shiftStatus?: string;
    orders: { count: number; cashAmount: number; cardAmount: number; twintAmount?: number; totalAmount: number };
    ordersDetails?: Array<{
      id: string;
      orderNumber: string;
      orderType: 'dine-in' | 'pickup' | 'delivery';
      tableNumber?: string;
      deliveryAddress?: string;
      amount: number;
      paymentMethod?: string;
      paymentStatus?: string;
      status: string;
      createdAt: string;
    }>;
    ordersTruncated?: boolean;
    payments?: {
      staffPayments: number;
      list?: Array<{
        id: string;
        amount: number;
        type?: string;
        notes?: string;
        createdAt?: string;
      }>;
    };
    expenses?: {
      total: number;
      items?: Array<{
        id: string;
        amount: number;
        description: string;
        expenseType?: string;
        createdAt?: string;
      }>;
    };
    driver?: {
      deliveries: number;
      completedDeliveries?: number;
      cancelledDeliveries?: number;
      earnings: number;
      cashCollected: number;
      cardAmount: number;
      cashToReturn: number;
      /** Tips the driver kept from the cash he handed in (display only). */
      keptTips?: number;
      /** What the drawer paid him when his tips exceeded his cash. */
      drawerPayout?: number;
    };
    /** The lines of a driver's own checkout slip. Absent in a Z closed by an older till. */
    driverCollections?: DriverCollections;
    drawer?: {
      opening: number;
      expected?: number;
      closing?: number;
      variance?: number;
      cashSales?: number;
      cardSales?: number;
      drops?: number;
      driverCashReturned?: number;
      driverCashGiven?: number;
    };
    returnedToDrawerAmount?: number;
  }>;
  /**
   * RECOMMENDED: Detailed staff payment analytics from staff_payments table.
   * This is the primary source for staff payment breakdowns in Z reports.
   * Use this array for rendering detailed staff payment sections in admin UI.
   * Each entry represents a single payment with full context about the receiving staff member's shift.
   * Note: expenses.staffPaymentsTotal provides the aggregate total; this array provides the detail.
   */
  staffAnalytics?: Array<{
    id: string;
    staffId: string;
    staffName: string;
    roleType?: string;
    amount: number;
    paymentType?: string;
    notes?: string;
    /** Check-in time from the staff member's shift (linked via staff_shift_id FK) */
    checkInTime?: string;
    /** Check-out time from the staff member's shift (linked via staff_shift_id FK) */
    checkOutTime?: string;
    /** Shift status: 'active', 'closed', 'abandoned' */
    shiftStatus?: string;
    createdAt: string;
  }>;
  /**
   * Payment-level day totals from the Z builder: `total` = cash + card +
   * other tender + platform online + platform COD (money actually
   * collected), unlike `sales.totalSales` which is the order-level gross
   * minus discounts. The Z modal headline reads this one.
   */
  daySummary?: {
    cashTotal: number;
    cardTotal: number;
    twintTotal?: number;
    platformOnlineTotal?: number;
    platformCodTotal?: number;
    total: number;
    totalOrders: number;
  };
  /**
   * Every order the Z day counts — store AND platform — in chronological
   * order, selected with the same predicate as `sales.totalOrders`
   * (founder, 06/09/2026: the Orders tab only listed staff-shift orders, so
   * platform orders were missing). Absent on reports persisted before
   * 1.4.97; the modal then falls back to the per-staff lists.
   */
  dayOrders?: ZReportDayOrder[];
  dayOrdersTruncated?: boolean;
  /**
   * Does the order side of the day agree with the payment side?
   *
   * `integrity.orderTurnover` is `sales.totalSales` (Σ order totals) and
   * `integrity.paymentCoverage` is `daySummary.total` (Σ completed payments).
   * They are reported side by side and NEVER summed: efood's «x43 / €504,80»
   * is platform turnover already inside both, not an extra amount on top.
   *
   * `findings` names every order that breaks the founder's rule — a paid
   * order must have canonical completed payment coverage — and a non-zero
   * `blockingFindings` is why the Z refuses to close. Absent on reports
   * persisted before 1.4.114.
   */
  integrity?: ZReportIntegrity;
  /**
   * Fiscal receipts still queued for the window the next Z closes (native
   * `fiscal_queue_blockers_for_closeout`). `blocking` is the close-day
   * guard's answer: rows exist and the branch is not reported fiscally
   * inactive. Shown before the cashier confirms, like Android's
   * `fiscal_queue_not_empty` readiness blocker (29/09/2026). Absent on older
   * builds; `{ status: 'unavailable' }` when the queue could not be read.
   */
  fiscalQueue?: ZReportFiscalQueue | { status: 'unavailable' };
  /** Completed-payment buckets (count + total) behind `daySummary`. */
  paymentsBreakdown?: Partial<
    Record<'cash' | 'card' | 'twint' | 'other' | 'platform_online' | 'platform_cod', { count: number; total: number }>
  >;
  /** Frozen presentation evidence; never payment admission. */
  presentation?: { deliveryModuleEnabled?: boolean; twintPluginEnabled?: boolean };
  period?: {
    start?: string;
    end?: string;
  };
  /** First shift or movement of this business day, independent of the previous Z. */
  businessDayStartAt?: string | null;
  periodStart?: string;
  periodEnd?: string;
  /** Persisted `z_reports` id when the report is a stored row. Live previews have none. */
  zReportId?: string;
  z_report_id?: string;
  /** Frozen gift card drawer close; absent on ordinary reports. */
  giftFinancialClose?: ZReportGiftFinancialClose;
  /** Preview gift close readiness, when the mapper passes it through. */
  giftCloseReadiness?: ZReportGiftCloseReadiness;
  /**
   * The unit's phone shifts a committed Z reported (founder rule 13/10/2026).
   * Absent when the Z skipped the check (older server, not a Main) and on a
   * live preview, which reads them from the server instead.
   */
  phoneShifts?: ZReportPhoneShift[];
  /** Repair payments no longer readable on this till: checked by hand, then counted. */
  repairHandChecks?: Array<{
    operationId: string;
    takenAt: string;
    repairId?: string;
    repairNumber?: string;
    amountMinor?: number;
    method?: string;
    direction?: string;
    staffName?: string;
  }>;
  repairCheckedCount?: number;
  repairReplayPending?: boolean;
  lateOrders?: { count: number; cash: number; card: number };
  /**
   * Tips that went to a stylist of the order (salon, 21/10/2026), per staff
   * member; same shape on Android. Absent on a Z stored before it.
   */
  staffTips?: Array<{ staffId: string; staffName: string; amount: number }>;
}
