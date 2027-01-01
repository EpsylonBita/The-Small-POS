import { OrderCancellationModal, type CancellationReturnChannel } from '../modals/OrderCancellationModal';
import { prepareTableCancellation, releaseRefusedTableCancellation, tableCancellationFields, type TableCancellationPlan } from '../../services/TableManualCancellation';
import React, { useCallback, useEffect, useId, useMemo, useRef, useState } from 'react';
import ReactDOM from 'react-dom';
import {
  ArrowRightLeft,
  Ban,
  Check,
  CreditCard,
  HandCoins,
  Layers,
  Loader2,
  Minus,
  MoveRight,
  PencilLine,
  Percent,
  Plus,
  Receipt,
  Shuffle,
  Split,
  UserCheck,
  Users,
  X,
} from 'lucide-react';
import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import toast from 'react-hot-toast';
import { cardProviderConnected } from '../../services/cardProviderMark';
import { lookupCardTerminal, manualCardNoticeText, terminalLookupNotice } from '../../services/ManualCardAdmissionService';
import { notifyPaymentNotSaved } from '../../utils/unsavedPayments';
import { classifyOrdinaryTerminalReply, formatSetAsidePaymentMessage } from '../../../lib/payment-integrity';
import { paymentRefusalMessage } from '../../utils/paymentRefusalMessage';
import { isWaiterRole } from '../../utils/kept-tips';
import { useOptionalShift } from '../../contexts/shift-context';
import { emitCompatEvent, getBridge, type RecordPaymentParams } from '../../../lib';
import { useI18n } from '../../contexts/i18n-context';
import { useCashierPortalProps } from '../../contexts/cashier-gate-context';
import { serviceResponsibilityNames } from '../../../../../shared/pos/tables/service-responsibility';
import { usePrivilegedActionConfirmation } from '../../hooks/usePrivilegedActionConfirmation';
import {
  isOwingCancelDismissed,
  emitCanonicalTableCancellation,
  owingCancelFailureMessage,
} from '../../hooks/useTableReleaseGuard';
import type { Order } from '../../types/orders';
import type { RestaurantTable } from '../../types/tables';
import { posApiGet, posApiPatch, posApiPost } from '../../utils/api-helpers';
import {
  buildTableSessionOpenPayload,
  buildTableSessionPaymentPayload,
  findOpenTableOrderForTable,
  findTableOrderForTable,
  isUnsettledOrderPaymentStatus,
  normalizeGuestCount,
} from '../../utils/tableOrderFlow';
import {
  buildUnpaidAmountByItemId,
  quoteTableItemQuantity,
  applyTableCheckOrderLevelDiscount,
  hydrateTableCheckItems,
  paymentBelongsToTableSession,
  mergeTableCheckPayments,
  tablePaymentIdentityKeys,
  resolveTableCheckOrderTotal,
  resolveTableCheckItemDiscount,
  scopeTableCheckItemsToActiveAllocations,
  sumTableCheckLineTotals,
  sumTableCheckItemDiscounts,
} from '../../utils/tableCheckPayments';
import { formatCurrency } from '../../utils/format';
import { compareTablesByNumber, formatTableDisplayNumber } from '../../utils/table-display';
import { formatCompactOrderNumberForDisplay, getVisibleOrderNumber } from '../../utils/orderNumberUtils';
import { shiftBelongsToCurrentBusinessDay } from '../../utils/business-day-shift';
import { translateRoleName } from '../../utils/role-labels';
import { renderModalPortal } from '../../utils/render-modal-portal';
import { CentsMoneyInput } from '../ui/CentsMoneyInput';
import {
  beginBatchItemSelection,
  clearMissingBatchItemSelection,
  getSelectedBatchItems,
  isBatchItemSelectionActive,
  toggleBatchItemSelection,
} from '../../../../../shared/pos/table-batch-selection';
import {
  enqueueTableItemTransferBatch,
  enqueueTableSessionOpen,
  enqueueTableSessionUpdate,
  isRetryableTableServiceError,
  isRetainedTableMutationError,
  tableMutationOutcome,
} from '../../utils/tableSessionOfflineQueue';
import { CashHandIcon } from '../icons/PaymentMethodIcons';

type PaymentMethod = 'cash' | 'card';
type SecondaryModal = 'pay-table' | 'item-actions' | 'transfer-item' | 'batch-pay' | 'batch-transfer' | 'batch-discount' | 'move-table' | 'merge-table' | 'covers' | 'assign-waiter' | 'cancel-order' | null;
type ItemActionMode = 'menu' | 'pay' | 'price' | 'discount';
type DiscountMode = 'percentage' | 'fixed';

interface TableSessionBalance {
  order_total?: number;
  paid_total?: number;
  tip_total?: number;
  outstanding_balance?: number;
  payment_status?: string | null;
  unallocated_paid_cents?: number;
  item_settlement_requires_balance?: boolean;
}

interface TableSessionOrderItem {
  id: string;
  order_item_id?: string | null;
  orderItemId?: string | null;
  source_order_item_id?: string | null;
  sourceOrderItemId?: string | null;
  menu_item_id?: string | null;
  menuItemId?: string | null;
  name?: string | null;
  menu_item_name?: string | null;
  quantity?: number | string | null;
  price?: number | string | null;
  unit_price?: number | string | null;
  unitPrice?: number | string | null;
  total_price?: number | string | null;
  totalPrice?: number | string | null;
  subtotal?: number | string | null;
  original_unit_price?: number | string | null;
  originalUnitPrice?: number | string | null;
  is_price_overridden?: boolean | null;
  isPriceOverridden?: boolean | null;
  discount?: number | string | null;
  discountAmount?: number | string | null;
  special_instructions?: string | null;
  specialInstructions?: string | null;
  notes?: string | null;
  customizations?: unknown;
  selectedIngredients?: unknown;
  modifiers?: unknown;
  ingredients?: unknown;
}

interface TableSessionAllocation {
  id?: string;
  order_id?: string | null;
  order_item_id?: string | null;
  table_id?: string | null;
  seat_number?: number | null;
  quantity?: number | string | null;
  paid_quantity?: number | string | null;
  item_total_cents?: number;
  paid_amount_cents?: number;
  outstanding_amount_cents?: number;
  status?: string | null;
  metadata?: Record<string, unknown> | null;
}

interface TableSessionDetails {
  id: string;
  organization_id?: string | null;
  branch_id?: string | null;
  snapshot_revision?: number | null;
  currency?: string | null;
  primary_table_id?: string | null;
  active_order_id?: string | null;
  guest_count?: number | null;
  status?: 'open' | 'partially_paid' | 'settled' | 'closed' | 'cancelled';
  opened_by_waiter_id?: string | null;
  opened_at?: string | null;
  metadata?: Record<string, unknown> | null;
  balance?: TableSessionBalance;
  order?: {
    id: string;
    table_id?: string | null;
    table_number?: string | number | null;
    table_session_id?: string | null;
    order_number?: string | null;
    display_order_number?: string | null;
    created_at?: string | null;
    total_amount?: number | string | null;
    payment_status?: string | null;
    version?: number | null;
    order_items?: TableSessionOrderItem[];
  } | null;
  items?: TableSessionAllocation[];
  payments?: PaymentHistoryRecord[];
  tables?: Array<{
    table_id?: string | null;
    role?: string | null;
    released_at?: string | null;
  }>;
}

interface TableCheckManagerModalProps {
  finishOnly?: boolean;
  isOpen: boolean;
  table: RestaurantTable | null;
  tables: RestaurantTable[];
  onClose: () => void;
  onAddItems: (table: RestaurantTable, guestCount: number, session: TableSessionDetails) => void;
  onRefreshTables: () => Promise<void> | void;
  onRefreshOrders: () => Promise<void> | void;
  localOrders?: Order[];
}

type PaymentHistoryRecord = Record<string, unknown> & {
  id?: string;
  method?: string;
  amount?: number;
  amount_cents?: number;
  amountCents?: number;
  tipAmount?: number;
  tip_amount?: number;
  tip_amount_cents?: number;
  tipAmountCents?: number;
  status?: string;
  createdAt?: string;
  created_at?: string;
  items?: Array<Record<string, unknown>>;
};

type PaidItemRecord = Record<string, unknown> & {
  itemIndex?: number;
  item_index?: number;
  itemQuantity?: number;
  item_quantity?: number;
  itemAmount?: number;
  item_amount?: number;
};

interface WaiterOption {
  id: string;
  name: string;
  role?: string | null;
  active?: boolean;
}

const panelMotion = {
  initial: { opacity: 0, y: 18, scale: 0.985 },
  animate: { opacity: 1, y: 0, scale: 1 },
  exit: { opacity: 0, y: 12, scale: 0.985 },
  transition: { duration: 0.18, ease: 'easeOut' },
} as const;

const sheetMotion = {
  initial: { opacity: 0, y: 24, scale: 0.97 },
  animate: { opacity: 1, y: 0, scale: 1 },
  exit: { opacity: 0, y: 18, scale: 0.97 },
  transition: { duration: 0.16, ease: 'easeOut' },
} as const;

// Locale-aware currency so the Greek app reads "16,65 €", not a hardcoded "€16.65".
const money = (value: unknown) => formatCurrency(Number(value || 0));

const parseMoneyInput = (value: string): number => {
  const parsed = Number(value.replace(',', '.'));
  return Number.isFinite(parsed) ? Math.max(0, parsed) : 0;
};

const formatMoneyInput = (value: string): string => parseMoneyInput(value).toFixed(2);

const parseDateMs = (value: unknown): number | null => {
  if (!value) return null;
  const parsed = new Date(String(value)).getTime();
  return Number.isFinite(parsed) ? parsed : null;
};

const formatOccupiedSince = (
  value: unknown,
  nowMs: number,
  labels: {
    hoursMinutes: (hours: number, minutes: number) => string;
    minutes: (minutes: number) => string;
    occupiedSince: (time: string, duration: string) => string;
  },
): string | null => {
  const startedMs = parseDateMs(value);
  if (!startedMs) return null;

  const elapsedMinutes = Math.max(0, Math.floor((nowMs - startedMs) / 60000));
  const hours = Math.floor(elapsedMinutes / 60);
  const minutes = elapsedMinutes % 60;
  const duration = hours > 0 ? labels.hoursMinutes(hours, minutes) : labels.minutes(minutes);
  const time = new Date(startedMs).toLocaleTimeString([], {
    hour: '2-digit',
    minute: '2-digit',
  });
  return labels.occupiedSince(time, duration);
};

const itemQuantity = (item: TableSessionOrderItem): number => Math.max(1, Number(item.quantity || 1));

const itemUnitPrice = (item: TableSessionOrderItem): number => {
  const quantity = itemQuantity(item);
  const total = Number(item.total_price ?? item.totalPrice ?? item.subtotal ?? 0);
  if (total > 0) {
    return total / quantity;
  }
  return Math.max(0, Number(item.unit_price ?? item.unitPrice ?? item.price ?? 0));
};

const itemLineTotal = (item: TableSessionOrderItem): number =>
  Number((itemUnitPrice(item) * itemQuantity(item)).toFixed(2));

const itemDisplayName = (item: TableSessionOrderItem, fallback = 'Item'): string => {
  return item.name || item.menu_item_name || fallback;
};

const buildTransferPricingPayload = (
  item: TableSessionOrderItem,
  quantity: number,
): Record<string, number | boolean> => {
  const boundedQuantity = Math.max(0, Number(quantity || 0));
  const sourceQuantity = itemQuantity(item);
  const effectiveUnitPrice = Number(itemUnitPrice(item).toFixed(2));
  const effectiveTotalPrice = Number((effectiveUnitPrice * boundedQuantity).toFixed(2));
  const originalUnitPrice = Math.max(
    effectiveUnitPrice,
    Number(item.original_unit_price ?? item.originalUnitPrice ?? effectiveUnitPrice) || effectiveUnitPrice,
  );
  const lineDiscount = resolveTableCheckItemDiscount(item);
  const discountAmount = Number(((lineDiscount * boundedQuantity) / sourceQuantity).toFixed(2));
  const isPriceOverridden =
    item.is_price_overridden === true ||
    item.isPriceOverridden === true ||
    discountAmount > 0.009 ||
    Math.abs(originalUnitPrice - effectiveUnitPrice) > 0.005;

  return {
    effective_unit_price: effectiveUnitPrice,
    effective_total_price: effectiveTotalPrice,
    original_unit_price: Number(originalUnitPrice.toFixed(2)),
    discount_amount: discountAmount,
    is_price_overridden: isPriceOverridden,
  };
};

export const emitTableSessionBalanceUpdate = (
  tableId: string | null | undefined,
  session: TableSessionDetails | null | undefined,
  guestCount?: unknown,
) => {
  if (!tableId || !session) {
    return;
  }

  const orderTotal = Number(session.balance?.order_total ?? session.order?.total_amount ?? 0) || 0;
  const paidTotal = Number(session.balance?.paid_total ?? 0) || 0;
  const tipTotal = Number(session.balance?.tip_total ?? 0) || 0;

  emitCompatEvent('table-session-balance-updated', {
    tableId,
    orderId: session.active_order_id || session.order?.id || null,
    tableSessionId: session.id || null,
    guestCount: guestCount ?? session.guest_count ?? null,
    occupiedSince: session.opened_at || null,
    orderTotal,
    paidTotal,
    tipTotal,
  });
};

const localSessionIdPrefix = 'local-table-session:';
const applyLocalTableSessionSnapshot = async (session: TableSessionDetails, localOrderId?: string) => {
  if (session.id.startsWith(localSessionIdPrefix)) return;
  const result = await getBridge().invoke('orders:apply-table-session-snapshot', { session, localOrderId });
  if (result?.success === false) throw new Error(result.error || 'Failed to save table ownership locally');
};
const glassSurfaceClass = 'pos-glass-form-card';
const glassSubtleSurfaceClass = 'pos-glass-form-card';
const glassInputClass = 'liquid-glass-modal-input pos-glass-field min-h-11 w-full';

// Match the finished forms; clipping ends as soon as the reveal completes.
const useGlassRevealMotion = () => {
  const reduceMotion = useReducedMotion();
  return {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };
};

const GlassReveal: React.FC<{ children: React.ReactNode; className?: string }> = ({ children, className }) => {
  const revealMotion = useGlassRevealMotion();
  return <motion.div {...revealMotion} className={className}>{children}</motion.div>;
};

const isEndedSession = (session: TableSessionDetails): boolean =>
  ['closed', 'cancelled'].includes(String(session.status));

const isLocalSessionId = (sessionId: string | null | undefined): boolean =>
  typeof sessionId === 'string' && sessionId.startsWith(localSessionIdPrefix);

const readOrderTotal = (order: Order): number =>
  Number((order as any).total_amount ?? (order as any).totalAmount ?? 0) || 0;

const readOrderPaidTotal = (order: Order): number =>
  Number((order as any).paid_total ?? (order as any).paidTotal ?? 0) || 0;

const readOrderPaymentStatus = (order: Order): string =>
  String((order as any).payment_status ?? (order as any).paymentStatus ?? 'pending') || 'pending';

const localOrderItems = (order: Order, itemFallback = 'Item'): TableSessionOrderItem[] => {
  const rawItems = Array.isArray((order as any).items) ? ((order as any).items as any[]) : [];
  return rawItems.map((item, index) => {
    const quantity = Number(item.quantity || 1) || 1;
    const unitPrice = Number(item.unit_price ?? item.unitPrice ?? item.price ?? 0) || 0;
    const totalPrice = Number(item.total_price ?? item.totalPrice ?? unitPrice * quantity) || 0;
    const sourceOrderItemId =
      item.order_item_id ??
      item.orderItemId ??
      item.source_order_item_id ??
      item.sourceOrderItemId ??
      item.original_order_item_id ??
      item.originalOrderItemId ??
      item.id ??
      null;
    return {
      id: String(item.id || item.order_item_id || item.menu_item_id || `local-item-${index}`),
      order_item_id: sourceOrderItemId,
      orderItemId: sourceOrderItemId,
      source_order_item_id: sourceOrderItemId,
      sourceOrderItemId: sourceOrderItemId,
      menu_item_id: item.menu_item_id || item.menuItemId || null,
      menuItemId: item.menuItemId || item.menu_item_id || null,
      name: item.name || item.menu_item_name || item.menuItemName || itemFallback,
      menu_item_name: item.menu_item_name || item.name || item.menuItemName || itemFallback,
      quantity,
      price: unitPrice,
      unit_price: unitPrice,
      total_price: totalPrice,
      original_unit_price: item.original_unit_price ?? item.originalUnitPrice ?? unitPrice,
      is_price_overridden: item.is_price_overridden === true || item.isPriceOverridden === true,
      discount: item.discount,
      discountAmount: item.discountAmount ?? item.discount_amount,
      special_instructions: item.special_instructions || item.specialInstructions || null,
      notes: item.notes || null,
      customizations:
        item.customizations ??
        item.selectedIngredients ??
        item.modifiers ??
        item.ingredients ??
        null,
    };
  });
};

const buildLocalSessionFromOrder = (table: RestaurantTable, order: Order, itemFallback = 'Item'): TableSessionDetails => {
  const orderTotal = readOrderTotal(order);
  const paymentStatus = readOrderPaymentStatus(order);
  const paidTotal = readOrderPaidTotal(order);
  const isSettled = paymentStatus === 'paid' || paymentStatus === 'completed';
  const orderItems = applyTableCheckOrderLevelDiscount(localOrderItems(order, itemFallback), orderTotal) as TableSessionOrderItem[];
  const sessionId =
    (table.tableSessionId as string | null | undefined) ||
    ((order as any).tableSessionId as string | null | undefined) ||
    ((order as any).table_session_id as string | null | undefined) ||
    `${localSessionIdPrefix}${order.id}`;

  return {
    id: sessionId,
    primary_table_id: table.id,
    active_order_id: order.id,
    guest_count: normalizeGuestCount(
      (order as any).guest_count ??
      (order as any).guestCount ??
      table.guestCount ??
      table.capacity ??
      1,
    ),
    status: isSettled ? 'settled' : paidTotal > 0 ? 'partially_paid' : 'open',
    opened_by_waiter_id: table.currentWaiterId || null,
    opened_at: (order as any).created_at || (order as any).createdAt || null,
    metadata: {
      current_waiter_id: table.currentWaiterId || null,
      current_waiter_name: table.currentWaiterName || null,
    },
    balance: {
      order_total: orderTotal,
      paid_total: isSettled ? orderTotal : paidTotal,
      tip_total: Number((order as any).tip_amount ?? (order as any).tipAmount ?? 0) || 0,
      outstanding_balance: isSettled ? 0 : Math.max(0, orderTotal - paidTotal),
      payment_status: paymentStatus,
    },
    order: {
      id: order.id,
      order_number: (order as any).order_number || (order as any).orderNumber || null,
      display_order_number: (order as any).display_order_number || (order as any).displayOrderNumber || null,
      created_at: (order as any).created_at || (order as any).createdAt || null,
      total_amount: orderTotal,
      payment_status: paymentStatus,
      order_items: orderItems,
    },
    items: orderItems.map((item) => ({
      id: `local-allocation:${item.id}`,
      order_item_id: item.id,
      table_id: table.id,
      seat_number: null,
      quantity: item.quantity || 0,
      paid_quantity: 0,
      status: 'open',
    })),
    tables: [
      {
        table_id: table.id,
        role: 'primary',
        released_at: null,
      },
    ],
  };
};

// updateItems replaces the complete source order. A session's allocated items
// are a display projection, so they must never become that replacement list.
const checkContainsCompleteCanonicalOrder = (
  session: TableSessionDetails | null,
  canonicalOrder: Order | null,
): boolean => {
  if (!session || !canonicalOrder) return false;
  // A paid line/label needs the existing ledger-aware settlement/refund path,
  // even when every displayed quantity belongs to this check.
  const paidLabels = ['paid', 'completed', 'partially_paid', 'partial'];
  if (readOrderPaidTotal(canonicalOrder) > 0 || Number(session.balance?.paid_total || 0) > 0 ||
    [readOrderPaymentStatus(canonicalOrder), session.order?.payment_status, session.balance?.payment_status]
      .some(status => paidLabels.includes(String(status || '').trim().toLowerCase())) ||
    session.payments?.some(payment => paidLabels.includes(String(payment.status || '').toLowerCase()) && paymentRecordAmount(payment) > 0)) return false;
  const orderReferences = [canonicalOrder.id, (canonicalOrder as any).supabase_id, (canonicalOrder as any).supabaseId];
  if (!orderReferences.includes(session.active_order_id || session.order?.id)) return false;
  const ownerSessionId = session.order?.table_session_id ||
    (canonicalOrder as any).table_session_id || (canonicalOrder as any).tableSessionId;
  if (ownerSessionId && ownerSessionId !== session.id) return false;
  if (session.metadata?.created_by_transfer_from_session_id ||
    (Array.isArray(session.metadata?.merged_session_ids) && session.metadata.merged_session_ids.length > 0)) return false;
  if (session.items?.some(allocation =>
    Number(allocation.paid_quantity || 0) > 0 ||
    allocation.status === 'transferred' || allocation.status === 'voided' ||
    (allocation.order_id && !orderReferences.includes(allocation.order_id)) ||
    allocation.metadata?.transferred_from_session_id || allocation.metadata?.transferred_to_session_id,
  )) return false;

  const canonicalItems = localOrderItems(canonicalOrder);
  const displayedItems = session.order?.order_items || [];
  if (canonicalItems.length === 0 || canonicalItems.length !== displayedItems.length) return false;
  const unmatchedItems = [...canonicalItems];
  return displayedItems.every(item => {
    const references = [item.id, item.order_item_id, item.source_order_item_id].filter(Boolean);
    const index = unmatchedItems.findIndex(canonicalItem =>
      [canonicalItem.id, canonicalItem.order_item_id, canonicalItem.source_order_item_id]
        .some(reference => reference && references.includes(reference)) &&
      Math.abs(Number(canonicalItem.quantity) - Number(item.quantity)) < 0.0005,
    );
    if (index < 0) return false;
    unmatchedItems.splice(index, 1);
    return true;
  });
};

const mergeSessionWithLocalOrder = (
  table: RestaurantTable,
  remoteSession: TableSessionDetails,
  localOrder: Order | null,
  itemFallback = 'Item',
): TableSessionDetails => {
  if (!localOrder) {
    return remoteSession;
  }

  const localSession = buildLocalSessionFromOrder(table, localOrder, itemFallback);
  const remoteTotal = Number(remoteSession.balance?.order_total ?? remoteSession.order?.total_amount ?? 0) || 0;
  const remotePaid = Number(remoteSession.balance?.paid_total ?? 0) || 0;
  const remoteTips = Number(remoteSession.balance?.tip_total ?? 0) || 0;
  const localTotal = Number(localSession.balance?.order_total ?? 0) || 0;
  const localPaid = Number(localSession.balance?.paid_total ?? 0) || 0;
  const localTips = Number(localSession.balance?.tip_total ?? 0) || 0;
  const hasLocalOrderItems = (localSession.order?.order_items?.length || 0) > 0;
  const remoteOrderItems = remoteSession.order?.order_items || [];
  const remoteAllocations = remoteSession.items || [];
  const hasRemoteAllocationScope = remoteAllocations.some(allocation => Boolean(allocation.order_item_id));
  const scopedRemoteOrderItems = hasRemoteAllocationScope
    ? scopeTableCheckItemsToActiveAllocations(remoteOrderItems, remoteAllocations) as TableSessionOrderItem[]
    : remoteOrderItems;
  const localOrderItemsForDisplay = localSession.order?.order_items || [];
  const shouldDecorateScopedItemsWithLocalOrder =
    hasLocalOrderItems && (!hasRemoteAllocationScope || scopedRemoteOrderItems.length > 0);
  const mergedOrderItems = shouldDecorateScopedItemsWithLocalOrder
    ? hydrateTableCheckItems(remoteOrderItems, localOrderItemsForDisplay, remoteAllocations) as TableSessionOrderItem[]
    : scopedRemoteOrderItems;
  const useLocalAllocations = hasLocalOrderItems && !hasRemoteAllocationScope && scopedRemoteOrderItems.length === 0;
  const remoteItemsWereScoped = hasRemoteAllocationScope && scopedRemoteOrderItems.length !== remoteOrderItems.length;

  if (!hasLocalOrderItems && !remoteItemsWereScoped && localTotal <= remoteTotal + 0.001 && localPaid <= remotePaid + 0.001 && localTips <= remoteTips + 0.001) {
    return remoteSession;
  }

  // An order-level discount lives on the order total, not the per-line prices, so
  // the raw scoped line sum would resurrect the pre-discount subtotal. Prefer the
  // allocated session total for an explicit split, and distribute it across
  // the scoped lines. applyTableCheckOrderLevelDiscount is
  // idempotent, so this is a no-op when the lines already carry the discount.
  const authoritativeOrderTotal = hasRemoteAllocationScope ? remoteTotal : localTotal > 0 ? localTotal : remoteTotal;
  const discountedOrderItems = (
    hasRemoteAllocationScope
      ? applyTableCheckOrderLevelDiscount(mergedOrderItems || [], authoritativeOrderTotal)
      : mergedOrderItems
  ) as TableSessionOrderItem[];
  const orderTotal = hasRemoteAllocationScope
    ? sumTableCheckLineTotals(discountedOrderItems)
    : resolveTableCheckOrderTotal({
        remoteTotal,
        localTotal,
        hasLocalOrderItems,
      });
  const paidTotal = hasRemoteAllocationScope
    ? Number(remotePaid.toFixed(2))
    : Number(Math.max(remotePaid, localPaid).toFixed(2));
  const tipTotal = hasRemoteAllocationScope
    ? Number(remoteTips.toFixed(2))
    : Number(Math.max(remoteTips, localTips).toFixed(2));
  const outstanding = Number(Math.max(0, orderTotal - paidTotal).toFixed(2));
  const paymentStatus = outstanding <= 0.01 ? 'paid' : paidTotal > 0 ? 'partially_paid' : 'pending';

  return {
    ...remoteSession,
    active_order_id: remoteSession.active_order_id || localSession.active_order_id,
    guest_count: remoteSession.guest_count ?? localSession.guest_count,
    opened_at: remoteSession.opened_at || localSession.opened_at,
    status: isEndedSession(remoteSession) ? remoteSession.status
      : outstanding <= 0.01 ? 'settled' : paidTotal > 0 ? 'partially_paid' : remoteSession.status,
    balance: {
      ...remoteSession.balance,
      order_total: orderTotal,
      paid_total: paidTotal,
      tip_total: tipTotal,
      outstanding_balance: outstanding,
      payment_status: paymentStatus,
    },
    order: {
      ...(remoteSession.order || localSession.order || { id: String(localOrder.id) }),
      id: remoteSession.order?.id || localSession.order?.id || String(localOrder.id),
      order_number: localSession.order?.order_number || remoteSession.order?.order_number || null,
      display_order_number: localSession.order?.display_order_number || remoteSession.order?.display_order_number || null,
      created_at: localSession.order?.created_at || remoteSession.order?.created_at || null,
      total_amount: orderTotal,
      payment_status: paymentStatus,
      order_items: discountedOrderItems,
    },
    items: useLocalAllocations ? localSession.items : remoteSession.items,
  };
};

// Local bridge lookups must never block the table check. A promise that hangs
// (never settles) would never reach try/catch/finally, leaving the modal stuck on
// the loading spinner. This races the lookup against a short timer and resolves to
// the fallback on hang OR rejection, so the load always proceeds.
const LOCAL_LOOKUP_TIMEOUT_MS = 2000;
function resolveWithTimeout<T>(promise: Promise<T>, fallback: T, timeoutMs = LOCAL_LOOKUP_TIMEOUT_MS): Promise<T> {
  return new Promise<T>((resolve) => {
    let settled = false;
    const finish = (value: T) => {
      if (settled) return;
      settled = true;
      resolve(value);
    };
    const timer = setTimeout(() => finish(fallback), timeoutMs);
    promise.then(
      (value) => { clearTimeout(timer); finish(value); },
      () => { clearTimeout(timer); finish(fallback); },
    );
  });
}

const fetchBridgeOrders = async (): Promise<Order[]> => {
  try {
    const bridge = getBridge();
    const result: any = await bridge.orders.getAll();
    const orders = result?.data ?? result;
    return Array.isArray(orders) ? (orders as Order[]) : [];
  } catch {
    return [];
  }
};

const unwrapBridgeArray = <T,>(result: unknown): T[] => {
  if (Array.isArray(result)) {
    return result as T[];
  }
  if (result && typeof result === 'object') {
    const data = (result as { data?: unknown }).data;
    if (Array.isArray(data)) {
      return data as T[];
    }
  }
  return [];
};

const fetchLocalPaymentSnapshot = async (
  orderId: string | null | undefined,
): Promise<{ payments: PaymentHistoryRecord[]; paidItems: PaidItemRecord[] }> => {
  if (!orderId) {
    return { payments: [], paidItems: [] };
  }

  try {
    const bridge = getBridge();
    const [paymentResult, paidItemsResult] = await Promise.all([
      bridge.payments.getOrderPayments(orderId),
      bridge.payments.getPaidItems(orderId),
    ]);
    return {
      payments: unwrapBridgeArray<PaymentHistoryRecord>(paymentResult)
        .filter(payment => ['completed', 'paid'].includes(String(payment.status || '').toLowerCase()) ||
          (String(payment.method || payment.payment_method || '').toLowerCase().startsWith('gift') && payment.status === 'partially_refunded'))
        .sort((left, right) =>
          new Date(String(right.createdAt || right.created_at || 0)).getTime()
          - new Date(String(left.createdAt || left.created_at || 0)).getTime(),
        ),
      paidItems: unwrapBridgeArray<PaidItemRecord>(paidItemsResult),
    };
  } catch (error) {
    console.warn('[TableCheckManagerModal] Failed to load local payment snapshot:', error);
    return { payments: [], paidItems: [] };
  }
};

const paymentRecordAmount = (payment: PaymentHistoryRecord): number => {
  const cents = Number(payment.amount_cents ?? payment.amountCents);
  if (Number.isFinite(cents) && cents >= 0) {
    return Number((cents / 100).toFixed(2));
  }
  return Number(payment.amount || 0) || 0;
};

const paymentRecordTip = (payment: PaymentHistoryRecord): number => {
  const cents = Number(payment.tip_amount_cents ?? payment.tipAmountCents);
  if (Number.isFinite(cents) && cents >= 0) {
    return Number((cents / 100).toFixed(2));
  }
  return Number(payment.tipAmount ?? payment.tip_amount ?? 0) || 0;
};

const paymentRecordPrincipal = (payment: PaymentHistoryRecord): number => {
  const status = String(payment.status || 'completed').toLowerCase();
  const gift = String(payment.method || payment.payment_method || '').toLowerCase().startsWith('gift');
  if (!['completed', 'paid'].includes(status) && !(gift && status === 'partially_refunded')) return 0;
  const remaining = Number(payment.remainingRefundable ?? payment.remaining_refundable);
  const refunded = Math.max(0, Number(payment.refundedAmount ?? payment.refunded_amount ?? 0) || 0);
  let metadata: Record<string, unknown> = {};
  if (payment.metadata && typeof payment.metadata === 'object') metadata = payment.metadata as Record<string, unknown>;
  else if (typeof payment.metadata === 'string') {
    try { metadata = JSON.parse(payment.metadata); } catch { /* no canonical return floor */ }
  }
  const giftReturned = gift ? Math.max(0, Number(metadata?.gift_reversed_amount_cents || 0) / 100) : 0;
  const gross = paymentRecordAmount(payment);
  const retained = Number.isFinite(remaining)
    ? Math.min(gross, Math.max(0, remaining))
    : Math.max(0, gross - Math.max(refunded, giftReturned));
  return Number(Math.max(0, retained - Math.max(0, paymentRecordTip(payment))).toFixed(2));
};

const formatPaymentTimestamp = (value: unknown): string => {
  const parsed = parseDateMs(value);
  if (!parsed) {
    return '';
  }
  return new Date(parsed).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
};

const toEditableOrderItem = (item: TableSessionOrderItem, itemFallback = 'Item'): Record<string, unknown> => {
  const quantity = itemQuantity(item);
  const unitPrice = itemUnitPrice(item);
  const totalPrice = Number((unitPrice * quantity).toFixed(2));
  const sourceOrderItemId =
    item.order_item_id ??
    item.orderItemId ??
    item.source_order_item_id ??
    item.sourceOrderItemId ??
    item.id;
  return {
    ...item,
    id: item.id,
    order_item_id: sourceOrderItemId,
    orderItemId: sourceOrderItemId,
    source_order_item_id: sourceOrderItemId,
    sourceOrderItemId: sourceOrderItemId,
    menu_item_id: item.menu_item_id ?? item.menuItemId ?? item.id,
    menuItemId: item.menuItemId ?? item.menu_item_id ?? item.id,
    name: itemDisplayName(item, itemFallback),
    menu_item_name: item.menu_item_name || itemDisplayName(item, itemFallback),
    quantity,
    price: unitPrice,
    unit_price: unitPrice,
    unitPrice,
    total_price: totalPrice,
    totalPrice,
    special_instructions: item.special_instructions ?? item.specialInstructions ?? null,
    specialInstructions: item.specialInstructions ?? item.special_instructions ?? null,
    notes: item.notes ?? null,
    customizations:
      item.customizations ??
      item.selectedIngredients ??
      item.modifiers ??
      item.ingredients ??
      null,
  };
};

const tableItemFromEditable = (item: Record<string, unknown>): TableSessionOrderItem => ({
  id: String(item.id || item.order_item_id || item.orderItemId || item.menu_item_id || item.menuItemId || crypto.randomUUID()),
  order_item_id: typeof item.order_item_id === 'string' ? item.order_item_id : null,
  orderItemId: typeof item.orderItemId === 'string' ? item.orderItemId : null,
  source_order_item_id: typeof item.source_order_item_id === 'string' ? item.source_order_item_id : null,
  sourceOrderItemId: typeof item.sourceOrderItemId === 'string' ? item.sourceOrderItemId : null,
  menu_item_id: typeof item.menu_item_id === 'string' ? item.menu_item_id : null,
  menuItemId: typeof item.menuItemId === 'string' ? item.menuItemId : null,
  name: typeof item.name === 'string' ? item.name : null,
  menu_item_name: typeof item.menu_item_name === 'string' ? item.menu_item_name : null,
  quantity: Number(item.quantity || 1),
  price: Number(item.price ?? item.unit_price ?? item.unitPrice ?? 0),
  unit_price: Number(item.unit_price ?? item.unitPrice ?? item.price ?? 0),
  total_price: Number(item.total_price ?? item.totalPrice ?? 0),
  original_unit_price: item.original_unit_price as number | string | null | undefined,
  is_price_overridden: item.is_price_overridden === true || item.isPriceOverridden === true,
  discount: item.discount as number | string | null | undefined,
  discountAmount: item.discountAmount as number | string | null | undefined,
  special_instructions: typeof item.special_instructions === 'string' ? item.special_instructions : null,
  notes: typeof item.notes === 'string' ? item.notes : null,
  customizations:
    item.customizations ??
    item.selectedIngredients ??
    item.modifiers ??
    item.ingredients ??
    null,
});

interface TileProps {
  label: string;
  value: string;
  tone?: 'default' | 'due' | 'paid' | 'tip';
}

const MetricTile: React.FC<TileProps> = ({ label, value, tone = 'default' }) => {
  const color = {
    default: 'liquid-glass-modal-text',
    due: 'text-amber-700 dark:text-amber-300',
    paid: 'text-emerald-700 dark:text-emerald-300',
    tip: 'liquid-glass-modal-text',
  }[tone];

  return (
    <div className={`${glassSubtleSurfaceClass} px-4! py-3!`}>
      <p className="text-[11px] font-medium uppercase tracking-wide liquid-glass-modal-text-muted">{label}</p>
      <p className={`mt-1 text-xl font-semibold ${color}`}>{value}</p>
    </div>
  );
};

interface FormFieldProps {
  label: string;
  children: React.ReactNode;
}

const FormField: React.FC<FormFieldProps> = ({ label, children }) => (
  <label className="block">
    <span className="text-xs font-semibold liquid-glass-modal-text-muted">{label}</span>
    <div className="mt-1">{children}</div>
  </label>
);

interface FieldGroupProps {
  label: string;
  labelId: string;
  children: React.ReactNode;
}

// Non-<label> field wrapper for composite controls (the TableDestinationPicker
// listbox). A <label> must not wrap multiple interactive option buttons — that
// folds the field label into every option's accessible name (the live
// "Τραπέζι προορισμού Τραπέζι #TP01" double-announce). Here the label is a
// <span id> referenced by the inner listbox via aria-labelledby instead.
const FieldGroup: React.FC<FieldGroupProps> = ({ label, labelId, children }) => (
  <div role="group" aria-labelledby={labelId}>
    <span id={labelId} className="text-xs font-semibold liquid-glass-modal-text-muted">
      {label}
    </span>
    <div className="mt-1">{children}</div>
  </div>
);

interface TableDestinationPickerProps {
  value: string;
  onChange: (tableId: string) => void;
  options: RestaurantTable[];
  optionLabel: (table: RestaurantTable) => string;
  emptyLabel: string;
  labelledBy: string;
}

// Dark-mode-safe replacement for the native table-picker dropdown. On
// Windows/Tauri the native popup renders as an unstyleable light-gray menu with
// low-contrast text that escapes the dark glass modal, so the destination list is
// a custom listbox of explicitly-colored buttons inside the portal-level
// secondary sheet. Selection still emits the raw table id (value/onChange) — only
// the visible label goes through optionLabel — so writes, matching and the
// disabled-until-selected gating are unchanged.
const TableDestinationPicker: React.FC<TableDestinationPickerProps> = ({
  value,
  onChange,
  options,
  optionLabel,
  emptyLabel,
  labelledBy,
}) => {
  if (options.length === 0) {
    return (
      <p
        role="status"
        aria-labelledby={labelledBy}
        className="pos-glass-form-card px-3! py-2! text-sm liquid-glass-modal-text-muted"
      >
        {emptyLabel}
      </p>
    );
  }

  return (
    <div
      role="listbox"
      aria-labelledby={labelledBy}
      className="pos-glass-form-card max-h-44 space-y-2 overflow-y-auto p-1.5!"
    >
      {options.map(option => {
        const selected = value === option.id;
        return (
          <button
            key={option.id}
            type="button"
            role="option"
            aria-selected={selected}
            onClick={() => onChange(option.id)}
            className={`pos-raised flex min-h-11 w-full items-center justify-between gap-2 rounded-xl border px-3 py-2 text-left text-sm font-medium transition-transform active:scale-[0.99] ${
              selected
                ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)'
                : 'border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg)'
            }`}
          >
            <span className="truncate">{optionLabel(option)}</span>
            {selected ? <Check className="h-4 w-4 shrink-0" /> : null}
          </button>
        );
      })}
    </div>
  );
};

interface ActionButtonProps {
  children: React.ReactNode;
  onClick?: () => void;
  disabled?: boolean;
  tone?: 'default' | 'cash' | 'card' | 'warn' | 'purple';
  className?: string;
}

const ActionButton: React.FC<ActionButtonProps> = ({
  children,
  onClick,
  disabled = false,
  tone = 'default',
  className = '',
}) => {
  const toneClass = {
    default: 'liquid-glass-modal-secondary',
    cash: 'liquid-glass-modal-success',
    card: 'liquid-glass-modal-primary',
    warn: 'liquid-glass-modal-warning',
    purple: 'liquid-glass-modal-preparing',
  }[tone];

  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      className={`liquid-glass-modal-button flex min-h-11 items-center justify-center gap-2 px-3 py-2 text-sm font-semibold disabled:cursor-not-allowed disabled:opacity-45 ${toneClass} ${className}`}
    >
      {children}
    </button>
  );
};

interface SecondarySheetProps {
  title: string;
  subtitle?: React.ReactNode;
  icon: React.ReactNode;
  onClose: () => void;
  children: React.ReactNode;
  footer?: React.ReactNode;
  closeLabel?: string;
}

const SecondarySheet: React.FC<SecondarySheetProps> = ({
  title,
  subtitle,
  icon,
  onClose,
  children,
  footer,
  closeLabel = 'Close',
}) => {
  const sheetRef = useRef<HTMLDivElement>(null);
  const sheetTitleId = useId();
  const cashierPortalProps = useCashierPortalProps();

  // Escape closes ONLY this nested sheet - it is the topmost [role="dialog"] while
  // open, so the parent table-account modal self-suppresses and stays open. Routes
  // through onClose (closeSecondaryModal); it never submits a payment or clicks
  // Cash/Card (those are buttons inside the sheet body).
  useEffect(() => {
    if (cashierPortalProps.inert) return;
    const handleEscape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') {
        return;
      }
      const dialogs = Array.from(document.querySelectorAll('[role="dialog"]'));
      if (dialogs.length > 0 && dialogs[dialogs.length - 1] !== sheetRef.current) {
        return;
      }
      event.preventDefault();
      onClose();
    };
    document.addEventListener('keydown', handleEscape);
    return () => document.removeEventListener('keydown', handleEscape);
  }, [onClose, cashierPortalProps.inert]);

  return renderModalPortal(
    // Secondary sheets mount at document.body (above the main table-check modal,
    // z 20000) with a full-viewport blurred backdrop, per the founder rule that
    // every modal opens outside the container and blurs the rest of the screen.
    <motion.div
      {...cashierPortalProps}
      className="pos-glass-scrim fixed inset-0 z-20050 flex items-center justify-center p-4"
      initial={{ opacity: 0 }}
      animate={{ opacity: 1 }}
      exit={{ opacity: 0 }}
    >
      <motion.div
        {...sheetMotion}
        ref={sheetRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={sheetTitleId}
        className="liquid-glass-modal-shell w-full! max-w-2xl! overflow-hidden"
      >
        <div className="liquid-glass-modal-header pos-glass-header--plain px-6 py-4">
          <div className="flex min-w-0 items-center gap-3">
            <div className="pos-glass-form-card flex h-11 w-11 shrink-0 items-center justify-center p-0! liquid-glass-modal-text-muted">
              {icon}
            </div>
            <div className="min-w-0">
              <h3 id={sheetTitleId} className="truncate text-lg font-semibold liquid-glass-modal-title">{title}</h3>
              {subtitle ? (
                typeof subtitle === 'string' || typeof subtitle === 'number' ? (
                  <p className="truncate text-sm liquid-glass-modal-text-muted">{subtitle}</p>
                ) : (
                  <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 text-sm">
                    {subtitle}
                  </div>
                )
              ) : null}
            </div>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="liquid-glass-modal-close"
            aria-label={closeLabel}
          >
            <X className="h-5 w-5" />
          </button>
        </div>
        <div className="pos-progressive-form space-y-3 px-6 pt-3 pb-5 liquid-glass-modal-content">{children}</div>
        {footer ? <div className="px-6 pb-5 pt-2">{footer}</div> : null}
      </motion.div>
    </motion.div>
  );
};

// Standalone Tables callers do not supply an order list. Its identity must stay
// stable so local dialog state does not trigger a new canonical check load.
const EMPTY_LOCAL_ORDERS: Order[] = [];

// Prop identity changes on dashboard polling. Drafts belong to the canonical
// check's contents, rather than to those parent array identities. Its revision,
// the order's version, the kitchen status and the rows' own times are left out:
// they move with nothing on the check changed, and an open dialog then closed
// with "The check changed" (founder, 07/12/2026).
const checkDraftContents = (session: TableSessionDetails): string => JSON.stringify([
  session.id, session.organization_id, session.branch_id, session.primary_table_id,
  session.active_order_id, session.currency, session.status,
  session.guest_count, session.opened_by_waiter_id, session.metadata?.current_waiter_id,
  session.order?.id, session.order?.total_amount,
  session.order?.payment_status, session.order?.order_items,
  { ...session.balance, order_status: undefined },
  session.items?.map(item => ({ ...item, updated_at: undefined })),
]);

// Until its first upload a new order's check is the till's own copy. The
// uploaded one has other ids for the same lines and money, which is no change
// either. Returns each line's id on the next copy, or null for a real change.
const sameCheckUnderOtherIds = (previous: TableSessionDetails, next: TableSessionDetails): Map<string, string> | null => {
  if (isLocalSessionId(previous.id) === isLocalSessionId(next.id)) return null;
  const money = ({ balance }: TableSessionDetails) => JSON.stringify([
    balance?.order_total, balance?.paid_total, balance?.tip_total, balance?.outstanding_balance,
  ].map(value => Math.round(Number(value || 0) * 100)));
  if (money(previous) !== money(next)) return null;
  const contents = (item: TableSessionOrderItem) => JSON.stringify([
    item.menu_item_id || itemDisplayName(item), itemQuantity(item), Math.round(itemLineTotal(item) * 100),
    item.notes || item.special_instructions || '',
  ]);
  const unmatched = [...(next.order?.order_items || [])];
  const ids = new Map<string, string>();
  for (const item of previous.order?.order_items || []) {
    const index = unmatched.findIndex(candidate => contents(candidate) === contents(item));
    if (index < 0) return null;
    ids.set(item.id, unmatched.splice(index, 1)[0].id);
  }
  return unmatched.length > 0 ? null : ids;
};

const isOlderCheckRevision = (previous: TableSessionDetails | null, next: TableSessionDetails): boolean =>
  previous?.id === next.id && (
    (typeof previous.snapshot_revision === 'number' && typeof next.snapshot_revision === 'number'
      && next.snapshot_revision < previous.snapshot_revision)
    || (previous.order?.id === next.order?.id && typeof previous.order?.version === 'number'
      && typeof next.order?.version === 'number' && next.order.version < previous.order.version)
  );

export const TableCheckManagerModal: React.FC<TableCheckManagerModalProps> = ({
  isOpen,
  finishOnly = false,
  table: selectedTable,
  tables,
  onClose,
  onAddItems,
  onRefreshTables,
  onRefreshOrders,
  localOrders = EMPTY_LOCAL_ORDERS,
}) => {
  const { t } = useI18n();
  const cashierPortalProps = useCashierPortalProps();
  const revealMotion = useGlassRevealMotion();
  const reduceMotion = useReducedMotion();
  const tr = useCallback(
    (key: string, defaultValue: string, options: Record<string, unknown> = {}) =>
      String(t(`tableCheckManager.${key}`, { defaultValue, ...options })),
    [t],
  );
  const translatedItemFallback = tr('labels.item', 'Item');
  const tableMutationFailureMessage = (error: unknown, fallback: string): string => {
    const outcome = tableMutationOutcome(error);
    if (outcome === 'BLOCKED') {
      return tr('errors.tableMutationBlocked', 'A previous table action is awaiting confirmation. Review the saved action in Sync Health before making another change.');
    }
    if (outcome === 'REFUSED') {
      const count = (error as { tableMutationQuarantinedCount?: number } | null)?.tableMutationQuarantinedCount;
      if (typeof count === 'number' && Number.isSafeInteger(count) && count > 0) {
        return tr('errors.tableMutationBatchRefused', 'The table change was not accepted. Selected items not sent: {{count}}. Refresh the check and review your selection before trying again.', { count });
      }
      return tr('errors.tableMutationRefused', 'The table change was not accepted. Refresh the check and review your selection before trying again.');
    }
    return error instanceof Error ? error.message : fallback;
  };
  // Item D1 (fix review 30/09/2026): an order that owes money is cancelled
  // from its check only explicitly, with a reason and the manager's approval.
  const {
    runWithPrivilegedConfirmation: runCancelApproval,
    confirmationModal: cancelApprovalModal,
  } = usePrivilegedActionConfirmation();
  const [cancelPlan, setCancelPlan] = useState<TableCancellationPlan | null>(null);
  const cancelOriginalRef = useRef<{ reason: string; channel?: CancellationReturnChannel } | null>(null);
  const [movedTableId, setMovedTableId] = useState<string | null>(null);
  useEffect(() => { setMovedTableId(null); }, [selectedTable?.id]);
  const table = tables.find(candidate => candidate.id === movedTableId) || selectedTable;
  const [session, setSession] = useState<TableSessionDetails | null>(null);
  const sessionRef = useRef(session);
  sessionRef.current = session;
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const loadScope = table ? JSON.stringify([
    table.organizationId, table.branchId, table.id, table.tableSessionId, table.currentOrderId,
  ]) : null;
  const currentLoadScopeRef = useRef(loadScope);
  currentLoadScopeRef.current = isOpen ? loadScope : null;
  const loadedScopeRef = useRef<string | null>(null);
  const loadGenerationRef = useRef(0);
  const canonicalOrderRef = useRef<Order | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [isSavedSession, setIsSavedSession] = useState(false);
  const [isLoading, setIsLoading] = useState(false);
  const [isSaving, setIsSaving] = useState(false);
  const collectingCard = useRef(false);
  const [secondaryModal, setSecondaryModal] = useState<SecondaryModal>(null);
  const secondaryModalRef = useRef(secondaryModal);
  secondaryModalRef.current = secondaryModal;
  const [selectedItem, setSelectedItem] = useState<TableSessionOrderItem | null>(null);
  const [itemActionMode, setItemActionMode] = useState<ItemActionMode>('menu');
  const [paymentAmount, setPaymentAmount] = useState('');
  const [tipAmount, setTipAmount] = useState('0.00');
  const [seatNumber, setSeatNumber] = useState('');
  const [guestCount, setGuestCount] = useState(1);
  const [targetTableId, setTargetTableId] = useState('');
  const [mergeTableId, setMergeTableId] = useState('');
  const [transferItemId, setTransferItemId] = useState('');
  const [transferQuantity, setTransferQuantity] = useState('1');
  const [transferSeatNumber, setTransferSeatNumber] = useState('');
  const [itemPayQuantity, setItemPayQuantity] = useState('1');
  const [itemPriceValue, setItemPriceValue] = useState('');
  const [discountMode, setDiscountMode] = useState<DiscountMode>('percentage');
  const [discountValue, setDiscountValue] = useState('');
  const [occupiedClockMs, setOccupiedClockMs] = useState(() => Date.now());
  const [paymentHistory, setPaymentHistory] = useState<PaymentHistoryRecord[]>([]);
  const [paidItemRecords, setPaidItemRecords] = useState<PaidItemRecord[]>([]);
  const [waiterOptions, setWaiterOptions] = useState<WaiterOption[]>([]);
  const [selectedWaiterId, setSelectedWaiterId] = useState('');
  const [isLoadingWaiters, setIsLoadingWaiters] = useState(false);
  const [batchSelectedItemIds, setBatchSelectedItemIds] = useState<string[]>([]);
  const pressTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const longPressTriggeredRef = useRef(false);
  const mainDialogRef = useRef<HTMLDivElement>(null);
  const mainTitleId = useId();

  // Escape closes the table-account modal, matching the fixed table/room modals.
  // Only the topmost [role="dialog"] responds, so while a nested secondary sheet
  // (e.g. the payment sheet) is open this self-suppresses and the sheet closes
  // first. Routes through the close-only onClose prop and never settles/pays.
  useEffect(() => {
    if (!isOpen || cashierPortalProps.inert) {
      return;
    }
    const handleEscape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') {
        return;
      }
      const dialogs = Array.from(document.querySelectorAll('[role="dialog"]'));
      if (dialogs.length > 0 && dialogs[dialogs.length - 1] !== mainDialogRef.current) {
        return;
      }
      event.preventDefault();
      onClose();
    };
    document.addEventListener('keydown', handleEscape);
    return () => document.removeEventListener('keydown', handleEscape);
  }, [isOpen, onClose, cashierPortalProps.inert]);

  const outstanding = Number(session?.balance?.outstanding_balance || 0);
  const paidTotal = Number(session?.balance?.paid_total || 0);
  const orderTotal = Number(session?.balance?.order_total || session?.order?.total_amount || 0);
  const tipTotal = Number(session?.balance?.tip_total || 0);
  // Single display derivation: distribute any order-level discount onto the line
  // items so per-item unpaid amounts, the summary, the discount line and payment
  // defaults all reflect the discounted balance instead of the pre-discount
  // subtotal. Idempotent - a no-op when the lines already carry the discount.
  const orderItems = useMemo(() => {
    const items = session?.order?.order_items || [];
    const target = Number(session?.balance?.order_total ?? session?.order?.total_amount ?? 0) || 0;
    return applyTableCheckOrderLevelDiscount(items, target) as TableSessionOrderItem[];
  }, [session?.order?.order_items, session?.balance?.order_total, session?.order?.total_amount]);
  const discountTotal = useMemo(() => sumTableCheckItemDiscounts(orderItems), [orderItems]);
  // Destination pickers list tables in number order (1, 2 … 10), like the floor (issue 30; the grid was issue 19).
  const availableTables = useMemo(
    () => tables.filter(candidate => candidate.id !== table?.id && candidate.status === 'available').sort(compareTablesByNumber),
    [table?.id, tables],
  );
  const itemTransferTables = useMemo(() => tables.filter(candidate =>
    candidate.id !== table?.id && candidate.tableSessionId !== session?.id &&
    (candidate.status === 'available' || candidate.status === 'occupied'),
  ).sort(compareTablesByNumber), [table?.id, tables, session?.id]);
  const mergeTables = useMemo(() => tables.filter(candidate =>
    candidate.id !== table?.id && candidate.tableSessionId !== session?.id &&
    (candidate.status === 'available' ||
      (candidate.status === 'occupied' && !!session?.active_order_id && candidate.currentOrderId === session.active_order_id)),
  ).sort(compareTablesByNumber), [table?.id, tables, session?.id, session?.active_order_id]);
  const sessionMetadata = useMemo<Record<string, unknown>>(
    () => (session?.metadata && typeof session.metadata === 'object' ? session.metadata : {}),
    [session?.metadata],
  );
  const activeShift = useOptionalShift()?.activeShift;
  const currentWaiterId = String(
    session?.opened_by_waiter_id ||
      sessionMetadata.current_waiter_id ||
      table?.currentWaiterId ||
      '',
  );
  const currentWaiterName =
    (typeof sessionMetadata.current_waiter_name === 'string' && sessionMetadata.current_waiter_name.trim()) ||
    table?.currentWaiterName ||
    waiterOptions.find(option => option.id === currentWaiterId)?.name ||
    '';
  const currentWaiterLabel = currentWaiterName || tr('labels.unassignedWaiter', 'Unassigned');
  const staffMemberFallbackLabel = tr('labels.staffMember', 'Staff member');

  const paidQuantityByItemId = useMemo(() => {
    const map = new Map<string, number>();
    for (const paidItem of paidItemRecords) {
      const itemIndex = Number(paidItem.itemIndex ?? paidItem.item_index ?? -1);
      const sourceId = paidItem.order_item_id ?? paidItem.orderItemId;
      const item = sourceId ? orderItems.find(candidate => candidate.id === sourceId) : Number.isInteger(itemIndex) && itemIndex >= 0 ? orderItems[itemIndex] : null;
      if (!item) {
        continue;
      }
      const quantity = Math.max(0, Number(paidItem.itemQuantity ?? paidItem.item_quantity ?? 0) || 0);
      map.set(item.id, Number(((map.get(item.id) || 0) + quantity).toFixed(3)));
    }
    return map;
  }, [orderItems, paidItemRecords]);

  const availableQuantityByItemId = useMemo(() => {
    const totalByItemId = new Map<string, number>();
    const unpaidByItemId = new Map<string, number>();
    for (const allocation of session?.items || []) {
      if (!allocation.order_item_id || allocation.status === 'transferred' || allocation.status === 'voided') {
        continue;
      }
      const quantity = Number(allocation.quantity || 0);
      const paidQuantity = Number(allocation.paid_quantity || 0);
      const unpaidQuantity = Math.max(0, quantity - paidQuantity);
      totalByItemId.set(allocation.order_item_id, Number(((totalByItemId.get(allocation.order_item_id) || 0) + quantity).toFixed(3)));
      unpaidByItemId.set(allocation.order_item_id, Number(((unpaidByItemId.get(allocation.order_item_id) || 0) + unpaidQuantity).toFixed(3)));
    }

    const map = new Map<string, number>();
    for (const item of orderItems) {
      const quantity = Math.max(0, Number(item.quantity || 0));
      const allocationTotal = totalByItemId.get(item.id);
      const allocationUnpaid = unpaidByItemId.get(item.id);
      const allocationPaid = allocationTotal !== undefined && allocationUnpaid !== undefined
        ? Math.max(0, allocationTotal - allocationUnpaid)
        : 0;
      const ledgerPaid = paidQuantityByItemId.get(item.id) || 0;
      const paidQuantity = Math.max(allocationPaid, ledgerPaid);
      map.set(item.id, Number(Math.max(0, quantity - paidQuantity).toFixed(3)));
    }
    return map;
  }, [orderItems, paidQuantityByItemId, session?.items]);

  const scopedPaidTotal = useMemo(() => paidItemRecords.reduce((sum, row) =>
    sum + Math.max(0, Number(row.itemAmount ?? row.item_amount ?? 0)), 0), [paidItemRecords]);
  const activeAllocations = (session?.items || []).filter(row => row.status !== 'voided' && row.status !== 'transferred');
  const allocatedPaidCents = activeAllocations.length > 0 && activeAllocations.every(row => row.paid_amount_cents !== undefined)
    ? activeAllocations.reduce((sum, row) => sum + Number(row.paid_amount_cents || 0), 0)
    : null;
  // A fresh server flag cannot clear an anonymous local receipt whose mirror
  // has not reached that snapshot. Compare both scoped item proofs with money.
  const requiresBalanceSettlement = session?.balance?.item_settlement_requires_balance === true
    || Number(session?.balance?.unallocated_paid_cents || 0) > 0
    || (allocatedPaidCents !== null
      ? Math.round(paidTotal * 100) > Math.max(allocatedPaidCents, Math.round(scopedPaidTotal * 100))
      : session?.balance?.item_settlement_requires_balance
        ?? (Math.round(paidTotal * 100) > Math.round(scopedPaidTotal * 100)));
  const balanceSettlementMessage = tr('errors.unallocatedPaymentBalanceOnly', 'A payment by amount is already recorded. Settle the remaining balance by amount before moving or paying individual items.');
  const unpaidAmountByItemId = useMemo(() => {
    // Anonymous receipts do not prove that a particular product was paid.
    const fallback = buildUnpaidAmountByItemId(orderItems, paidItemRecords, Math.min(paidTotal, scopedPaidTotal), itemLineTotal);
    for (const item of orderItems) {
      const rows = (session?.items || []).filter(row => row.order_item_id === item.id && row.status !== 'voided' && row.status !== 'transferred');
      if (rows.length && rows.every(row => row.outstanding_amount_cents !== undefined)) {
        fallback.set(item.id, rows.reduce((sum, row) => sum + Number(row.outstanding_amount_cents || 0), 0) / 100);
      }
    }
    return fallback;
  }, [orderItems, paidItemRecords, paidTotal, scopedPaidTotal, session?.items]);

  const selectedTransferItem =
    (transferItemId ? orderItems.find(item => item.id === transferItemId) : null) ||
    selectedItem ||
    orderItems[0] ||
    null;
  const selectedTransferAvailable = selectedTransferItem
    ? availableQuantityByItemId.get(selectedTransferItem.id) ?? Number(selectedTransferItem.quantity || 0)
    : 0;
  const selectedItemAvailable = selectedItem
    ? availableQuantityByItemId.get(selectedItem.id) ?? Number(selectedItem.quantity || 0)
    : 0;
  const selectedItemUnpaidAmount = selectedItem
    ? unpaidAmountByItemId.get(selectedItem.id) ?? Number((itemUnitPrice(selectedItem) * selectedItemAvailable).toFixed(2))
    : 0;
  const selectedItemPaidAmount = selectedItem
    ? Math.max(0, Number((itemLineTotal(selectedItem) - selectedItemUnpaidAmount).toFixed(2)))
    : 0;
  const selectedItemPayAmount = selectedItem
    ? Math.min(
        selectedItemUnpaidAmount,
        quoteTableItemQuantity(session?.items || [], selectedItem.id, Math.max(0, Number(itemPayQuantity || 1)), selectedItemUnpaidAmount, selectedItemAvailable),
      )
    : 0;
  const isBatchMode = isBatchItemSelectionActive(batchSelectedItemIds);
  const batchSelectedItems = useMemo(
    () => getSelectedBatchItems(orderItems, batchSelectedItemIds),
    [batchSelectedItemIds, orderItems],
  );
  const batchUnpaidItemEntries = useMemo(
    () => batchSelectedItems
      .map(item => {
        const itemQuantityValue = Math.max(0, availableQuantityByItemId.get(item.id) || 0);
        const itemAmount = Math.max(0, unpaidAmountByItemId.get(item.id) || 0);
        return { item, itemQuantity: itemQuantityValue, itemAmount };
      })
      .filter(entry => entry.itemQuantity > 0 && entry.itemAmount > 0.009),
    [availableQuantityByItemId, batchSelectedItems, unpaidAmountByItemId],
  );
  const batchSelectedTotal = useMemo(
    () => Number(batchUnpaidItemEntries.reduce((sum, entry) => sum + entry.itemAmount, 0).toFixed(2)),
    [batchUnpaidItemEntries],
  );
  const isSessionLocalOnly = isLocalSessionId(session?.id);

  const loadSession = useCallback(async () => {
    const generation = ++loadGenerationRef.current;
    if (!isOpen || !table) {
      loadedScopeRef.current = null;
      sessionRef.current = null;
      setSession(null);
      setSecondaryModal(null);
      return;
    }
    const canApply = () => generation === loadGenerationRef.current
      && currentLoadScopeRef.current === loadScope;
    const isBackgroundRefresh = loadedScopeRef.current === loadScope && sessionRef.current !== null;
    loadedScopeRef.current = loadScope;
    setLoadError(null);
    if (!isBackgroundRefresh) {
      setIsLoading(true);
      setIsSavedSession(false);
      sessionRef.current = null;
      setSession(null);
      setSecondaryModal(null);
      if (pressTimerRef.current) clearTimeout(pressTimerRef.current);
      canonicalOrderRef.current = null;
    }
    let localPaymentSnapshot: { payments: PaymentHistoryRecord[]; paidItems: PaidItemRecord[] } = { payments: [], paidItems: [] };
    const closeEndedCheck = () => {
      sessionRef.current = null;
      setSession(null);
      setSecondaryModal(null);
      onCloseRef.current();
    };
    const applySession = (nextSession: TableSessionDetails) => {
      if (!canApply()) return;
      const previous = sessionRef.current;
      if (isBackgroundRefresh && previous?.id === nextSession.id
        && Number(previous.snapshot_revision || 0) > Number(nextSession.snapshot_revision || 0)) return;
      // A canonical remote finalization removes the active action surface.
      // Retained original requests remain with their recovery owner; this
      // does not send another close/cancellation or alter any payment.
      if (isBackgroundRefresh && previous && !isEndedSession(previous) && isEndedSession(nextSession)) {
        closeEndedCheck();
        return;
      }
      // Accepted service requests may move this check after the initiating
      // dialog has closed. A detached physical-table view must not keep
      // presenting actions under its old table binding.
      if (nextSession.primary_table_id && nextSession.primary_table_id !== table.id
        && nextSession.tables?.some(link => link.table_id === nextSession.primary_table_id && !link.released_at)
        && !nextSession.tables.some(link => link.table_id === table.id && !link.released_at)) {
        closeEndedCheck();
        return;
      }
      const ownerSessionId = nextSession.order?.table_session_id || (localOrder as any)?.table_session_id || (localOrder as any)?.tableSessionId;
      const absorbedSessionIds = [
        ...(Array.isArray(nextSession.metadata?.merged_session_ids) ? nextSession.metadata.merged_session_ids.filter((id): id is string => typeof id === 'string') : []),
        ...(localOrder?.id ? [`${localSessionIdPrefix}${localOrder.id}`] : []),
      ];
      const scopedPayments = mergeTableCheckPayments(nextSession.payments || [], localPaymentSnapshot.payments)
        .filter(payment => paymentBelongsToTableSession(payment, nextSession.id, ownerSessionId, absorbedSessionIds))
        .map(payment => ({ ...payment, method: payment.method || String(payment.payment_method || '') }));
      const paymentIds = new Set(scopedPayments.flatMap(tablePaymentIdentityKeys));
      setPaymentHistory(scopedPayments);
      setPaidItemRecords(localPaymentSnapshot.paidItems.filter(item => paymentIds.has(String(item.paymentId ?? item.payment_id ?? ''))));
      if (Array.isArray(nextSession.payments) && (scopedPayments.length > 0 || nextSession.items?.some(item => item.order_item_id))) {
        // A paid claim must survive a missing receipt mirror. Recovery resolves
        // that claim; opening a check must never turn it into a fresh charge.
        const receiptPaid = Math.max(Number(nextSession.balance?.paid_total || 0), Number(scopedPayments.reduce((sum, payment) => sum + paymentRecordPrincipal(payment), 0).toFixed(2)));
        const receiptTips = Math.max(Number(nextSession.balance?.tip_total || 0), Number(scopedPayments.reduce((sum, payment) => sum + paymentRecordTip(payment), 0).toFixed(2)));
        const total = Number(nextSession.balance?.order_total ?? 0);
        const due = Math.max(0, Number((total - receiptPaid).toFixed(2)));
        // Session-tagged unsynced local receipts remain visible after reopening.
        nextSession = { ...nextSession, balance: { ...nextSession.balance, paid_total: receiptPaid, tip_total: receiptTips,
          outstanding_balance: due, payment_status: due <= 0.005 ? 'paid' : receiptPaid > 0 ? 'partially_paid' : 'pending' } };
      }
      const followedIds = previous && sameCheckUnderOtherIds(previous, nextSession);
      const checkChanged = previous !== null && !followedIds && checkDraftContents(previous) !== checkDraftContents(nextSession);
      sessionRef.current = nextSession;
      setSession(nextSession);
      const covers = normalizeGuestCount(nextSession.guest_count || table.guestCount || 1);
      if (followedIds) {
        const items = nextSession.order?.order_items || [];
        setSelectedItem(current => current && (items.find(item => item.id === followedIds.get(current.id)) ?? null));
        setBatchSelectedItemIds(current => current.map(id => followedIds.get(id) ?? id));
        setTransferItemId(current => followedIds.get(current) ?? current);
        if (secondaryModalRef.current !== 'covers') setGuestCount(covers);
        emitTableSessionBalanceUpdate(table.id, nextSession, covers);
        return;
      }
      if (previous && !checkChanged) return;
      if (checkChanged) {
        if (secondaryModalRef.current) {
          toast.error(tr('errors.checkChanged', 'The check changed. Review its updated items and balance before continuing.'));
        }
        setSecondaryModal(null);
        setSelectedItem(null);
        setBatchSelectedItemIds([]);
        setTipAmount('0.00');
        setSeatNumber('');
        setTransferSeatNumber('');
      }
      setGuestCount(covers);
      setPaymentAmount(Number(nextSession.balance?.outstanding_balance || 0).toFixed(2));
      emitTableSessionBalanceUpdate(table.id, nextSession, covers);
      setTargetTableId('');
      setMergeTableId('');
      const firstItem = nextSession.order?.order_items?.[0];
      setTransferItemId(firstItem?.id || '');
      setTransferQuantity('1');
      setItemPayQuantity('1');
    };

    let localOrder: Order | null = null;
    let requestedSessionId = table.tableSessionId;

    try {
      const localOrderFromState =
        findOpenTableOrderForTable(localOrders as any[], table) ||
        (table.currentOrderId ? findTableOrderForTable(localOrders as any[], table) : null);

      // Local bridge order lookup — time-bounded so a hung/failed/rejecting promise
      // degrades to the in-memory local orders instead of stranding the modal on the
      // loading spinner (a never-settling promise never reaches try/catch/finally).
      const bridgeOrders = (await resolveWithTimeout(fetchBridgeOrders(), [] as Order[])) as any[];
      if (!canApply()) return;

      localOrder =
        findOpenTableOrderForTable(bridgeOrders, table) ||
        localOrderFromState ||
        (table.currentOrderId ? findTableOrderForTable(bridgeOrders, table) : null);
      canonicalOrderRef.current = localOrder;
      const localSession = localOrder ? buildLocalSessionFromOrder(table, localOrder, translatedItemFallback) : null;
      // A known server check may contain only part of this source order. Its
      // allocation/payment scope cannot be reconstructed from orders.items.
      const remoteOrderId = (localOrder as any)?.supabase_id || (localOrder as any)?.supabaseId;
      const localFallback = localSession && isLocalSessionId(localSession.id) && !remoteOrderId ? localSession : null;

      // Local payment snapshot — time-bounded too; on hang/failure use an empty
      // snapshot so the check still loads.
      localPaymentSnapshot = await resolveWithTimeout(
        fetchLocalPaymentSnapshot(localOrder?.id),
        { payments: [], paidItems: [] },
      );
      if (!canApply()) return;

      // A check already on screen keeps its own id: once it ends, the table's
      // list has no check, or the next party's.
      const shownId = isBackgroundRefresh ? sessionRef.current?.id : null;
      let sessionId = table.tableSessionId || (isLocalSessionId(shownId) ? null : shownId);
      // A new order opens its own check, and its upload opens it again. Until
      // then the server can only know the table's previous party.
      if (!sessionId && localFallback) {
        applySession(localFallback);
        return;
      }
      if (!sessionId) {
        const listResult = await posApiGet<{ success?: boolean; sessions?: TableSessionDetails[] }>(
          `/api/pos/table-sessions?table_id=${encodeURIComponent(table.id)}`,
        );
        if (!canApply()) return;
        if (!listResult.success || listResult.data?.success === false) {
          throw new Error(listResult.error || tr('errors.loadSessionsFailed', 'Failed to load table sessions'));
        }
        // Without internet this is a saved answer, maybe from the table's
        // previous party: the payment then went to their order (07/12/2026).
        const ownOnly = listResult.stale && localSession;
        sessionId = (ownOnly
          ? listResult.data?.sessions?.find(listed => listed.active_order_id === remoteOrderId)?.id
            || (isLocalSessionId(localSession.id) ? null : localSession.id)
          : listResult.data?.sessions?.[0]?.id) || null;
      }

      // Only an order still to be paid may open its table again. A paid check
      // left on screen did: staff saw the server's refusal, and an open that
      // never sends was queued every 30 seconds (07/12/2026).
      if (!sessionId && localOrder && remoteOrderId && isUnsettledOrderPaymentStatus(localOrder as any)) {
        const repairPayload = buildTableSessionOpenPayload({
          table,
          orderId: remoteOrderId,
          orderData: localOrder as any,
          guestCount: table.guestCount || 1,
          customerName: tr('labels.tableNumber', 'Table {{number}}', { number: table.tableNumber }),
        });

        try {
          const openResult = await posApiPost<{ success?: boolean; session?: TableSessionDetails; error?: string }>(
            '/api/pos/table-sessions',
            repairPayload,
          );
          if (!canApply()) return;
          if (!openResult.success || openResult.data?.success === false || !openResult.data?.session) {
            throw new Error(openResult.error || openResult.data?.error || tr('errors.reopenFailed', 'Failed to reopen table check'));
          }

          sessionId = openResult.data.session.id;
          await Promise.resolve(onRefreshTables());
          if (!canApply()) return;
        } catch (openError) {
          if (!canApply()) return;
          if (isRetryableTableServiceError(openError)) {
            try {
              await enqueueTableSessionOpen({
                organizationId: table.organizationId,
                branchId: table.branchId,
                payload: repairPayload,
              });
            } catch (queueError) {
              console.warn('[TableCheckManagerModal] Failed to queue table session repair:', queueError);
            }
            return;
          }
          throw openError;
        }
      }

      if (!sessionId) {
        if (isBackgroundRefresh) {
          closeEndedCheck();
          return;
        }
        throw new Error(tr('errors.noActiveSession', 'No active table session found for this table.'));
      }

      requestedSessionId = sessionId;
      const detailResult = await posApiGet<{ success?: boolean; session?: TableSessionDetails }>(
        `/api/pos/table-sessions/${encodeURIComponent(sessionId)}`,
      );
      if (!canApply()) return;
      if (!detailResult.success || detailResult.data?.success === false || !detailResult.data?.session) {
        throw new Error(detailResult.error || tr('errors.loadCheckFailed', 'Failed to load table check'));
      }

      const canonical = detailResult.data.session;
      if (canonical.id !== sessionId
        || (canonical.organization_id && canonical.organization_id !== table.organizationId)
        || (canonical.branch_id && canonical.branch_id !== table.branchId)) {
        throw new Error(tr('errors.loadCheckFailed', 'Failed to load table check'));
      }
      if (isOlderCheckRevision(sessionRef.current, canonical)) {
        setIsSavedSession(true);
        return;
      }
      await applyLocalTableSessionSnapshot(canonical, localOrder?.id);
      if (!canApply()) return;
      setIsSavedSession(false);
      applySession(mergeSessionWithLocalOrder(table, detailResult.data.session, localOrder || null, translatedItemFallback));
    } catch (error) {
      if (!canApply()) return;
      if (requestedSessionId && !isLocalSessionId(requestedSessionId) && isRetryableTableServiceError(error)) {
        try {
          const cached = await getBridge().invoke('orders:get-table-session-snapshot', {
            sessionId: requestedSessionId, tableId: table.id, orderId: table.currentOrderId || undefined,
          });
          if (!canApply()) return;
          if (cached?.success === true && cached.stale === true && cached.session?.id === requestedSessionId) {
            setIsSavedSession(true);
            if (!isOlderCheckRevision(sessionRef.current, cached.session)) applySession(cached.session);
            return;
          }
        } catch (cacheError) {
          console.warn('[TableCheckManagerModal] No valid saved scoped check:', cacheError);
        }
      }
      console.error('[TableCheckManagerModal] Failed to load table check:', error);
      if (isBackgroundRefresh) setIsSavedSession(true);
      const message = String(error).includes('MODULE_REQUIRED')
        ? String(t('roomWorkflow.moduleRequired')) : tr('errors.loadCheckFailed', 'Failed to load table check');
      setLoadError(message);
      toast.error(message);
    } finally {
      if (canApply()) setIsLoading(false);
    }
  }, [isOpen, loadScope, localOrders, onRefreshTables, table, tr, translatedItemFallback]);

  useEffect(() => {
    void loadSession();
    return () => { ++loadGenerationRef.current; };
  }, [loadSession]);

  useEffect(() => {
    setBatchSelectedItemIds(current => {
      const next = clearMissingBatchItemSelection(current, orderItems.map(item => item.id));
      return next.length === current.length && next.every((id, index) => id === current[index]) ? current : next;
    });
  }, [orderItems]);

  useEffect(() => {
    if (!isOpen) {
      setBatchSelectedItemIds([]);
    }
  }, [isOpen]);

  useEffect(() => {
    if (!isOpen || !table?.branchId) {
      setWaiterOptions(current => (current.length > 0 ? [] : current));
      return;
    }

    let cancelled = false;
    const loadWaiters = async () => {
      setIsLoadingWaiters(true);
      try {
        const result = await getBridge().staffAuth.refreshDirectory({ branchId: table.branchId });
        if (cancelled) {
          return;
        }
        const staff = Array.isArray(result?.staff) ? result.staff : [];

        // The mere existence of a shift id used to mean ACTIVE here, so a row
        // left open weeks ago presented its owner as a waiter standing by the
        // tables. Anchor on the business day the terminal reports instead.
        const businessDayStartAt = result?.businessDayStartAt;

        const options = staff
          .filter(member => member?.id && member.isActive !== false && member.canLoginPos !== false)
          .map(member => ({
            id: String(member.id),
            name: member.name || staffMemberFallbackLabel,
            role: member.currentShift?.role || null,
            active:
              Boolean(member.currentShift?.shiftId) &&
              shiftBelongsToCurrentBusinessDay(
                businessDayStartAt,
                member.currentShift?.checkedInAt,
              ),
          }));
        const tableServiceRoles = new Set(['server', 'waiter', 'cashier', 'manager']);
        const activeTableServiceOptions = options.filter(option =>
          option.active && (!option.role || tableServiceRoles.has(String(option.role).toLowerCase())),
        );
        setWaiterOptions(activeTableServiceOptions.length > 0 ? activeTableServiceOptions : options);
      } catch (error) {
        if (!cancelled) {
          console.warn('[TableCheckManagerModal] Failed to load waiter directory:', error);
          setWaiterOptions([]);
        }
      } finally {
        if (!cancelled) {
          setIsLoadingWaiters(false);
        }
      }
    };

    void loadWaiters();

    return () => {
      cancelled = true;
    };
  }, [isOpen, table?.branchId, staffMemberFallbackLabel]);

  useEffect(() => () => {
    if (pressTimerRef.current) {
      clearTimeout(pressTimerRef.current);
    }
  }, []);

  useEffect(() => {
    const timer = window.setInterval(() => setOccupiedClockMs(Date.now()), 60000);
    return () => window.clearInterval(timer);
  }, []);

  const refreshAll = async () => {
    await Promise.all([
      Promise.resolve(onRefreshTables()),
      Promise.resolve(onRefreshOrders()),
    ]);
    await loadSession();
  };

  const closeSecondaryModal = () => {
    setSecondaryModal(null);
    setItemActionMode('menu');
  };

  const openPayTableModal = (amount?: number) => {
    setPaymentAmount(Number(amount ?? outstanding).toFixed(2));
    setTipAmount('0.00');
    setSeatNumber('');
    setSecondaryModal('pay-table');
  };

  const openAssignWaiterModal = () => {
    setSelectedWaiterId(currentWaiterId || '');
    setSecondaryModal('assign-waiter');
  };

  const openItemActions = (item: TableSessionOrderItem) => {
    setSelectedItem(item);
    setTipAmount('0.00');
    setTransferItemId(item.id);
    setItemPayQuantity('1');
    setItemPriceValue(itemUnitPrice(item).toFixed(2));
    setDiscountMode('percentage');
    setDiscountValue('');
    setItemActionMode('menu');
    setSecondaryModal('item-actions');
  };

  const openTransferModal = (item?: TableSessionOrderItem) => {
    if (requiresBalanceSettlement) {
      toast.error(balanceSettlementMessage);
      return;
    }
    const targetItem = item || selectedTransferItem;
    if (targetItem) {
      setSelectedItem(targetItem);
      setTransferItemId(targetItem.id);
      const available = availableQuantityByItemId.get(targetItem.id) ?? Number(targetItem.quantity || 1);
      setTransferQuantity(String(Math.min(1, available)));
    }
    setTargetTableId('');
    setTransferSeatNumber('');
    setSecondaryModal('transfer-item');
  };

  const openMoveTableModal = () => {
    // Always start with no destination so a canceled prior selection cannot carry
    // into the next move attempt; the final action stays disabled until reselected.
    setTargetTableId('');
    setSecondaryModal('move-table');
  };

  const openMergeTableModal = () => {
    // Mirror the move opener: clear any stale merge target on open.
    setMergeTableId('');
    setSecondaryModal('merge-table');
  };

  const clearBatchSelection = () => {
    setBatchSelectedItemIds([]);
  };

  const openBatchPayModal = () => {
    if (requiresBalanceSettlement) {
      toast.error(balanceSettlementMessage);
      openPayTableModal();
      return;
    }
    if (batchUnpaidItemEntries.length === 0) {
      toast.error(tr('errors.noBatchPayableItems', 'Select at least one unpaid item.'));
      return;
    }
    setPaymentAmount(batchSelectedTotal.toFixed(2));
    setTipAmount('0.00');
    setSeatNumber('');
    setSecondaryModal('batch-pay');
  };

  const openBatchTransferModal = () => {
    if (requiresBalanceSettlement) {
      toast.error(balanceSettlementMessage);
      return;
    }
    if (batchUnpaidItemEntries.length === 0) {
      toast.error(tr('errors.noBatchTransferItems', 'Select at least one unpaid item to move.'));
      return;
    }
    setTargetTableId('');
    setTransferSeatNumber('');
    setSecondaryModal('batch-transfer');
  };

  const openBatchDiscountModal = () => {
    if (batchSelectedItems.length === 0) {
      toast.error(tr('errors.noBatchSelectedItems', 'Select at least one item.'));
      return;
    }
    setDiscountMode('percentage');
    setDiscountValue('');
    setSecondaryModal('batch-discount');
  };

  const clearPressTimer = () => {
    if (pressTimerRef.current) {
      clearTimeout(pressTimerRef.current);
      pressTimerRef.current = null;
    }
  };

  const handleItemPointerDown = (item: TableSessionOrderItem, event: React.PointerEvent) => {
    if (event.button !== 0) {
      return;
    }

    clearPressTimer();
    longPressTriggeredRef.current = false;
    pressTimerRef.current = setTimeout(() => {
      longPressTriggeredRef.current = true;
      closeSecondaryModal();
      setBatchSelectedItemIds(current => beginBatchItemSelection(current, item.id));
    }, 430);
  };

  const handleItemPointerUp = (item: TableSessionOrderItem) => {
    clearPressTimer();
    if (longPressTriggeredRef.current) {
      longPressTriggeredRef.current = false;
      return;
    }
    if (isBatchMode) {
      setBatchSelectedItemIds(current => toggleBatchItemSelection(current, item.id));
      return;
    }
    openItemActions(item);
  };

  const patchSession = async (body: Record<string, unknown>, successMessage: string) => {
    if (!session) return;
    if (isSavedSession) return;
    if (isSessionLocalOnly) {
      toast.error(tr('errors.localSessionDetailsSyncing', 'This table check is still syncing. Refresh after sync before changing table details.'));
      return;
    }
    setIsSaving(true);
    const requestBody = {
      ...body,
      client_event_id: `pos-tauri-table-${body.action}-${crypto.randomUUID()}`,
    };
    try {
      const result = await posApiPatch<{ success?: boolean; session?: TableSessionDetails; service_request?: unknown; error?: string }>(
        `/api/pos/table-sessions/${encodeURIComponent(session.id)}`,
        requestBody,
      );
      if (!result.success || result.data?.success === false) {
        throw new Error(result.error || result.data?.error || tr('errors.sessionUpdateFailed', 'Table session update failed'));
      }
      const nextSession = result.data?.session || session;
      await applyLocalTableSessionSnapshot(nextSession);
      setSession(nextSession);
      toast.success(result.data?.service_request ? String(t('waiterService.sent')) : successMessage);
      closeSecondaryModal();
      if (!result.data?.service_request && body.action === 'move_table' && nextSession.primary_table_id) {
        emitCompatEvent('table-session-settled', { tableId: table?.id, tableSessionId: session.id, releaseStatus: 'available' });
        emitTableSessionBalanceUpdate(nextSession.primary_table_id, nextSession);
        setMovedTableId(nextSession.primary_table_id);
        await Promise.all([Promise.resolve(onRefreshTables()), Promise.resolve(onRefreshOrders())]);
        return;
      }
      await refreshAll();
    } catch (error) {
      console.error('[TableCheckManagerModal] Session update failed:', error);
      if (isRetainedTableMutationError(error)) {
        // Native API dispatch already retained this exact original before HTTP.
        toast.success(tr('messages.tableActionQueued', 'Table action queued for sync'));
        closeSecondaryModal();
        return;
      }
      toast.error(tableMutationFailureMessage(error, tr('errors.sessionUpdateFailed', 'Table session update failed')));
    } finally {
      setIsSaving(false);
    }
  };

  const closeSettledTableAfterPayment = async () => {
    if (!session || !table?.id) {
      return;
    }

    const requestBody = {
      action: 'close',
      status: 'closed',
      release_status: 'cleaning',
      force: false,
      client_event_id: `pos-tauri-table-close-${crypto.randomUUID()}`,
    };

    const emitCleaningRelease = () => {
      emitCompatEvent('table-session-settled', {
        tableId: table.id,
        tableSessionId: session.id,
        orderId: session.active_order_id,
        releaseStatus: 'cleaning',
      });
    };

    try {
      if (isSessionLocalOnly) {
        await enqueueTableSessionUpdate({
          organizationId: table.organizationId,
          branchId: table.branchId,
          sessionId: session.id,
          payload: requestBody,
        });
        toast.error(tr('errors.paymentSavedTableCloseFailed', 'The payment is recorded, but the table could not be released. Retry closing the check; do not collect the payment again.'));
        closeSecondaryModal();
        return;
      } else {
        const result = await posApiPatch<{ success?: boolean; session?: TableSessionDetails; error?: string }>(
          `/api/pos/table-sessions/${encodeURIComponent(session.id)}`,
          requestBody,
        );
        if (!result.success || result.data?.success === false) {
          throw new Error(result.error || result.data?.error || tr('errors.sessionUpdateFailed', 'Table session update failed'));
        }
      }
    } catch (error) {
      // Native dispatch retains unknown replies. A queued close is not an ACK
      // and must never project the physical table as released.
      console.warn('[TableCheckManagerModal] Table close awaiting acknowledgement:', error);
      if (isRetainedTableMutationError(error)) {
        toast.success(tr('messages.tableActionQueued', 'Table action queued for sync'));
      } else {
        toast.error(tr('errors.paymentSavedTableCloseFailed', 'The payment is recorded, but the table could not be released. Retry closing the check; do not collect the payment again.'));
      }
      closeSecondaryModal();
      return;
    }

    emitCleaningRelease();
    closeSecondaryModal();
    onClose();
    void Promise.all([
      Promise.resolve(onRefreshTables()),
      Promise.resolve(onRefreshOrders()),
    ]).catch(() => undefined);
  };

  const recordPayment = async (
    method: PaymentMethod,
    options?: {
      item?: TableSessionOrderItem;
      itemQuantity?: number;
      itemAmount?: number;
      items?: Array<{ item: TableSessionOrderItem; itemQuantity: number; itemAmount?: number }>;
    },
  ): Promise<boolean> => {
    if (isSavedSession) return false;
    if (!session?.active_order_id) {
      toast.error(tr('errors.noActiveOrder', 'No active order is linked to this table.'));
      return false;
    }
    if (requiresBalanceSettlement && (options?.item || options?.items?.length)) {
      toast.error(balanceSettlementMessage);
      openPayTableModal();
      return false;
    }

    const itemPaymentEntries = options?.items?.length
      ? options.items
      : options?.item
        ? [{
            item: options.item,
            itemQuantity: Math.max(0, options.itemQuantity ?? 1),
            itemAmount: options.itemAmount,
          }]
        : [];
    if (itemPaymentEntries.some(entry => entry.itemQuantity <= 0 || entry.itemQuantity > (availableQuantityByItemId.get(entry.item.id) ?? 0))) {
      toast.error(tr('errors.noBatchPayableItems', 'Select at least one unpaid item.'));
      return false;
    }
    const principal = itemPaymentEntries.length > 0
      ? Number(itemPaymentEntries.reduce((sum, entry) => {
          const quantity = Math.max(0, Number(entry.itemQuantity ?? 1));
          const itemAmount = entry.itemAmount !== undefined
            ? Math.max(0, Number(entry.itemAmount || 0))
            : quoteTableItemQuantity(session.items || [], entry.item.id, quantity, unpaidAmountByItemId.get(entry.item.id) ?? 0, availableQuantityByItemId.get(entry.item.id) ?? 0);
          return sum + itemAmount;
        }, 0).toFixed(2))
      : parseMoneyInput(paymentAmount);

    if (principal <= 0) {
      toast.error(tr('errors.paymentAmountRequired', 'Enter a payment amount greater than zero.'));
      return false;
    }
    const tipValue = Math.max(0, parseMoneyInput(tipAmount));
    // Amount inputs and item allocations describe principal; canonical receipts
    // store the total collected, including this receipt's tip exactly once.
    const amount = Number((principal + tipValue).toFixed(2));
    const nextPaidAfterPayment = Number((paidTotal + principal).toFixed(2));
    const nextOutstandingAfterPayment = Number(Math.max(0, orderTotal - nextPaidAfterPayment).toFixed(2));
    const isFullySettledAfterPayment = Math.round(nextOutstandingAfterPayment * 100) === 0;
    const localPaymentItems = itemPaymentEntries.length > 0
      ? itemPaymentEntries.map(entry => {
          const itemPaymentQuantity = Math.max(0, Number(entry.itemQuantity ?? 1));
          const itemAmount = entry.itemAmount !== undefined
            ? Math.max(0, Number(entry.itemAmount || 0))
            : quoteTableItemQuantity(session.items || [], entry.item.id, itemPaymentQuantity, unpaidAmountByItemId.get(entry.item.id) ?? 0, availableQuantityByItemId.get(entry.item.id) ?? 0);
          const selectedItemIndex = Math.max(0, orderItems.findIndex(item => item.id === entry.item.id));
          return {
            order_item_id: entry.item.id,
            itemIndex: selectedItemIndex,
            itemName: itemDisplayName(entry.item, translatedItemFallback),
            item_name: itemDisplayName(entry.item, translatedItemFallback),
            itemQuantity: itemPaymentQuantity,
            item_quantity: itemPaymentQuantity,
            quantity: itemPaymentQuantity,
            itemAmount,
            item_amount: itemAmount,
            item_amount_cents: Math.round(itemAmount * 100),
          };
        })
      : undefined;

    const payload = buildTableSessionPaymentPayload({
      orderId: session.active_order_id,
      tableSessionId: session.id,
      amount,
      method,
      tipAmount: tipValue,
      seatNumber: requiresBalanceSettlement ? '' : seatNumber,
      idempotencyKey: `pos-tauri-table-payment-${session.id}-${Date.now()}`,
      items: localPaymentItems,
    });
    const localPaymentPayload: RecordPaymentParams = {
      orderId: session.active_order_id,
      order_id: session.active_order_id,
      method,
      payment_method: method,
      amount,
      amount_cents: Math.round(amount * 100),
      cashReceived: method === 'cash' ? amount : undefined,
      changeGiven: method === 'cash' ? 0 : undefined,
      tipAmount: tipValue,
      tip_amount: tipValue,
      tip_amount_cents: Math.round(tipValue * 100),
      tableCollectorShiftId: isWaiterRole(activeShift?.role_type) ? activeShift?.id : undefined,
      tableSessionId: session.id,
      table_session_id: session.id,
      seatNumber: !requiresBalanceSettlement && seatNumber ? Number(seatNumber) : undefined,
      seat_number: !requiresBalanceSettlement && seatNumber ? Number(seatNumber) : undefined,
      paymentOrigin: 'manual' as const,
      idempotencyKey: payload.idempotency_key,
      idempotency_key: payload.idempotency_key,
      items: localPaymentItems,
    };

    const connectedCard = method === 'card' && cardProviderConnected();
    if (connectedCard && collectingCard.current) return false;
    if (connectedCard) collectingCard.current = true;
    setIsSaving(true);
    try {
      const bridge = getBridge();
      if (connectedCard) {
        const orderId = session.active_order_id;
        const tableAllocation = {
          seatNumber: localPaymentPayload.seatNumber ?? null,
          items: (localPaymentItems ?? []).map(item => ({
            orderItemId: item.order_item_id, quantity: item.itemQuantity, amountCents: item.item_amount_cents,
          })),
        };
        const sale = (await bridge.payments.getSettlementSnapshot(orderId)).unresolvedDirectSale;
        let transactionRef: string | undefined;
        let deviceId: string | undefined;
        if (sale) {
          const saved = sale.tableAllocation;
          if (!sale.recoverable || !sale.id || !sale.deviceId || sale.tableSessionId !== session.id ||
              sale.amountCents !== Math.round(amount * 100) || sale.tipAllocation?.tipAmount !== tipValue ||
              !saved || saved.seatNumber !== tableAllocation.seatNumber || !Array.isArray(saved.items) ||
              saved.items.length !== tableAllocation.items.length || tableAllocation.items.some((item, index) => {
                const original = saved.items[index];
                return original?.orderItemId !== item.orderItemId || original.quantity !== item.quantity ||
                  original.amountCents !== item.amountCents;
              })) {
            toast.error(t('payment.checkoutOutcomeUnknown'));
            return false;
          }
          transactionRef = sale.id;
          deviceId = sale.deviceId;
          localPaymentPayload.currency = sale.currency;
          localPaymentPayload.tableCollectorShiftId = sale.tipAllocation.tipRecipientStaffShiftId;
        } else {
          const terminal = await lookupCardTerminal();
          if (terminal.kind !== 'ready') {
            toast.error(manualCardNoticeText(t, terminalLookupNotice(terminal) ?? 'provider_connected'));
            return false;
          }
          deviceId = terminal.deviceId;
          const charge = classifyOrdinaryTerminalReply(await bridge.ecr.processPayment(amount, {
            deviceId, orderId, tableSessionId: session.id, tableAllocation,
            tipAllocation: { tipAmount: tipValue, tipRecipientStaffShiftId: localPaymentPayload.tableCollectorShiftId },
          }));
          if (charge.verdict !== 'approved') {
            toast.error(t(charge.verdict === 'not_sent' ? 'payment.messages.cardDeclinedNothingCharged' : 'payment.checkoutOutcomeUnknown'));
            return false;
          }
          transactionRef = charge.transactionId;
        }
        Object.assign(localPaymentPayload, {
          transactionRef, terminalDeviceId: deviceId, terminalApproved: true, paymentOrigin: 'terminal',
          idempotencyKey: 'terminal-card:' + transactionRef, idempotency_key: 'terminal-card:' + transactionRef,
        });
      }
      const result: any = await bridge.payments.recordPayment(localPaymentPayload);
      if (connectedCard && notifyPaymentNotSaved(result, t, formatCurrency)) return false;
      const setAside = formatSetAsidePaymentMessage(result, t, formatCurrency);
      if (setAside) {
        toast.error(setAside);
        return false;
      }
      if (result?.success === false) {
        toast.error(paymentRefusalMessage(result.error, t) ?? tr('errors.paymentFailed', 'Payment failed'));
        return false;
      }

      setSession(current => {
        if (!current?.balance) {
          return current;
        }
        const nextPaid = Number(((Number(current.balance.paid_total || 0) + principal)).toFixed(2));
        const nextTip = Number(((Number(current.balance.tip_total || 0) + tipValue)).toFixed(2));
        const nextOutstanding = Number(Math.max(0, Number(current.balance.order_total || 0) - nextPaid).toFixed(2));
        return {
          ...current,
          status: Math.round(nextOutstanding * 100) === 0 ? 'settled' : 'partially_paid',
          balance: {
            ...current.balance,
            paid_total: nextPaid,
            tip_total: nextTip,
            outstanding_balance: nextOutstanding,
            payment_status: Math.round(nextOutstanding * 100) === 0 ? 'paid' : 'partially_paid',
          },
          order: current.order
            ? {
                ...current.order,
                payment_status: Math.round(nextOutstanding * 100) === 0 ? 'paid' : 'partially_paid',
              }
            : current.order,
        };
      });
      const createdAt = new Date().toISOString();
      const paymentId = String(result?.paymentId || result?.payment_id || crypto.randomUUID());
      setPaymentHistory(current => [
        {
          id: paymentId,
          method,
          amount,
          amount_cents: Math.round(amount * 100),
          tipAmount: tipValue,
          tip_amount_cents: Math.round(tipValue * 100),
          status: 'completed',
          createdAt,
          items: localPaymentItems,
        },
        ...current.filter(payment => payment.id !== paymentId),
      ]);
      if (localPaymentItems?.length) {
        setPaidItemRecords(current => [
          ...localPaymentItems.map(item => ({
            order_item_id: item.order_item_id,
            itemIndex: Number(item.itemIndex ?? 0),
            itemQuantity: Number(item.itemQuantity ?? item.quantity ?? 1),
            itemAmount: Number(item.itemAmount ?? item.item_amount ?? amount),
          })),
          ...current,
        ]);
      }
      toast.success(tr('messages.paymentRecorded', '{{method}} payment recorded', {
        method: method === 'cash' ? tr('paymentMethods.cash', 'Cash') : tr('paymentMethods.card', 'Card'),
      }));
      if (isFullySettledAfterPayment) {
        await closeSettledTableAfterPayment();
      } else {
        closeSecondaryModal();
        await refreshAll().catch(() => undefined);
      }
      return true;
    } catch (error) {
      console.error('[TableCheckManagerModal] Payment failed:', error);
      // Native payment persistence owns receipts and moved-money recovery.
      // A rejected collection must never become a raw server payment outbox.
      toast.error(paymentRefusalMessage(error, t) ?? (connectedCard ? t('payment.checkoutOutcomeUnknown') : tr('errors.paymentFailed', 'Payment failed')));
      return false;
    } finally {
      if (connectedCard) collectingCard.current = false;
      setIsSaving(false);
    }
  };

  const saveUpdatedOrderItems = async (
    nextItems: Array<Record<string, unknown>>,
    successMessage: string,
  ) => {
    const orderId = session?.active_order_id || session?.order?.id;
    if (!orderId) {
      toast.error(tr('errors.noActiveOrder', 'No active order is linked to this table.'));
      return;
    }
    if (isSavedSession || !checkContainsCompleteCanonicalOrder(session, canonicalOrderRef.current)) {
      toast.error(tr('errors.scopedItemEditUnavailable', 'Price and discount changes here require the complete unpaid, unsplit order. Paid checks need the settlement workflow; split or transferred items cannot be changed here yet.'));
      return;
    }

    setIsSaving(true);
    try {
      const bridge = getBridge();
      const result: any = await bridge.orders.updateItems(orderId, nextItems as any, {
        expectedVersion: session?.order?.version ?? (isSessionLocalOnly ? Number((canonicalOrderRef.current as any)?.version || 1) : undefined),
        tableSessionId: session?.id,
      });
      if (result?.success === false) {
        throw new Error(result.error || tr('errors.orderItemUpdateFailed', 'Order item update failed'));
      }

      if (!isSessionLocalOnly) {
        // A known server check is displayed only from its scoped response,
        // never from a guessed total of the replacement source-order lines.
        if (result?.session?.id === session?.id) {
          setSession(result.session);
          setPaymentAmount(Number(result.session.balance?.outstanding_balance || 0).toFixed(2));
          emitTableSessionBalanceUpdate(table?.id, result.session, guestCount);
        } else {
          await loadSession();
        }
        toast.success(successMessage);
        closeSecondaryModal();
        await Promise.resolve(onRefreshOrders());
        return;
      }

      const nextOrderItems = nextItems.map(tableItemFromEditable);
      const nextTotal = Number(nextOrderItems.reduce((sum, item) => sum + itemLineTotal(item), 0).toFixed(2));
      const nextOutstanding = Math.max(0, nextTotal - paidTotal);
      setSession(prev => prev
        ? {
            ...prev,
            balance: {
              ...prev.balance,
              order_total: nextTotal,
              outstanding_balance: nextOutstanding,
            },
            order: {
              ...(prev.order || { id: orderId }),
              total_amount: nextTotal,
              order_items: nextOrderItems,
            },
          }
        : prev);
      setPaymentAmount(nextOutstanding.toFixed(2));
      toast.success(successMessage);
      closeSecondaryModal();
      await Promise.resolve(onRefreshOrders());
    } catch (error) {
      console.error('[TableCheckManagerModal] Item edit failed:', error);
      toast.error(error instanceof Error ? error.message : tr('errors.orderItemUpdateFailed', 'Order item update failed'));
    } finally {
      setIsSaving(false);
    }
  };

  const applySelectedItemPrice = () => {
    if (!selectedItem) return;
    const nextUnitPrice = parseMoneyInput(itemPriceValue);
    const nextItems = orderItems.map(item => {
      const editable = toEditableOrderItem(item, translatedItemFallback);
      if (item.id !== selectedItem.id) {
        return editable;
      }
      const quantity = itemQuantity(item);
      return {
        ...editable,
        original_unit_price: editable.original_unit_price ?? itemUnitPrice(item),
        originalUnitPrice: editable.originalUnitPrice ?? itemUnitPrice(item),
        price: nextUnitPrice,
        unit_price: nextUnitPrice,
        unitPrice: nextUnitPrice,
        total_price: Number((nextUnitPrice * quantity).toFixed(2)),
        totalPrice: Number((nextUnitPrice * quantity).toFixed(2)),
        is_price_overridden: true,
        isPriceOverridden: true,
      };
    });
    void saveUpdatedOrderItems(nextItems, tr('messages.itemPriceUpdated', 'Item price updated'));
  };

  const applySelectedItemDiscount = () => {
    if (!selectedItem) return;
    const rawValue = parseMoneyInput(discountValue);
    const currentTotal = itemLineTotal(selectedItem);
    const discountAmount =
      discountMode === 'percentage'
        ? currentTotal * (Math.min(rawValue, 100) / 100)
        : Math.min(rawValue, currentTotal);
    const nextTotal = Math.max(0, Number((currentTotal - discountAmount).toFixed(2)));
    const nextUnitPrice = Number((nextTotal / itemQuantity(selectedItem)).toFixed(2));
    const nextItems = orderItems.map(item => {
      const editable = toEditableOrderItem(item, translatedItemFallback);
      if (item.id !== selectedItem.id) {
        return editable;
      }
      return {
        ...editable,
        original_unit_price: editable.original_unit_price ?? itemUnitPrice(item),
        originalUnitPrice: editable.originalUnitPrice ?? itemUnitPrice(item),
        price: nextUnitPrice,
        unit_price: nextUnitPrice,
        unitPrice: nextUnitPrice,
        total_price: nextTotal,
        totalPrice: nextTotal,
        discount: Number(discountAmount.toFixed(2)),
        discountAmount: Number(discountAmount.toFixed(2)),
        is_price_overridden: true,
        isPriceOverridden: true,
      };
    });
    void saveUpdatedOrderItems(nextItems, tr('messages.discountApplied', 'Discount applied'));
  };

  const emitTargetTransferBalanceUpdate = (nextTargetTableId: string, movedTotal: number) => {
    const targetTable = tables.find(candidate => candidate.id === nextTargetTableId);
    const existingBalance = targetTable?.balance || null;
    const existingOrderTotal = Math.max(0, Number(existingBalance?.order_total ?? 0) || 0);
    const existingPaidTotal = Math.max(0, Number(existingBalance?.paid_total ?? 0) || 0);
    const existingTipTotal = Math.max(0, Number(existingBalance?.tip_total ?? 0) || 0);

    emitCompatEvent('table-session-balance-updated', {
      tableId: nextTargetTableId,
      orderId: session?.active_order_id || session?.order?.id || targetTable?.currentOrderId || null,
      tableSessionId: targetTable?.tableSessionId || null,
      guestCount: targetTable?.guestCount ?? table?.guestCount ?? 1,
      occupiedSince: targetTable?.occupiedSince || new Date().toISOString(),
      orderTotal: Number((existingOrderTotal + Math.max(0, movedTotal)).toFixed(2)),
      paidTotal: existingPaidTotal,
      tipTotal: existingTipTotal,
    });
  };

  const transferItem = async () => {
    if (isSavedSession) return;
    if (requiresBalanceSettlement) {
      toast.error(balanceSettlementMessage);
      return;
    }
    if (!session || !selectedTransferItem || !targetTableId) {
      toast.error(tr('errors.selectItemAndTargetTable', 'Select an item and target table.'));
      return;
    }
    if (isSessionLocalOnly) {
      toast.error(tr('errors.localSessionTransferSyncing', 'This table check is still syncing. Refresh after sync before moving items.'));
      return;
    }

    const requestedQuantity = Math.max(0, Number(transferQuantity || 0));
    if (requestedQuantity <= 0 || requestedQuantity > selectedTransferAvailable) {
      toast.error(tr('errors.quantityUpTo', 'Enter a quantity up to {{quantity}}.', { quantity: selectedTransferAvailable }));
      return;
    }

    setIsSaving(true);
    const transferPayload = {
      order_item_id: selectedTransferItem.id,
      quantity: requestedQuantity,
      target_table_id: targetTableId,
      source_table_id: table?.id,
      target_seat_number: transferSeatNumber ? normalizeGuestCount(transferSeatNumber) : null,
      ...buildTransferPricingPayload(selectedTransferItem, requestedQuantity),
      client_event_id: `pos-tauri-table-item-transfer-${crypto.randomUUID()}`,
    };
    try {
      const result = await posApiPost<{ success?: boolean; source_session?: TableSessionDetails; target_session?: TableSessionDetails; service_request?: unknown; error?: string }>(
        `/api/pos/table-sessions/${encodeURIComponent(session.id)}/items/transfer`,
        transferPayload,
      );
      if (!result.success || result.data?.success === false) {
        throw new Error(result.error || result.data?.error || tr('errors.itemTransferFailed', 'Item transfer failed'));
      }
      const nextSourceSession = result.data?.source_session || session;
      setSession(nextSourceSession);
      emitTableSessionBalanceUpdate(table?.id, nextSourceSession, nextSourceSession.guest_count ?? table?.guestCount);
      if (result.data?.target_session) emitTableSessionBalanceUpdate(targetTableId, result.data.target_session);
      else if (!result.data?.service_request) emitTargetTransferBalanceUpdate(targetTableId, Number((itemUnitPrice(selectedTransferItem) * requestedQuantity).toFixed(2)));
      toast.success(result.data?.service_request ? String(t('waiterService.sent')) : tr('messages.itemMoved', 'Item moved to target table'));
      closeSecondaryModal();
      await refreshAll();
    } catch (error) {
      console.error('[TableCheckManagerModal] Item transfer failed:', error);
      if (isRetainedTableMutationError(error)) {
        toast.success(tr('messages.itemTransferQueued', 'Item transfer queued for sync'));
        closeSecondaryModal();
        return;
      }
      toast.error(tableMutationFailureMessage(error, tr('errors.itemTransferFailed', 'Item transfer failed')));
    } finally {
      setIsSaving(false);
    }
  };

  const recordBatchPayment = async (method: PaymentMethod) => {
    if (batchUnpaidItemEntries.length === 0) {
      toast.error(tr('errors.noBatchPayableItems', 'Select at least one unpaid item.'));
      return;
    }
    const saved = await recordPayment(method, { items: batchUnpaidItemEntries });
    if (saved) {
      clearBatchSelection();
    }
  };

  const transferBatchItems = async () => {
    if (isSavedSession) return;
    if (requiresBalanceSettlement) {
      toast.error(balanceSettlementMessage);
      return;
    }
    if (!session || !targetTableId) {
      toast.error(tr('errors.selectItemAndTargetTable', 'Select an item and target table.'));
      return;
    }
    if (isSessionLocalOnly) {
      toast.error(tr('errors.localSessionTransferSyncing', 'This table check is still syncing. Refresh after sync before moving items.'));
      return;
    }
    if (batchUnpaidItemEntries.length === 0) {
      toast.error(tr('errors.noBatchTransferItems', 'Select at least one unpaid item to move.'));
      return;
    }

    setIsSaving(true);
    const batchId = crypto.randomUUID();
    const transferPayloads = batchUnpaidItemEntries.map((entry, index) => ({
      order_item_id: entry.item.id,
      quantity: entry.itemQuantity,
      target_table_id: targetTableId,
      source_table_id: table?.id,
      target_seat_number: transferSeatNumber ? normalizeGuestCount(transferSeatNumber) : null,
      ...buildTransferPricingPayload(entry.item, entry.itemQuantity),
      client_event_id: `pos-tauri-table-batch-transfer-${crypto.randomUUID()}`,
      client_batch_id: batchId,
      client_batch_index: index,
    }));
    let batchRetained = false;

    try {
      await enqueueTableItemTransferBatch({ organizationId: table?.organizationId,
        branchId: table?.branchId, sourceSessionId: session.id, payloads: transferPayloads });
      batchRetained = true;
      let nextSourceSession: TableSessionDetails | null = null;
      let nextTargetSession: TableSessionDetails | null = null;
      for (const payload of transferPayloads) {
        const result = await posApiPost<{ success?: boolean; source_session?: TableSessionDetails; target_session?: TableSessionDetails; error?: string }>(
          `/api/pos/table-sessions/${encodeURIComponent(session.id)}/items/transfer`,
          payload,
        );
        if (!result.success || result.data?.success === false) {
          throw Object.assign(new Error(result.error || result.data?.error || tr('errors.itemTransferFailed', 'Item transfer failed')), {
            tableMutationQuarantinedCount: result.tableMutationQuarantinedCount,
          });
        }
        nextSourceSession = result.data?.source_session || nextSourceSession;
        nextTargetSession = result.data?.target_session || nextTargetSession;
      }

      if (nextSourceSession) {
        setSession(nextSourceSession);
        emitTableSessionBalanceUpdate(table?.id, nextSourceSession, nextSourceSession.guest_count ?? table?.guestCount);
      }
      if (nextTargetSession) emitTableSessionBalanceUpdate(targetTableId, nextTargetSession);
      else emitTargetTransferBalanceUpdate(
        targetTableId,
        Number(batchUnpaidItemEntries.reduce((sum, entry) => {
          return sum + itemUnitPrice(entry.item) * entry.itemQuantity;
        }, 0).toFixed(2)),
      );
      toast.success(tr('messages.batchItemsMoved', '{{count}} items moved to target table', { count: transferPayloads.length }));
      clearBatchSelection();
      closeSecondaryModal();
      await refreshAll();
    } catch (error) {
      console.error('[TableCheckManagerModal] Batch item transfer failed:', error);
      if (batchRetained && isRetainedTableMutationError(error)) {
        // The complete batch was atomically retained before its first request.
        // Native acknowledgement removes only the durable acknowledged prefix.
        toast.success(tr('messages.itemTransferQueued', 'Item transfer queued for sync'));
        clearBatchSelection();
        closeSecondaryModal();
        await refreshAll().catch(() => undefined);
        return;
      }
      toast.error(tableMutationFailureMessage(error, tr('errors.itemTransferFailed', 'Item transfer failed')));
    } finally {
      setIsSaving(false);
    }
  };

  const applyBatchItemDiscount = () => {
    if (batchSelectedItems.length === 0) {
      toast.error(tr('errors.noBatchSelectedItems', 'Select at least one item.'));
      return;
    }

    const rawValue = parseMoneyInput(discountValue);
    const selectedIds = new Set(batchSelectedItems.map(item => item.id));
    const selectedTotal = batchSelectedItems.reduce((sum, item) => sum + itemLineTotal(item), 0);
    const nextItems = orderItems.map(item => {
      const editable = toEditableOrderItem(item, translatedItemFallback);
      if (!selectedIds.has(item.id)) {
        return editable;
      }

      const currentTotal = itemLineTotal(item);
      const discountAmount =
        discountMode === 'percentage'
          ? currentTotal * (Math.min(rawValue, 100) / 100)
          : selectedTotal > 0
            ? Math.min(currentTotal, rawValue * (currentTotal / selectedTotal))
            : 0;
      const nextTotal = Math.max(0, Number((currentTotal - discountAmount).toFixed(2)));
      const nextUnitPrice = Number((nextTotal / itemQuantity(item)).toFixed(2));
      return {
        ...editable,
        original_unit_price: editable.original_unit_price ?? itemUnitPrice(item),
        originalUnitPrice: editable.originalUnitPrice ?? itemUnitPrice(item),
        price: nextUnitPrice,
        unit_price: nextUnitPrice,
        unitPrice: nextUnitPrice,
        total_price: nextTotal,
        totalPrice: nextTotal,
        discount: Number(discountAmount.toFixed(2)),
        discountAmount: Number(discountAmount.toFixed(2)),
        is_price_overridden: true,
        isPriceOverridden: true,
      };
    });

    void saveUpdatedOrderItems(
      nextItems,
      tr('messages.batchDiscountApplied', 'Discount applied to selected items'),
    ).then(clearBatchSelection);
  };

  const saveGuestCount = () => {
    void patchSession(
      { action: 'set_guest_count', guest_count: guestCount },
      tr('messages.guestCountUpdated', 'Guest count updated'),
    );
  };

  const saveWaiterAssignment = () => {
    const selectedWaiter = waiterOptions.find(option => option.id === selectedWaiterId);
    void patchSession(
      {
        action: 'assign_waiter',
        waiter_id: selectedWaiterId || null,
        waiter_name: selectedWaiter?.name || null,
      },
      selectedWaiter
        ? tr('messages.waiterAssigned', 'Waiter assigned')
        : tr('messages.waiterCleared', 'Waiter assignment cleared'),
    );
  };

  const closeTable = () => {
    void patchSession(
      { action: 'close', status: 'closed', release_status: 'cleaning' },
      tr('messages.tableClosedCleaning', 'Table closed and moved to cleaning'),
    );
  };

  const cancelOrderFromCheck = async (reason: string, returnChannel?: CancellationReturnChannel) => {
    if (isSavedSession) return;
    const orderId = session?.active_order_id;
    const tableSessionId = session?.id;
    if (!orderId || !tableSessionId || !reason.trim() || !cancelPlan) {
      return;
    }
    setIsSaving(true);
    try {
      const result = await runCancelApproval({
        scope: 'cash_drawer_control',
        action: (managerPin) => {
          const previous = cancelOriginalRef.current;
          if (previous && (previous.reason !== reason || previous.channel !== returnChannel)) throw new Error('CANCELLATION_REQUEST_CONFLICT');
          cancelOriginalRef.current = { reason, channel: returnChannel };
          return getBridge().orders.cancelWithApproval({ orderId, reason, tableSessionId, managerPin,
            ...tableCancellationFields(cancelPlan, returnChannel) });
        },
        title: String(t('tableRelease.cancelApprovalTitle', {
          defaultValue: 'Approve cancelling the order',
        })),
        subtitle: String(t('tableRelease.cancelApprovalSubtitle', {
          defaultValue: 'Enter the cashier or manager PIN. Nothing is charged.',
        })),
      });
      emitCanonicalTableCancellation(result, table!.id, orderId, tableSessionId);
    } catch (error) {
      setIsSaving(false);
      if (isOwingCancelDismissed(error)) {
        return;
      }
      toast.error(owingCancelFailureMessage(error, t));
      return;
    }
    setIsSaving(false);
    setCancelPlan(null);
    cancelOriginalRef.current = null;
    toast.success(String(t('tableRelease.orderCancelled', {
      defaultValue: 'Order cancelled and table released.',
    })));
    closeSecondaryModal();
    onClose();
    void Promise.all([
      Promise.resolve(onRefreshTables()),
      Promise.resolve(onRefreshOrders()),
    ]).catch(() => undefined);
  };

  // A manager clears a saved cancellation that never applied money (refused by
  // the server, never sent, or proven uncommitted), then the check is read
  // again for a new attempt. Nothing is charged or returned (06/10/2026: the
  // check manager had no way out of a refused attempt, which held the Z).
  const releaseSavedCancelAttempt = async () => {
    const orderId = session?.active_order_id;
    const plan = cancelPlan;
    if (isSavedSession || !orderId || !plan) return;
    setIsSaving(true);
    try {
      await runCancelApproval({
        scope: 'cash_drawer_control',
        action: (managerPin) => releaseRefusedTableCancellation(plan, managerPin),
        title: String(t('tableRelease.clearAttemptTitle', {
          defaultValue: 'Approve clearing the saved cancellation',
        })),
        subtitle: String(t('tableRelease.clearAttemptSubtitle', {
          defaultValue: 'A manager enters their own PIN. Nothing is charged or returned.',
        })),
      });
      toast.success(String(t('modals.orderCancellation.attemptCleared', {
        defaultValue: 'The saved cancellation was cleared. No money was returned. You can cancel the order again.',
      })));
      cancelOriginalRef.current = null;
      try {
        setCancelPlan(await prepareTableCancellation(orderId, plan.tableSessionId));
      } catch (error) {
        setCancelPlan(null);
        closeSecondaryModal();
        toast.error(owingCancelFailureMessage(error, t));
      }
    } catch (error) {
      if (!isOwingCancelDismissed(error)) toast.error(owingCancelFailureMessage(error, t));
    } finally {
      setIsSaving(false);
    }
  };

  const linkedTableLabels = (session?.tables || [])
    .filter(link => !link.released_at)
    .map(link => {
      const linked = tables.find(candidate => candidate.id === link.table_id);
      return linked ? formatTableDisplayNumber(linked.tableNumber) : link.table_id?.slice(0, 6);
    })
    .filter(Boolean);

  if (!isOpen || !table) {
    return null;
  }

  const staffOrderNumber = formatCompactOrderNumberForDisplay(getVisibleOrderNumber({
    display_order_number: session?.order?.display_order_number ?? undefined,
    order_number: session?.order?.order_number ?? undefined,
  }), session?.order?.created_at || session?.opened_at);
  const mainSubtitle = [
    staffOrderNumber
      ? tr('labels.orderNumber', 'Order {{number}}', { number: staffOrderNumber })
      : tr('labels.openTableSession', 'Open table session'),
    linkedTableLabels.length > 0 ? linkedTableLabels.join(', ') : null,
  ].filter(Boolean).join(' · ');
  const occupiedSinceLabel = formatOccupiedSince(
    session?.opened_at || table.occupiedSince,
    occupiedClockMs,
    {
      hoursMinutes: (hours, minutes) => tr('time.hoursMinutes', '{{hours}}h {{minutes}}m', { hours, minutes }),
      minutes: (minutes) => tr('time.minutes', '{{minutes}}m', { minutes }),
      occupiedSince: (time, duration) => tr('labels.occupiedSince', 'Occupied since {{time}} · {{duration}}', { time, duration }),
    },
  );

  const modalContent = (
    <motion.div
      {...cashierPortalProps}
      className="liquid-glass-modal-viewport"
      initial={{ opacity: 0 }}
      animate={{ opacity: 1 }}
      exit={{ opacity: 0 }}
    >
      <div className="liquid-glass-modal-backdrop" aria-hidden="true" />
      <motion.div
        {...panelMotion}
        ref={mainDialogRef}
        className="liquid-glass-modal-shell relative flex h-[92vh] w-full max-w-6xl flex-col overflow-hidden"
        role="dialog"
        aria-modal="true"
        aria-labelledby={mainTitleId}
      >
        <div className="liquid-glass-modal-header pos-glass-header--plain px-6 py-4">
          <div className="flex min-w-0 items-center gap-3">
            <div className="pos-glass-form-card flex h-11 w-11 shrink-0 items-center justify-center p-0! liquid-glass-modal-text-muted">
              <Receipt className="h-5 w-5" />
            </div>
            <div className="min-w-0">
              <h2 id={mainTitleId} className="truncate text-xl font-semibold liquid-glass-modal-title">
                {tr('title', 'Table {{number}} Check', { number: formatTableDisplayNumber(table.tableNumber) })}
              </h2>
              <p className="truncate text-sm liquid-glass-modal-text-muted">{mainSubtitle}</p>
              <div className="mt-1 flex flex-wrap items-center gap-2">
                {occupiedSinceLabel ? (
                  <span className="truncate text-xs font-medium liquid-glass-modal-text-muted">{occupiedSinceLabel}</span>
                ) : null}
                <button
                  type="button"
                  onClick={openAssignWaiterModal}
                  className="pos-raised inline-flex min-h-11 max-w-[220px] items-center gap-1.5 rounded-lg border border-(--pos-s-border) bg-(--pos-s-surface-2) px-2.5 py-1 text-xs font-semibold text-(--pos-s-fg) transition-colors"
                >
                  <UserCheck className="h-3.5 w-3.5 shrink-0" />
                  <span className="truncate">{currentWaiterLabel}</span>
                </button>
              </div>
            </div>
          </div>
          <div className="flex items-center gap-2">
            {session ? <span className={`rounded-lg border px-3 py-1 text-xs font-semibold ${
              outstanding > 0
                ? 'liquid-glass-modal-warning'
                : 'liquid-glass-modal-success'
            }`}>
              {outstanding > 0 ? tr('status.open', 'Open') : tr('status.settled', 'Settled')}
            </span> : null}
            <button
              type="button"
              onClick={onClose}
              className="liquid-glass-modal-close"
              aria-label={tr('aria.closeTableCheck', 'Close table check')}
            >
              <X className="h-5 w-5" />
            </button>
          </div>
        </div>

        <AnimatePresence initial={false}>
          {isSavedSession ? (
            <GlassReveal key="saved-check">
              <div role="status" className="pos-glass-form-card mx-6 mb-3 px-4! py-3! text-sm liquid-glass-modal-text-muted">
                {tr('messages.savedCheckReadOnly', 'Saved check — amounts may be stale. Reconnect to collect payment or make changes.')}
              </div>
            </GlassReveal>
          ) : null}
        </AnimatePresence>
        {isLoading ? (
          <div className="flex flex-1 items-center justify-center liquid-glass-modal-text-muted">
            <Loader2 className="mr-2 h-6 w-6 animate-spin" />
            {tr('messages.loading', 'Loading table check...')}
          </div>
        ) : !session ? (
          <div className="flex flex-1 items-center justify-center liquid-glass-modal-text-muted">
            {loadError || tr('messages.noOpenCheck', 'No open check found for this table.')}
          </div>
        ) : (
          <div className="pos-progressive-form grid min-h-0 flex-1 grid-cols-1 gap-3 overflow-hidden px-6 pb-5 pt-2 lg:grid-cols-[1fr_360px]">
            <section className={`flex min-h-0 flex-col overflow-hidden p-0! ${glassSurfaceClass}`}>
              <div className="flex items-center justify-between px-4 py-3">
                <div>
                  <h3 className="text-base font-semibold liquid-glass-modal-text">{tr('labels.items', 'Items')}</h3>
                  <p className="text-xs liquid-glass-modal-text-muted">
                    {tr('labels.onCheck', '{{count}} on check', { count: orderItems.length })}
                  </p>
                </div>
                <div className="flex items-center gap-2">
                  {isBatchMode ? (
                    <button
                      type="button"
                      onClick={clearBatchSelection}
                      className="pos-glass-field min-h-11 rounded-xl px-3 py-2 text-sm font-semibold"
                    >
                      {tr('actions.clearSelection', 'Clear')}
                    </button>
                  ) : null}
                  {!finishOnly && <ActionButton onClick={() => onAddItems(table, guestCount, session)} disabled={isSavedSession} tone="card" className="min-h-10">
                    <Plus className="h-4 w-4" />
                    {tr('actions.addItems', 'Add Items')}
                  </ActionButton>}
                </div>
              </div>
              <AnimatePresence initial={false}>
                {isBatchMode ? (
                  <motion.div
                    {...revealMotion}
                    className="px-3 pb-3"
                  >
                    <div className={`${glassSubtleSurfaceClass} flex flex-wrap items-center justify-between gap-3 p-3!`}>
                      <div>
                        <p className="text-sm font-semibold liquid-glass-modal-text">
                          {tr('labels.batchSelectedCount', '{{count}} selected', { count: batchSelectedItems.length })}
                        </p>
                        <p className="text-xs liquid-glass-modal-text-muted">
                          {tr('labels.batchSelectedTotal', '{{amount}} unpaid selected', { amount: money(batchSelectedTotal) })}
                        </p>
                      </div>
                      <div className="grid w-full grid-cols-3 gap-2 sm:w-auto sm:min-w-[420px]">
                        <ActionButton onClick={openBatchPayModal} disabled={batchSelectedTotal <= 0} tone="card" className="min-h-10">
                          <HandCoins className="h-4 w-4" />
                          {tr('actions.paySelected', 'Pay Selected')}
                        </ActionButton>
                        <ActionButton onClick={openBatchDiscountModal} tone="cash" className="min-h-10">
                          <Percent className="h-4 w-4" />
                          {tr('actions.discountSelected', 'Discount')}
                        </ActionButton>
                        {!finishOnly && <ActionButton onClick={openBatchTransferModal} disabled={batchUnpaidItemEntries.length === 0} tone="warn" className="min-h-10">
                          <MoveRight className="h-4 w-4" />
                          {tr('actions.transferSelected', 'Transfer')}
                        </ActionButton>}
                      </div>
                    </div>
                  </motion.div>
                ) : null}
              </AnimatePresence>
              <div className="hide-scrollbar min-h-0 flex-1 overflow-y-auto p-3">
                {orderItems.length === 0 ? (
                  <div className="flex h-full items-center justify-center liquid-glass-modal-text-muted">
                    {tr('messages.noItems', 'No items on this check yet.')}
                  </div>
                ) : (
                  <div className="space-y-2">
                    {orderItems.map((item) => {
                      const availableQuantity = availableQuantityByItemId.get(item.id) ?? Number(item.quantity || 0);
                      const paidQuantity = Math.max(0, Number(item.quantity || 0) - availableQuantity);
                      const unpaidAmount = unpaidAmountByItemId.get(item.id) ?? Number((itemUnitPrice(item) * availableQuantity).toFixed(2));
                      const paidAmount = Math.max(0, Number((itemLineTotal(item) - unpaidAmount).toFixed(2)));
                      const itemDiscountAmount = resolveTableCheckItemDiscount(item);
                      const itemPaid = availableQuantity <= 0;
                      const isSelectedForBatch = batchSelectedItemIds.includes(item.id);
                      return (
                        <motion.button
                          key={item.id}
                          type="button"
                          onPointerDown={(event) => handleItemPointerDown(item, event)}
                          onPointerUp={() => handleItemPointerUp(item)}
                          onPointerCancel={clearPressTimer}
                          onPointerLeave={clearPressTimer}
                          onKeyDown={(event) => {
                            if (event.key === 'Enter' || event.key === ' ') {
                              event.preventDefault();
                              if (isBatchMode) {
                                setBatchSelectedItemIds(current => toggleBatchItemSelection(current, item.id));
                              } else {
                                openItemActions(item);
                              }
                            }
                          }}
                          initial={reduceMotion ? false : { opacity: 0, y: 8 }}
                          animate={{ opacity: 1, y: 0 }}
                          transition={{ duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] }}
                          className={`grid min-h-11 w-full rounded-[20px] border grid-cols-[auto_1fr_auto] items-center gap-4 px-4 py-3 text-left transition-colors focus:outline-hidden focus:ring-2 focus:ring-(--pos-s-fg) ${
                            isSelectedForBatch ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg) active:translate-y-px active:shadow-(--pos-s-depth-press) [&_.liquid-glass-modal-text]:text-(--pos-s-sel-fg)! [&_.liquid-glass-modal-text-muted]:text-(--pos-s-sel-fg)!' : 'pos-glass-tap-card'
                          }`}
                        >
                          <span className={`flex h-6 w-6 shrink-0 items-center justify-center rounded-full border transition-colors ${
                            isSelectedForBatch
                              ? 'border-(--pos-s-sel-fg) bg-(--pos-s-sel-fg) text-(--pos-s-sel-bg)'
                              : isBatchMode
                                ? 'liquid-glass-modal-border text-transparent'
                                : 'border-transparent bg-transparent text-transparent'
                          }`}>
                            <Check className="h-3.5 w-3.5" />
                          </span>
                          <div className="min-w-0">
                            <p className="truncate text-base font-semibold liquid-glass-modal-text">{itemDisplayName(item, translatedItemFallback)}</p>
                            {serviceResponsibilityNames(session?.items, item.id).map(name => <p key={name} className="text-xs liquid-glass-modal-text-muted">{t('waiterService.itemResponsibility', { name })}</p>)}
                            <div className="mt-1 flex flex-wrap items-center gap-2 text-xs liquid-glass-modal-text-muted">
                              <span>{tr('labels.quantityShortValue', 'Qty {{quantity}}', { quantity: Number(item.quantity || 0) })}</span>
                              <span className="h-1 w-1 rounded-full bg-slate-500/40 dark:bg-white/25" />
                              <span className={itemPaid ? 'text-emerald-700 dark:text-emerald-300' : undefined}>
                                {itemPaid
                                  ? tr('labels.paid', 'Paid')
                                  : tr('labels.unpaidQuantity', 'Unpaid {{quantity}}', { quantity: availableQuantity })}
                              </span>
                              {paidQuantity > 0 && !itemPaid ? (
                                <>
                                  <span className="h-1 w-1 rounded-full bg-slate-500/40 dark:bg-white/25" />
                                  <span className="text-emerald-700 dark:text-emerald-300">
                                    {tr('labels.paidQuantity', 'Paid {{quantity}}', { quantity: paidQuantity })}
                                  </span>
                                </>
                              ) : null}
                              {item.is_price_overridden || item.discount || item.discountAmount || itemDiscountAmount > 0.009 ? (
                                <>
                                  <span className="h-1 w-1 rounded-full bg-slate-500/40 dark:bg-white/25" />
                                  <span className="text-emerald-700 dark:text-emerald-300">
                                    {itemDiscountAmount > 0.009
                                      ? tr('labels.discountAmount', 'Discount {{amount}}', { amount: money(itemDiscountAmount) })
                                      : tr('labels.adjusted', 'Adjusted')}
                                  </span>
                                </>
                              ) : null}
                            </div>
                          </div>
                          <div className="text-right">
                            {unpaidAmount > 0.009 ? (
                              <>
                                <p className="text-base font-semibold text-amber-700 dark:text-amber-300">
                                  {tr('labels.unpaidAmount', 'Unpaid {{amount}}', { amount: money(unpaidAmount) })}
                                </p>
                                {paidAmount > 0.009 ? (
                                  <p className="text-xs font-medium text-emerald-700 dark:text-emerald-300">
                                    {tr('labels.paidAmount', 'Paid {{amount}}', { amount: money(paidAmount) })}
                                  </p>
                                ) : null}
                                <p className="text-xs liquid-glass-modal-text-muted">
                                  {tr('labels.totalAmount', 'Total {{amount}}', { amount: money(itemLineTotal(item)) })}
                                </p>
                              </>
                            ) : (
                              <>
                                <p className="text-base font-semibold text-emerald-700 dark:text-emerald-300">{tr('labels.paid', 'Paid')}</p>
                                <p className="text-xs liquid-glass-modal-text-muted">
                                  {tr('labels.totalAmount', 'Total {{amount}}', { amount: money(itemLineTotal(item)) })}
                                </p>
                              </>
                            )}
                            <p className="text-xs liquid-glass-modal-text-muted">
                              {tr('labels.eachAmount', '{{amount}} each', { amount: money(itemUnitPrice(item)) })}
                            </p>
                          </div>
                        </motion.button>
                      );
                    })}
                  </div>
                )}
              </div>
            </section>

            <aside className="hide-scrollbar flex min-h-0 flex-col gap-3 overflow-y-auto">
              <div className={`${glassSurfaceClass}`}>
                <p className="text-xs font-medium uppercase tracking-wide liquid-glass-modal-text-muted">
                  {tr('labels.due', 'Due')}
                </p>
                <p className="mt-1 text-4xl font-semibold liquid-glass-modal-text">{money(outstanding)}</p>
                <div className="mt-4 grid grid-cols-2 gap-2">
                  <MetricTile label={tr('labels.total', 'Total')} value={money(orderTotal)} />
                  <AnimatePresence initial={false}>
                    {discountTotal > 0.009 ? (
                      <GlassReveal key="discount-summary">
                        <MetricTile label={tr('labels.discount', 'Discount')} value={money(discountTotal)} tone="due" />
                      </GlassReveal>
                    ) : null}
                  </AnimatePresence>
                  <MetricTile label={tr('labels.paid', 'Paid')} value={money(paidTotal)} tone="paid" />
                  <MetricTile label={tr('labels.tips', 'Tips')} value={money(tipTotal)} tone="tip" />
                  <button
                    type="button"
                    disabled={finishOnly}
                    onClick={() => setSecondaryModal('covers')}
                    className="pos-raised min-h-11 rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) px-4 py-3 text-left transition-colors"
                  >
                    <p className="text-[11px] font-medium uppercase tracking-wide liquid-glass-modal-text-muted">
                      {tr('labels.covers', 'Covers')}
                    </p>
                    <p className="mt-1 text-xl font-semibold liquid-glass-modal-text">{guestCount}</p>
                  </button>
                </div>
              </div>

              <AnimatePresence initial={false}>
                {paymentHistory.length > 0 ? (
                  <GlassReveal key="payment-history">
                    <div className={`${glassSurfaceClass} p-3!`}>
                      <div className="mb-2 flex items-center justify-between gap-2">
                        <p className="text-xs font-medium uppercase tracking-wide liquid-glass-modal-text-muted">
                          {tr('labels.paymentsAdded', 'Payments Added')}
                        </p>
                        <span className="text-xs font-semibold text-emerald-700 dark:text-emerald-300">{money(paidTotal)}</span>
                      </div>
                      <div className="space-y-2">
                        {paymentHistory.slice(0, 5).map((payment, index) => {
                          const amount = paymentRecordAmount(payment);
                          const tip = paymentRecordTip(payment);
                          const method = String(payment.method || '').toLowerCase() === 'card'
                            ? tr('paymentMethods.card', 'Card')
                            : tr('paymentMethods.cash', 'Cash');
                          const time = formatPaymentTimestamp(payment.createdAt || payment.created_at);
                          return (
                            <div key={payment.id || `${method}-${amount}-${index}`} className={`${glassSubtleSurfaceClass} flex items-center justify-between gap-3 px-3! py-2!`}>
                              <div className="min-w-0">
                                <p className="truncate text-sm font-semibold liquid-glass-modal-text">+ {money(amount)} {method}</p>
                                <p className="truncate text-xs liquid-glass-modal-text-muted">
                                  {time || tr('labels.recorded', 'Recorded')}
                                  {tip > 0 ? ` · ${tr('labels.tipAmount', 'Tip {{amount}}', { amount: money(tip) })}` : ''}
                                </p>
                              </div>
                              <span className="shrink-0 text-xs font-semibold text-amber-700 dark:text-amber-300">
                                {tr('labels.dueAmount', 'Due {{amount}}', { amount: money(outstanding) })}
                              </span>
                            </div>
                          );
                        })}
                      </div>
                      <div className="mt-3 flex items-center justify-between pt-2 text-sm">
                        <span className="liquid-glass-modal-text-muted">{tr('labels.unpaid', 'Unpaid')}</span>
                        <span className="font-semibold liquid-glass-modal-text">{money(outstanding)}</span>
                      </div>
                    </div>
                  </GlassReveal>
                ) : null}
              </AnimatePresence>

              <div className="grid grid-cols-2 gap-2">
                <ActionButton onClick={() => openPayTableModal()} tone="card" disabled={isSavedSession || outstanding <= 0}>
                  <HandCoins className="h-4 w-4" />
                  {tr('actions.pay', 'Pay')}
                </ActionButton>
                <ActionButton onClick={() => openPayTableModal(outstanding / Math.max(1, guestCount))} disabled={isSavedSession || outstanding <= 0}>
                  <Users className="h-4 w-4" />
                  {tr('actions.perPerson', 'Per Person')}
                </ActionButton>
                {!finishOnly && <>
                <ActionButton onClick={openMoveTableModal}>
                  <ArrowRightLeft className="h-4 w-4" />
                  {tr('actions.move', 'Move')}
                </ActionButton>
                <ActionButton onClick={openMergeTableModal} tone="purple">
                  <Shuffle className="h-4 w-4" />
                  {tr('actions.merge', 'Merge')}
                </ActionButton>
                <ActionButton onClick={openAssignWaiterModal}>
                  <UserCheck className="h-4 w-4" />
                  {tr('actions.assignWaiter', 'Assign')}
                </ActionButton>
                </>}
              </div>

              <div className="pt-1">
                <p className="mb-2 text-xs font-medium uppercase tracking-wide liquid-glass-modal-text-muted">
                  {tr('labels.settlement', 'Settlement')}
                </p>
                <ActionButton onClick={closeTable} disabled={isSaving || isSavedSession || outstanding > 0} tone="cash" className="w-full">
                  <Check className="h-4 w-4" />
                  {tr('actions.closeTable', 'Close Table')}
                </ActionButton>
                {session?.active_order_id ? (
                  <ActionButton
                    onClick={() => {
                      if (isSaving) return;
                      setIsSaving(true);
                      void prepareTableCancellation(session.active_order_id as string, session.id)
                        .then((plan) => {
                          if (plan.requestId !== cancelPlan?.requestId) cancelOriginalRef.current = null;
                          setCancelPlan(plan);
                          setSecondaryModal('cancel-order');
                        })
                        .catch(error => toast.error(owingCancelFailureMessage(error, t)))
                        .finally(() => setIsSaving(false));
                    }}
                    disabled={isSaving || isSavedSession}
                    tone="warn"
                    className="mt-2 w-full"
                  >
                    <Ban className="h-4 w-4" />
                    {String(t('tableRelease.cancelOrder', { defaultValue: 'Cancel the order' }))}
                  </ActionButton>
                ) : null}
              </div>
            </aside>
          </div>
        )}

        <AnimatePresence initial={false}>
          {secondaryModal === 'pay-table' ? (
            <SecondarySheet
              title={tr('actions.payTable', 'Pay Table')}
              subtitle={tr('labels.outstandingAmount', 'Outstanding {{amount}}', { amount: money(outstanding) })}
              icon={<HandCoins className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <div className="grid grid-cols-2 gap-2">
                  <ActionButton onClick={() => void recordPayment('cash')} disabled={isSaving || isSavedSession} tone="cash">
                    <CashHandIcon className="h-4 w-4" />
                    {tr('paymentMethods.cash', 'Cash')}
                  </ActionButton>
                  <ActionButton onClick={() => void recordPayment('card')} disabled={isSaving || isSavedSession} tone="card">
                    <CreditCard className="h-4 w-4" />
                    {tr('paymentMethods.card', 'Card')}
                  </ActionButton>
                </div>
              }
            >
              <div className="pos-glass-form-card grid grid-cols-3 gap-3">
                <FormField label={tr('labels.amount', 'Amount')}>
                  <CentsMoneyInput
                    value={paymentAmount}
                    onValueChange={setPaymentAmount}
                    className={glassInputClass}
                  />
                </FormField>
                <FormField label={tr('labels.tip', 'Tip')}>
                  <CentsMoneyInput
                    value={tipAmount}
                    onValueChange={setTipAmount}
                    className={glassInputClass}
                  />
                </FormField>
                <FormField label={tr('labels.seat', 'Seat')}>
                  <input
                    value={seatNumber}
                    onChange={(event) => setSeatNumber(event.target.value)}
                    placeholder={tr('labels.all', 'All')}
                    className={glassInputClass}
                  />
                </FormField>
              </div>
              <div className="grid grid-cols-2 gap-2">
                <ActionButton onClick={() => setPaymentAmount(outstanding.toFixed(2))}>
                  {tr('actions.fullTable', 'Full Table')}
                </ActionButton>
                <ActionButton onClick={() => setPaymentAmount((outstanding / Math.max(1, guestCount)).toFixed(2))}>
                  <Users className="h-4 w-4" />
                  {tr('actions.perPerson', 'Per Person')}
                </ActionButton>
              </div>
              <MetricTile label={tr('labels.total', 'Total')} value={money(Number((parseMoneyInput(paymentAmount) + Math.max(0, parseMoneyInput(tipAmount))).toFixed(2)))} />

            </SecondarySheet>
          ) : null}

          {secondaryModal === 'batch-pay' && isBatchMode ? (
            <SecondarySheet
              title={tr('actions.paySelectedItems', 'Pay Selected Items')}
              subtitle={tr('labels.batchSelectedSummary', '{{count}} items · {{amount}} unpaid', {
                count: batchUnpaidItemEntries.length,
                amount: money(batchSelectedTotal),
              })}
              icon={<HandCoins className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <div className="grid grid-cols-2 gap-2">
                  <ActionButton onClick={() => void recordBatchPayment('cash')} disabled={isSaving || isSavedSession || batchSelectedTotal <= 0} tone="cash">
                    <CashHandIcon className="h-4 w-4" />
                    {tr('paymentMethods.cash', 'Cash')}
                  </ActionButton>
                  <ActionButton onClick={() => void recordBatchPayment('card')} disabled={isSaving || isSavedSession || batchSelectedTotal <= 0} tone="card">
                    <CreditCard className="h-4 w-4" />
                    {tr('paymentMethods.card', 'Card')}
                  </ActionButton>
                </div>
              }
            >
              <div className="pos-glass-form-card grid grid-cols-3 gap-3">
                <MetricTile label={tr('labels.amount', 'Amount')} value={money(batchSelectedTotal)} tone="due" />
                <FormField label={tr('labels.tip', 'Tip')}>
                  <CentsMoneyInput
                    value={tipAmount}
                    onValueChange={setTipAmount}
                    className={glassInputClass}
                  />
                </FormField>
                <FormField label={tr('labels.seat', 'Seat')}>
                  <input
                    value={seatNumber}
                    onChange={(event) => setSeatNumber(event.target.value)}
                    placeholder={tr('labels.all', 'All')}
                    className={glassInputClass}
                  />
                </FormField>
              </div>
              <div className={`${glassSubtleSurfaceClass} max-h-36 overflow-y-auto p-3! text-sm liquid-glass-modal-text-muted`}>
                {batchUnpaidItemEntries.map(entry => (
                  <div key={entry.item.id} className="flex items-center justify-between gap-3 py-1">
                    <span className="truncate">{itemDisplayName(entry.item, translatedItemFallback)} · {tr('labels.quantityShortValue', 'Qty {{quantity}}', { quantity: entry.itemQuantity })}</span>
                    <span className="shrink-0 font-semibold text-amber-700 dark:text-amber-300">{money(entry.itemAmount)}</span>
                  </div>
                ))}
              </div>
              <MetricTile label={tr('labels.total', 'Total')} value={money(Number((batchSelectedTotal + Math.max(0, parseMoneyInput(tipAmount))).toFixed(2)))} />

            </SecondarySheet>
          ) : null}

          {!finishOnly && secondaryModal === 'batch-transfer' && isBatchMode ? (
            <SecondarySheet
              title={tr('actions.transferSelectedItems', 'Transfer Selected Items')}
              subtitle={tr('labels.batchSelectedCount', '{{count}} selected', { count: batchUnpaidItemEntries.length })}
              icon={<MoveRight className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <ActionButton onClick={() => void transferBatchItems()} disabled={isSaving || isSavedSession || !targetTableId} tone="warn" className="w-full">
                  <MoveRight className="h-4 w-4" />
                  {tr('actions.moveSelectedQuantities', 'Move Selected Quantities')}
                </ActionButton>
              }
            >
              <div className="pos-glass-form-card grid grid-cols-2 gap-3">
                <FieldGroup label={tr('labels.targetTable', 'Target Table')} labelId="table-check-batch-target">
                  <TableDestinationPicker
                    value={targetTableId}
                    onChange={setTargetTableId}
                    options={itemTransferTables}
                    optionLabel={(candidate) => tr('labels.tableNumber', 'Table {{number}}', { number: formatTableDisplayNumber(candidate.tableNumber) })}
                    emptyLabel={tr('labels.selectTable', 'Select table')}
                    labelledBy="table-check-batch-target"
                  />
                </FieldGroup>
                <FormField label={tr('labels.seat', 'Seat')}>
                  <input
                    value={transferSeatNumber}
                    onChange={(event) => setTransferSeatNumber(event.target.value)}
                    placeholder={tr('labels.optional', 'Optional')}
                    className={glassInputClass}
                  />
                </FormField>
              </div>
              <div className={`${glassSubtleSurfaceClass} max-h-40 overflow-y-auto p-3! text-sm liquid-glass-modal-text-muted`}>
                {batchUnpaidItemEntries.map(entry => (
                  <div key={entry.item.id} className="flex items-center justify-between gap-3 py-1">
                    <span className="truncate">{itemDisplayName(entry.item, translatedItemFallback)}</span>
                    <span className="shrink-0 font-semibold liquid-glass-modal-text">
                      {tr('labels.quantityShortValue', 'Qty {{quantity}}', { quantity: entry.itemQuantity })}
                    </span>
                  </div>
                ))}
              </div>

            </SecondarySheet>
          ) : null}

          {secondaryModal === 'batch-discount' && isBatchMode ? (
            <SecondarySheet
              title={tr('actions.discountSelectedItems', 'Discount Selected Items')}
              subtitle={tr('labels.batchSelectedSummary', '{{count}} items · {{amount}} unpaid', {
                count: batchSelectedItems.length,
                amount: money(batchSelectedTotal),
              })}
              icon={<Percent className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <ActionButton onClick={applyBatchItemDiscount} disabled={isSaving || isSavedSession} tone="cash" className="w-full">
                  <Check className="h-4 w-4" />
                  {tr('actions.applyDiscountToSelected', 'Apply to Selected')}
                </ActionButton>
              }
            >
              <div className={`${glassSubtleSurfaceClass} grid grid-cols-2 gap-2 p-2!`}>
                <button
                  type="button"
                  onClick={() => setDiscountMode('percentage')}
                  className={`min-h-11 rounded-xl border px-3 py-2 text-sm font-semibold transition-colors ${
                    discountMode === 'percentage'
                      ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)'
                      : 'pos-glass-field'
                  }`}
                >
                  {tr('labels.percent', 'Percent')}
                </button>
                <button
                  type="button"
                  onClick={() => setDiscountMode('fixed')}
                  className={`min-h-11 rounded-xl border px-3 py-2 text-sm font-semibold transition-colors ${
                    discountMode === 'fixed'
                      ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)'
                      : 'pos-glass-field'
                  }`}
                >
                  {tr('labels.amount', 'Amount')}
                </button>
              </div>
              <div className="pos-glass-form-card">
                <FormField label={discountMode === 'percentage' ? tr('labels.percent', 'Percent') : tr('labels.amount', 'Amount')}>
                  {discountMode === 'fixed' ? (
                    <CentsMoneyInput
                      value={discountValue}
                      onValueChange={setDiscountValue}
                      className={glassInputClass}
                    />
                  ) : (
                    <input
                      value={discountValue}
                      onChange={(event) => setDiscountValue(event.target.value)}
                      onBlur={() => setDiscountValue(formatMoneyInput(discountValue))}
                      inputMode="decimal"
                      className={glassInputClass}
                    />
                  )}
                </FormField>
              </div>

            </SecondarySheet>
          ) : null}

          {secondaryModal === 'item-actions' && selectedItem ? (
            <SecondarySheet
              title={itemDisplayName(selectedItem, translatedItemFallback)}
              subtitle={
                <>
                  {selectedItemUnpaidAmount > 0.009 ? (
                    <span className="font-semibold text-amber-700 dark:text-amber-300">
                      {tr('labels.unpaidAmount', 'Unpaid {{amount}}', { amount: money(selectedItemUnpaidAmount) })}
                    </span>
                  ) : (
                    <span className="font-semibold text-emerald-700 dark:text-emerald-300">{tr('labels.paid', 'Paid')}</span>
                  )}
                  {selectedItemPaidAmount > 0.009 ? (
                    <span className="font-semibold text-emerald-700 dark:text-emerald-300">
                      {tr('labels.paidAmount', 'Paid {{amount}}', { amount: money(selectedItemPaidAmount) })}
                    </span>
                  ) : null}
                  <span className="liquid-glass-modal-text-muted">
                    {tr('labels.totalAndQty', 'Total {{amount}} · Qty {{quantity}}', {
                      amount: money(itemLineTotal(selectedItem)),
                      quantity: itemQuantity(selectedItem),
                    })}
                  </span>
                </>
              }
              icon={<Layers className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
            >
              <AnimatePresence initial={false}>
                {itemActionMode === 'menu' ? (
                  <GlassReveal key="item-menu" className="grid gap-2">
                    <ActionButton onClick={() => {
                      if (requiresBalanceSettlement) { toast.error(balanceSettlementMessage); openPayTableModal(); }
                      else setItemActionMode('pay');
                    }} disabled={selectedItemAvailable <= 0 || selectedItemUnpaidAmount <= 0} tone="card">
                      <HandCoins className="h-4 w-4" />
                      {tr('actions.payItem', 'Pay Item')}
                    </ActionButton>
                    <ActionButton onClick={() => setItemActionMode('price')}>
                      <PencilLine className="h-4 w-4" />
                      {tr('actions.changePrice', 'Change Price')}
                    </ActionButton>
                    <ActionButton onClick={() => setItemActionMode('discount')} tone="cash">
                      <Percent className="h-4 w-4" />
                      {tr('actions.discount', 'Discount')}
                    </ActionButton>
                    {!finishOnly && <ActionButton onClick={() => openTransferModal(selectedItem)} disabled={selectedItemAvailable <= 0} tone="warn">
                      <MoveRight className="h-4 w-4" />
                      {tr('actions.transfer', 'Transfer')}
                    </ActionButton>}
                  </GlassReveal>
                ) : null}
              </AnimatePresence>

              <AnimatePresence initial={false}>
                {itemActionMode === 'pay' ? (
                  <GlassReveal key="item-pay" className="space-y-4">
                    <div className="pos-glass-form-card grid grid-cols-[1fr_110px] gap-3">
                      <MetricTile label={tr('labels.amount', 'Amount')} value={money(selectedItemPayAmount)} tone="due" />
                      <FormField label={tr('labels.quantityShort', 'Qty')}>
                        <input
                          value={itemPayQuantity}
                          onChange={(event) => setItemPayQuantity(event.target.value)}
                          className={glassInputClass}
                        />
                      </FormField>
                    </div>
                    <div className="grid grid-cols-2 gap-2">
                      <ActionButton
                        onClick={() => void recordPayment('cash', {
                          item: selectedItem,
                          itemQuantity: Math.min(Number(itemPayQuantity || 1), selectedItemAvailable || 1),
                          itemAmount: selectedItemPayAmount,
                        })}
                        disabled={isSaving || isSavedSession}
                        tone="cash"
                      >
                        <CashHandIcon className="h-4 w-4" />
                        {tr('paymentMethods.cash', 'Cash')}
                      </ActionButton>
                      <ActionButton
                        onClick={() => void recordPayment('card', {
                          item: selectedItem,
                          itemQuantity: Math.min(Number(itemPayQuantity || 1), selectedItemAvailable || 1),
                          itemAmount: selectedItemPayAmount,
                        })}
                        disabled={isSaving || isSavedSession}
                        tone="card"
                      >
                        <CreditCard className="h-4 w-4" />
                        {tr('paymentMethods.card', 'Card')}
                      </ActionButton>
                    </div>
                  </GlassReveal>
                ) : null}
              </AnimatePresence>

              <AnimatePresence initial={false}>
                {itemActionMode === 'price' ? (
                  <GlassReveal key="item-price" className="space-y-4">
                    <div className="pos-glass-form-card">
                      <FormField label={tr('labels.unitPrice', 'Unit Price')}>
                        <CentsMoneyInput
                          value={itemPriceValue}
                          onValueChange={setItemPriceValue}
                          className={glassInputClass}
                        />
                      </FormField>
                    </div>
                    <ActionButton onClick={applySelectedItemPrice} disabled={isSaving || isSavedSession} tone="card" className="w-full">
                      <Check className="h-4 w-4" />
                      {tr('actions.savePrice', 'Save Price')}
                    </ActionButton>
                  </GlassReveal>
                ) : null}
              </AnimatePresence>

              <AnimatePresence initial={false}>
                {itemActionMode === 'discount' ? (
                  <GlassReveal key="item-discount" className="space-y-4">
                    <div className={`${glassSubtleSurfaceClass} grid grid-cols-2 gap-2 p-2!`}>
                      <button
                        type="button"
                        onClick={() => setDiscountMode('percentage')}
                        className={`min-h-11 rounded-xl border px-3 py-2 text-sm font-semibold transition-colors ${
                          discountMode === 'percentage'
                            ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)'
                            : 'pos-glass-field'
                        }`}
                      >
                        {tr('labels.percent', 'Percent')}
                      </button>
                      <button
                        type="button"
                        onClick={() => setDiscountMode('fixed')}
                        className={`min-h-11 rounded-xl border px-3 py-2 text-sm font-semibold transition-colors ${
                          discountMode === 'fixed'
                            ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)'
                            : 'pos-glass-field'
                        }`}
                      >
                        {tr('labels.amount', 'Amount')}
                      </button>
                    </div>
                    <div className="pos-glass-form-card">
                      <FormField label={discountMode === 'percentage' ? tr('labels.percent', 'Percent') : tr('labels.amount', 'Amount')}>
                        {discountMode === 'fixed' ? (
                          <CentsMoneyInput
                            value={discountValue}
                            onValueChange={setDiscountValue}
                            className={glassInputClass}
                          />
                        ) : (
                          <input
                            value={discountValue}
                            onChange={(event) => setDiscountValue(event.target.value)}
                            className={glassInputClass}
                          />
                        )}
                      </FormField>
                    </div>
                    <ActionButton onClick={applySelectedItemDiscount} disabled={isSaving || isSavedSession} tone="cash" className="w-full">
                      <Check className="h-4 w-4" />
                      {tr('actions.applyDiscount', 'Apply Discount')}
                    </ActionButton>
                  </GlassReveal>
                ) : null}
              </AnimatePresence>
            </SecondarySheet>
          ) : null}

          {!finishOnly && secondaryModal === 'transfer-item' && selectedTransferItem ? (
            <SecondarySheet
              title={tr('actions.transferItem', 'Transfer Item')}
              subtitle={itemDisplayName(selectedTransferItem, translatedItemFallback)}
              icon={<MoveRight className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <ActionButton onClick={() => void transferItem()} disabled={isSaving || isSavedSession || !targetTableId} tone="warn" className="w-full">
                  <MoveRight className="h-4 w-4" />
                  {tr('actions.moveQuantity', 'Move Quantity')}
                </ActionButton>
              }
            >
              <div className="pos-glass-form-card grid grid-cols-2 gap-3">
                <FieldGroup label={tr('labels.targetTable', 'Target Table')} labelId="table-check-transfer-target">
                  <TableDestinationPicker
                    value={targetTableId}
                    onChange={setTargetTableId}
                    options={itemTransferTables}
                    optionLabel={(candidate) => tr('labels.tableNumber', 'Table {{number}}', { number: formatTableDisplayNumber(candidate.tableNumber) })}
                    emptyLabel={tr('labels.selectTable', 'Select table')}
                    labelledBy="table-check-transfer-target"
                  />
                </FieldGroup>
                <FormField label={tr('labels.quantityShort', 'Qty')}>
                  <input
                    value={transferQuantity}
                    onChange={(event) => setTransferQuantity(event.target.value)}
                    className={glassInputClass}
                  />
                </FormField>
                <FormField label={tr('labels.seat', 'Seat')}>
                  <input
                    value={transferSeatNumber}
                    onChange={(event) => setTransferSeatNumber(event.target.value)}
                    placeholder={tr('labels.optional', 'Optional')}
                    className={glassInputClass}
                  />
                </FormField>
                <MetricTile label={tr('labels.available', 'Available')} value={String(selectedTransferAvailable)} />
              </div>

            </SecondarySheet>
          ) : null}

          {!finishOnly && secondaryModal === 'move-table' ? (
            <SecondarySheet
              title={tr('actions.moveTable', 'Move Table')}
              subtitle={tr('labels.fromTable', 'From table {{number}}', { number: formatTableDisplayNumber(table.tableNumber) })}
              icon={<ArrowRightLeft className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <ActionButton
                  onClick={() => targetTableId && void patchSession(
                    { action: 'move_table', target_table_id: targetTableId, release_source_tables: true },
                    tr('messages.tableMoved', 'Table moved'),
                  )}
                  disabled={isSaving || isSavedSession || !targetTableId}
                  tone="card"
                  className="w-full"
                >
                  <ArrowRightLeft className="h-4 w-4" />
                  {tr('actions.moveCheck', 'Move Check')}
                </ActionButton>
              }
            >
              <div className="pos-glass-form-card">
                <FieldGroup label={tr('labels.targetTable', 'Target Table')} labelId="table-check-move-target">
                  <TableDestinationPicker
                    value={targetTableId}
                    onChange={setTargetTableId}
                    options={availableTables}
                    optionLabel={(candidate) => tr('labels.tableNumber', 'Table {{number}}', { number: formatTableDisplayNumber(candidate.tableNumber) })}
                    emptyLabel={tr('labels.selectTable', 'Select table')}
                    labelledBy="table-check-move-target"
                  />
                </FieldGroup>
              </div>

            </SecondarySheet>
          ) : null}

          {!finishOnly && secondaryModal === 'merge-table' ? (
            <SecondarySheet
              title={tr('actions.mergeTable', 'Merge Table')}
              subtitle={tr('labels.intoTable', 'Into table {{number}}', { number: formatTableDisplayNumber(table.tableNumber) })}
              icon={<Shuffle className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <ActionButton
                  onClick={() => mergeTableId && void patchSession(
                    { action: 'merge_table', table_ids: [mergeTableId] },
                    tr('messages.tableMerged', 'Table merged into check'),
                  )}
                  disabled={isSaving || isSavedSession || !mergeTableId}
                  tone="purple"
                  className="w-full"
                >
                  <Shuffle className="h-4 w-4" />
                  {tr('actions.merge', 'Merge')}
                </ActionButton>
              }
            >
              <div className="pos-glass-form-card">
                <FieldGroup label={tr('labels.table', 'Table')} labelId="table-check-merge-target">
                  <TableDestinationPicker
                    value={mergeTableId}
                    onChange={setMergeTableId}
                    options={mergeTables}
                    optionLabel={(candidate) => tr('labels.tableNumber', 'Table {{number}}', { number: formatTableDisplayNumber(candidate.tableNumber) })}
                    emptyLabel={tr('labels.selectTable', 'Select table')}
                    labelledBy="table-check-merge-target"
                  />
                  <p className="mt-2 text-sm liquid-glass-modal-text-muted">{tr('messages.mergeCompatibleChecks', 'Occupied tables can be merged when they contain parts of the same order. Checks from different orders must stay separate.')}</p>
                </FieldGroup>
              </div>

            </SecondarySheet>
          ) : null}

          {!finishOnly && secondaryModal === 'assign-waiter' ? (
            <SecondarySheet
              title={tr('actions.assignWaiter', 'Assign Waiter')}
              subtitle={tr('labels.tableNumber', 'Table {{number}}', { number: formatTableDisplayNumber(table.tableNumber) })}
              icon={<UserCheck className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <ActionButton onClick={saveWaiterAssignment} disabled={isSaving || isSavedSession} tone="card" className="w-full">
                  <Check className="h-4 w-4" />
                  {tr('actions.saveWaiter', 'Save Waiter')}
                </ActionButton>
              }
            >
              <div className="grid gap-2">
                <button
                  type="button"
                  onClick={() => setSelectedWaiterId('')}
                  className={`flex min-h-11 items-center justify-between gap-3 rounded-[20px] border px-3 py-3 text-left transition-colors ${
                    selectedWaiterId === ''
                      ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg) active:translate-y-px active:shadow-(--pos-s-depth-press)'
                      : 'pos-glass-tap-card'
                  }`}
                >
                  <span className={`font-semibold ${selectedWaiterId === '' ? 'text-(--pos-s-sel-fg)' : 'liquid-glass-modal-text'}`}>{tr('labels.unassignedWaiter', 'Unassigned')}</span>
                  {selectedWaiterId === '' ? <Check className="h-4 w-4 text-(--pos-s-sel-fg)" /> : null}
                </button>
                <AnimatePresence initial={false}>
                  {isLoadingWaiters ? (
                    <GlassReveal key="staff-loading">
                      <div className="pos-glass-form-card flex items-center justify-center px-3! py-6! liquid-glass-modal-text-muted">
                        <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                        {tr('messages.loadingStaff', 'Loading staff...')}
                      </div>
                    </GlassReveal>
                  ) : waiterOptions.length === 0 ? (
                    <GlassReveal key="staff-empty">
                      <div className="pos-glass-form-card px-3! py-6! text-center liquid-glass-modal-text-muted">
                        {tr('messages.noWaitersAvailable', 'No active staff available.')}
                      </div>
                    </GlassReveal>
                  ) : (
                    <GlassReveal key="staff-options" className="grid gap-2">
                      {waiterOptions.map(waiter => (
                        <button
                          key={waiter.id}
                          type="button"
                          onClick={() => setSelectedWaiterId(waiter.id)}
                          className={`flex min-h-11 items-center justify-between gap-3 rounded-[20px] border px-3 py-3 text-left transition-colors ${
                            selectedWaiterId === waiter.id
                              ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg) active:translate-y-px active:shadow-(--pos-s-depth-press)'
                              : 'pos-glass-tap-card'
                          }`}
                        >
                          <span className="min-w-0">
                            <span className={`block truncate font-semibold ${selectedWaiterId === waiter.id ? 'text-(--pos-s-sel-fg)' : 'liquid-glass-modal-text'}`}>{waiter.name}</span>
                            <span className={`block truncate text-xs ${selectedWaiterId === waiter.id ? 'text-(--pos-s-sel-fg)' : 'liquid-glass-modal-text-muted'}`}>
                              {translateRoleName(t, waiter.role || '', staffMemberFallbackLabel)}
                            </span>
                          </span>
                          {selectedWaiterId === waiter.id ? <Check className="h-4 w-4 text-(--pos-s-sel-fg)" /> : null}
                        </button>
                      ))}
                    </GlassReveal>
                  )}
                </AnimatePresence>
              </div>

            </SecondarySheet>
          ) : null}

          {secondaryModal === 'cancel-order' && cancelPlan ? (
            <OrderCancellationModal
              key={cancelPlan.requestId}
              recovery={cancelPlan.pending ? { reason: cancelPlan.reason!, returnChannel: cancelPlan.returnChannel } : undefined}
              isOpen orderCount={1}
              manualReturn={cancelPlan.requiresReturn ? { amountCents: cancelPlan.amountCents, currency: cancelPlan.currency } : undefined}
              savedAttempt={cancelPlan.pending ? { refused: Boolean(cancelPlan.refused), onRelease: releaseSavedCancelAttempt } : undefined}
              onConfirmCancel={cancelOrderFromCheck}
              onClose={closeSecondaryModal}
            />
          ) : null}

          {!finishOnly && secondaryModal === 'covers' ? (
            <SecondarySheet
              title={tr('labels.covers', 'Covers')}
              subtitle={tr('labels.tableNumber', 'Table {{number}}', { number: formatTableDisplayNumber(table.tableNumber) })}
              icon={<Users className="h-5 w-5" />}
              onClose={closeSecondaryModal}
              closeLabel={tr('actions.close', 'Close')}
              footer={
                <ActionButton onClick={saveGuestCount} disabled={isSaving || isSavedSession} tone="card" className="w-full">
                  <Check className="h-4 w-4" />
                  {tr('actions.saveCovers', 'Save Covers')}
                </ActionButton>
              }
            >
              <div className="pos-glass-form-card grid grid-cols-[64px_1fr_64px] gap-3">
                <button type="button" className="pos-glass-field flex min-h-11 items-center justify-center" onClick={() => setGuestCount(count => Math.max(1, count - 1))}>
                  <Minus className="h-5 w-5" />
                </button>
                <input
                  value={guestCount}
                  onChange={(event) => setGuestCount(normalizeGuestCount(event.target.value))}
                  className={`${glassInputClass} text-center text-xl font-semibold`}
                />
                <button type="button" className="pos-glass-field flex min-h-11 items-center justify-center" onClick={() => setGuestCount(count => Math.min(99, count + 1))}>
                  <Plus className="h-5 w-5" />
                </button>
              </div>

            </SecondarySheet>
          ) : null}
        </AnimatePresence>
      </motion.div>
    </motion.div>
  );

  return (
    <>
      {ReactDOM.createPortal(modalContent, document.body)}
      {cancelApprovalModal}
    </>
  );
};

export default TableCheckManagerModal;
