import type { TableStatus } from '../types/tables';
import { formatTableDisplayNumber } from './table-display';

type ServiceOrderType = 'pickup' | 'delivery' | 'dine-in';

interface TableLike {
  id?: string | null;
  status?: string | null;
  tableNumber?: number | string | null;
  current_order_id?: string | null;
  currentOrderId?: string | null;
  table_session_id?: string | null;
  tableSessionId?: string | null;
  occupiedSince?: string | null;
  occupied_since?: string | null;
  updatedAt?: string | null;
  updated_at?: string | null;
  unpaidBalance?: number | string | null;
  balance?: {
    order_total?: number | string | null;
    paid_total?: number | string | null;
    outstanding_balance?: number | string | null;
    payment_status?: string | null;
    /** Hotel simulation #49: the active order's own status, from the server. */
    order_status?: string | null;
  } | null;
}

type OrderLike = Record<string, unknown> & {
  id?: string | null;
  order_number?: string | null;
  orderNumber?: string | null;
  supabase_id?: string | null;
  supabaseId?: string | null;
  client_request_id?: string | null;
  clientRequestId?: string | null;
  client_order_id?: string | null;
  clientOrderId?: string | null;
  order_type?: string | null;
  orderType?: string | null;
  table_id?: string | null;
  tableId?: string | null;
  table_session_id?: string | null;
  tableSessionId?: string | null;
  table_number?: string | number | null;
  tableNumber?: string | number | null;
  status?: string | null;
  guest_count?: number | string | null;
  guestCount?: number | string | null;
  customer_name?: string | null;
  customerName?: string | null;
  notes?: string | null;
};

export interface TableSessionOpenPayload {
  [key: string]: unknown;
  action: 'open' | 'reopen';
  created_at?: string;
  table_id: string | null;
  table_number: string | number | null;
  active_order_id: string | null;
  active_order_client_id: string | null;
  client_order_id: string | null;
  client_request_id: string | null;
  guest_count: number;
  customer_name: string;
  client_event_id: string;
}

const UUID_V4_OR_COMPAT_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;

export function normalizeGuestCount(value: unknown, fallback = 1): number {
  const numeric = Number(value);
  if (!Number.isFinite(numeric)) {
    return fallback;
  }
  return Math.max(1, Math.min(99, Math.trunc(numeric)));
}

function hasValue(value: unknown): boolean {
  return value !== null && value !== undefined && String(value).trim().length > 0;
}

function normalizeTextReference(value: unknown): string | null {
  if (value === null || value === undefined) {
    return null;
  }
  const trimmed = String(value).trim();
  return trimmed.length > 0 ? trimmed : null;
}

export function isUuidLike(value: unknown): value is string {
  const normalized = normalizeTextReference(value);
  return Boolean(normalized && UUID_V4_OR_COMPAT_RE.test(normalized));
}

function firstTextReference(...values: unknown[]): string | null {
  for (const value of values) {
    const normalized = normalizeTextReference(value);
    if (normalized) {
      return normalized;
    }
  }
  return null;
}

const TABLE_DISPLAY_STATUSES = [
  'available',
  'occupied',
  'reserved',
  'cleaning',
  'maintenance',
  'unavailable',
] as const satisfies readonly TableStatus[];

function normalizeTableStatus(value: unknown): TableStatus {
  const status = String(value ?? '').trim().toLowerCase();
  return TABLE_DISPLAY_STATUSES.includes(status as TableStatus)
    ? (status as TableStatus)
    : 'available';
}

function normalizeOrderType(value: unknown): string {
  return String(value || '').trim().toLowerCase();
}

function readMoney(value: unknown): number {
  const amount = Number(value);
  return Number.isFinite(amount) ? amount : 0;
}

function isCompletedPaymentStatus(value: unknown): boolean {
  const status = String(value ?? '').trim().toLowerCase();
  return status === 'paid' || status === 'completed' || status === 'settled' || status === 'closed';
}

function tablePaymentLooksSettled(table: TableLike): boolean {
  const record = table as Record<string, unknown>;
  const paymentStatus =
    table.balance?.payment_status ??
    record.paymentStatus ??
    record.payment_status;
  if (isCompletedPaymentStatus(paymentStatus)) {
    return true;
  }

  const orderTotal = readMoney(table.balance?.order_total);
  const paidTotal = readMoney(table.balance?.paid_total);
  const outstandingBalance = readMoney(table.unpaidBalance ?? table.balance?.outstanding_balance);
  return orderTotal > 0 && outstandingBalance <= 0.005 && paidTotal + 0.005 >= orderTotal;
}

const TABLE_LABEL_PATTERN = /(?:table|τραπέζι)\s*#?\s*T?(\d+)/i;

function isDineInOrderType(orderType: string): boolean {
  return orderType === 'dine-in' || orderType === 'dine_in' || orderType === 'table';
}

// A table named inside a table's own label: "Τραπέζι T1", "Table T05". Only ever
// applied to a table record or to an order's structured table_number — never to
// a customer name or an order note.
function readTableLabel(value: unknown): string | null {
  const raw = String(value ?? '').trim();
  return raw.match(TABLE_LABEL_PATTERN)?.[1] ?? null;
}

export function normalizeTableNumberForMatch(value: unknown): string | null {
  const raw = String(value ?? '').trim();
  if (!raw) {
    return null;
  }

  const direct = raw.match(/^#?\s*T?(\d+)$/i);
  if (direct?.[1]) {
    return direct[1];
  }

  return readTableLabel(raw);
}

/**
 * The table a table-service order sits at, read ONLY from the order's structured
 * table fields.
 *
 * A customer name or an order note never names a table here. Staff type real
 * text into those fields — a call number, a phone, a surname, "τραπέζι 5,
 * δίπλα στο παράθυρο" as a delivery instruction — and reading a table out of
 * it took orders out of every order lane and attached them to a table they had
 * nothing to do with (#00044, a paid delivery for a customer named "12").
 */
export function getTableNumberForTableServiceOrder(order: OrderLike | null | undefined): string | null {
  if (!order) {
    return null;
  }

  return (
    normalizeTableNumberForMatch(order.table_number) ||
    normalizeTableNumberForMatch(order.tableNumber)
  );
}

/**
 * Classification only: is this order a table check?
 *
 * True for the dine-in order types and for an order carrying a structured link
 * to a table (table id, table session, table number). Nothing else — a customer
 * name or a note is text staff typed, not a table.
 *
 * Classification does not decide where the order is shown. That is
 * `isHandledByTablesWorkspace`, which also needs the tables module.
 */
export function isTableServiceOrder(order: OrderLike | null | undefined): boolean {
  if (!order) {
    return false;
  }

  const orderType = normalizeOrderType(order.order_type ?? order.orderType);
  if (isDineInOrderType(orderType)) {
    return true;
  }

  return (
    hasValue(order.table_id) ||
    hasValue(order.tableId) ||
    hasValue(order.table_session_id) ||
    hasValue(order.tableSessionId) ||
    hasValue(order.table_number) ||
    hasValue(order.tableNumber)
  );
}

/**
 * Staff-facing display number for a table-service order's pseudo-customer.
 *
 * Dine-in/table orders use the table as their "customer". Return the shared table
 * display number (e.g. "B01" -> "#TB01", "P01" -> "#TP01", "T06" -> "#T06") so
 * callers render it through the orderFlow.tableCustomer translation
 * ("Table {{table}}" / "Τραπέζι {{table}}"), matching the table grid,
 * TableActionModal, ReservationForm and floor plan. Returns null for non-table
 * orders (pickup/delivery/normal) so their real customer name is preserved.
 *
 * Display only — never changes stored data or backend matching. Uses the raw
 * table_number for formatting (normalizeTableNumberForMatch only handles numeric
 * tables, so it would drop the letter in alphanumeric tables like "B01").
 */
export function resolveTableServiceCustomerNumber(order: OrderLike | null | undefined): string | null {
  if (!isTableServiceOrder(order)) {
    return null;
  }

  // Prefer the raw table_number (preserves the letter in alphanumeric tables).
  const rawTableNumber = String(order?.table_number ?? order?.tableNumber ?? '').trim();
  if (rawTableNumber) {
    return formatTableDisplayNumber(rawTableNumber);
  }

  // Numeric tables can still be recovered from the match-normalizer.
  const numericTable = getTableNumberForTableServiceOrder(order);
  if (numericTable) {
    return formatTableDisplayNumber(numericTable);
  }

  // No structured table on the order: show the order's own customer text as it
  // was typed. A table is never read out of that text — not even for display.
  return null;
}

export interface OrderLaneVisibilityOptions {
  /**
   * Whether the tables module is available to this organization/terminal right
   * now. Read from the module context (`useAcquiredModules().hasTablesModule`),
   * never re-derived here.
   *
   * False while modules are still loading or a refresh failed. That is the safe
   * direction: an order can only become visible, never disappear, because module
   * data was momentarily missing.
   */
  tablesModuleAvailable: boolean;
}

/**
 * Display filter: does the Tables workspace own this order instead of the order
 * lanes?
 *
 * Only true when the order is a table check AND the tables module is available,
 * because only then does a Tables tab exist to show it on. A store without the
 * module has no such tab, so hiding a table check there loses the order
 * completely — that is what kept two paid dine-in orders pending at a creperie
 * that never bought the module.
 *
 * This is visibility only. It never grants access to any table feature; those
 * stay gated by the module on their own.
 */
export function isHandledByTablesWorkspace(
  order: OrderLike,
  options: OrderLaneVisibilityOptions,
): boolean {
  // Hotel simulation #42 (28/11/2026): a dine-in order with no table (a room-service order from
  // the till's «Room order», dine-in for its prices) has no tile on the Tables tab, so leaving it
  // to that tab lost it from every lane: it could never be delivered and stayed pending.
  return options.tablesModuleAvailable && isTableServiceOrder(order) && hasTableReference(order);
}

function hasTableReference(order: OrderLike): boolean {
  return (
    hasValue(order.table_id) ||
    hasValue(order.tableId) ||
    hasValue(order.table_session_id) ||
    hasValue(order.tableSessionId) ||
    hasValue(order.table_number) ||
    hasValue(order.tableNumber)
  );
}

export function shouldShowInStandardOrderLane(
  order: OrderLike,
  options: OrderLaneVisibilityOptions,
): boolean {
  if (isHandledByTablesWorkspace(order, options)) {
    return false;
  }

  const status = String(order.status || '').toLowerCase();
  return ['pending', 'confirmed', 'preparing', 'ready'].includes(status);
}

/**
 * Completion history includes every fulfillment type, including settled table
 * checks. Module availability only separates live checks into the Tables tab.
 */
export function shouldShowInCompletedOrderLane(
  order: OrderLike,
): boolean {
  const status = String(order.status || '').toLowerCase();
  return status === 'delivered' || status === 'completed';
}

export function isUnsettledOrderPaymentStatus(order: OrderLike): boolean {
  const paymentStatus = String(order.payment_status ?? order.paymentStatus ?? '').trim().toLowerCase();
  return !['paid', 'completed', 'refunded'].includes(paymentStatus);
}

function normalizeComparableId(value: unknown): string | null {
  const raw = String(value ?? '').trim();
  return raw.length > 0 ? raw : null;
}

function orderMatchesId(order: OrderLike, targetId: string | null): boolean {
  if (!targetId) {
    return false;
  }

  return [
    order.id,
    order.supabase_id,
    order.supabaseId,
    order.order_number,
    order.orderNumber,
    order.client_request_id,
    order.clientRequestId,
    order.client_order_id,
    order.clientOrderId,
  ].some((value) => normalizeComparableId(value) === targetId);
}

function findTableOrderForTableCandidate<T extends OrderLike>(
  orders: T[],
  table: TableLike | null | undefined,
  options: { requireUnsettledPayment: boolean },
): T | null {
  if (!table || !Array.isArray(orders) || orders.length === 0) {
    return null;
  }

  const currentOrderId = normalizeComparableId(table.currentOrderId);
  const tableSessionId = normalizeComparableId(table.tableSessionId ?? table.table_session_id);
  const tableId = normalizeComparableId(table.id);
  const tableNumber =
    normalizeTableNumberForMatch(table.tableNumber) ||
    normalizeTableNumberForMatch((table as Record<string, unknown>).number);
  const activeStatuses = new Set(['pending', 'confirmed', 'preparing', 'ready']);

  let best: { order: T; score: number; createdAt: number } | null = null;

  for (const order of orders) {
    const status = String(order.status || '').trim().toLowerCase();
    if (status && !activeStatuses.has(status)) {
      continue;
    }

    if (options.requireUnsettledPayment && !isUnsettledOrderPaymentStatus(order)) {
      continue;
    }

    if (!isTableServiceOrder(order)) {
      continue;
    }

    let score = 0;
    if (orderMatchesId(order, currentOrderId)) {
      score = 100;
    } else if (
      tableSessionId &&
      normalizeComparableId(order.tableSessionId ?? order.table_session_id) === tableSessionId
    ) {
      score = 90;
    } else if (
      tableId &&
      normalizeComparableId(order.tableId ?? order.table_id) === tableId
    ) {
      score = 80;
    } else if (
      tableNumber &&
      getTableNumberForTableServiceOrder(order) === tableNumber
    ) {
      score = 70;
    }

    if (score === 0) {
      continue;
    }

    const createdAt = new Date(
      String(order.created_at ?? order.createdAt ?? 0),
    ).getTime();

    if (!best || score > best.score || (score === best.score && createdAt > best.createdAt)) {
      best = {
        order,
        score,
        createdAt: Number.isFinite(createdAt) ? createdAt : 0,
      };
    }
  }

  return best?.order || null;
}

export function findTableOrderForTable<T extends OrderLike>(
  orders: T[],
  table: TableLike | null | undefined,
): T | null {
  return findTableOrderForTableCandidate(orders, table, { requireUnsettledPayment: false });
}

export function findOpenTableOrderForTable<T extends OrderLike>(
  orders: T[],
  table: TableLike | null | undefined,
): T | null {
  return findTableOrderForTableCandidate(orders, table, { requireUnsettledPayment: true });
}

export function tableHasOpenCheckReference(table: TableLike | null | undefined): boolean {
  if (!table) {
    return false;
  }

  if (tablePaymentLooksSettled(table)) {
    return false;
  }

  const orderTotal = readMoney(table.balance?.order_total);
  const outstandingBalance = readMoney(table.unpaidBalance ?? table.balance?.outstanding_balance);

  return (
    hasValue(table.currentOrderId) ||
    hasValue(table.current_order_id) ||
    hasValue(table.tableSessionId) ||
    hasValue(table.table_session_id) ||
    orderTotal > 0 ||
    outstandingBalance > 0
  );
}

/**
 * Hotel simulation #49 (28/11/2026): a table order charged to a guest's room is paid when it is
 * placed. Its open session still holds the order (the food is still to come), but «paid» read as
 * «free»: the Main showed the table available and the order nowhere. While the server says the
 * table's session order is not final, the table stays occupied (the phone already shows it so).
 */
function tableOrderStillOpen(table: TableLike | null | undefined): boolean {
  if (!table) return false;
  const record = table as Record<string, unknown>;
  const orderStatus = String(table.balance?.order_status ?? (record.balance as Record<string, unknown> | null | undefined)?.order_status ?? '').trim().toLowerCase();
  const hasSession = hasValue(table.tableSessionId) || hasValue(table.table_session_id);
  return hasSession && ['pending', 'confirmed', 'preparing', 'ready'].includes(orderStatus);
}

/** An open check, or (hotel simulation #49) a paid order still to be served: the table is in use. */
export function tableHoldsOpenWork(table: TableLike | null | undefined): boolean {
  return tableHasOpenCheckReference(table) || tableOrderStillOpen(table);
}

export function resolveTableDisplayStatus(table: TableLike | null | undefined): TableStatus {
  const status = normalizeTableStatus(table?.status);

  if (status === 'occupied' && !tableHasOpenCheckReference(table) && !tableOrderStillOpen(table)) {
    return 'available';
  }

  return status;
}

export function shouldApplyOptimisticTableOverride(
  table: TableLike | null | undefined,
  override: Partial<TableLike> | null | undefined,
  nowMs = Date.now(),
): boolean {
  if (!table || !override) {
    return false;
  }

  const overrideStatus = normalizeTableStatus(override.status);
  if (overrideStatus === 'occupied') {
    const serverStatus = normalizeTableStatus(table.status);
    if (serverStatus !== 'occupied') {
      return false;
    }
    if (tablePaymentLooksSettled(table)) {
      return false;
    }
  }

  // A check-read hint bridges a stale floor projection; it must never pin that
  // old amount over subsequent canonical edits or a new check on the same table.
  if ((override as { __forceBalanceOverride?: boolean }).__forceBalanceOverride === true) {
    const hintedAt = Date.parse(String(override.updatedAt || override.updated_at || ''));
    if (!Number.isFinite(hintedAt) || nowMs - hintedAt > 30_000) return false;
    const currentSession = normalizeComparableId(table.tableSessionId ?? table.table_session_id);
    const hintedSession = normalizeComparableId(override.tableSessionId ?? override.table_session_id);
    const currentOrder = normalizeComparableId(table.currentOrderId ?? table.current_order_id);
    const hintedOrder = normalizeComparableId(override.currentOrderId ?? override.current_order_id);
    if (currentSession && hintedSession && currentSession !== hintedSession) return false;
    if (currentOrder && hintedOrder && currentOrder !== hintedOrder) return false;
    const canonicalAt = Date.parse(String(table.updatedAt || table.updated_at || ''));
    if (Number.isFinite(canonicalAt) && canonicalAt >= hintedAt) return false;
    if (table.balance && override.balance
      && ['order_total', 'paid_total', 'outstanding_balance'].every(key =>
        Number(table.balance?.[key as keyof NonNullable<TableLike['balance']>])
          === Number(override.balance?.[key as keyof NonNullable<TableLike['balance']>]))) return false;
  }

  // A release override (table cleared after a final payment, or a stale reserved
  // table released by staff) keeps the table shown as released while a stale
  // read-after-write refetch still reports an active pre-release status. The prior
  // status may be 'occupied' (settlement) OR 'reserved' (stale reservation), so
  // keep the override until the server reflects a released/terminal status, then
  // drop it (the next clean refetch shows available/cleaning on its own).
  if ((override as { __released?: boolean }).__released === true) {
    const serverStatus = normalizeTableStatus(table.status);
    if (serverStatus !== 'occupied' && serverStatus !== 'reserved') return false;
    const released = override as { __releasedAt?: number; __releasedSessionId?: string | null; __releasedOrderId?: string | null };
    if (!Number.isFinite(released.__releasedAt) || nowMs - Number(released.__releasedAt) > 30_000) return false;
    const currentSession = String(table.tableSessionId || table.table_session_id || '');
    const currentOrder = String(table.currentOrderId || table.current_order_id || '');
    if (currentSession && released.__releasedSessionId && currentSession !== released.__releasedSessionId) return false;
    if (currentOrder && released.__releasedOrderId && currentOrder !== released.__releasedOrderId) return false;
    if (serverStatus === 'occupied' && (currentSession || currentOrder) && !released.__releasedSessionId && !released.__releasedOrderId) return false;
    const occupiedAt = Date.parse(String(table.occupiedSince || table.occupied_since || ''));
    return !Number.isFinite(occupiedAt) || occupiedAt <= Number(released.__releasedAt);
  }

  return true;
}

export function shouldBypassPaymentForTableOrder(input: {
  orderType?: string | null;
  tableNumber?: string | number | null;
  editMode?: boolean;
  ghostMode?: boolean;
  hasRoomCharge?: boolean;
}): boolean {
  if (input.editMode || input.ghostMode) {
    return false;
  }

  // Round 236: room-charge orders intentionally reuse orderType='dine-in' for table/dine-in
  // pricing, but they must still open PaymentModal so the room_charge tender can be selected and
  // charged to the room folio. Never apply the table-payment bypass in that case.
  if (input.hasRoomCharge) {
    return false;
  }

  return input.orderType === 'dine-in' || Boolean(String(input.tableNumber || '').trim());
}

export function buildTableOrderCreateFields(input: {
  serviceOrderType?: ServiceOrderType | string | null;
  pricingOrderType?: ServiceOrderType | string | null;
  table?: TableLike | null;
  tableNumber?: string | number | null;
  tableSessionId?: string | null;
  guestCount?: unknown;
}) {
  const serviceOrderType = input.serviceOrderType || input.pricingOrderType || 'pickup';
  if (serviceOrderType !== 'dine-in') {
    return {
      order_type: input.pricingOrderType || serviceOrderType,
    };
  }

  const tableNumber = input.table?.tableNumber ?? input.tableNumber ?? null;

  return {
    order_type: 'dine-in',
    table_number: tableNumber !== null && tableNumber !== undefined ? String(tableNumber) : null,
    table_id: input.table?.id ?? null,
    table_session_id: input.tableSessionId ?? input.table?.tableSessionId ?? input.table?.table_session_id ?? null,
    guest_count: normalizeGuestCount(input.guestCount),
    payment_method: null,
    payment_status: 'pending',
  };
}

export function buildTableSessionOpenPayload(input: {
  table: TableLike;
  orderId: unknown;
  orderResult?: Record<string, unknown> | null;
  orderData?: OrderLike | null;
  guestCount?: unknown;
  customerName?: string | null;
}): TableSessionOpenPayload {
  const orderId = normalizeTextReference(input.orderId);
  const orderResult = input.orderResult || {};
  const orderData = input.orderData || {};
  const clientOrderId = firstTextReference(
    orderResult.clientOrderId,
    orderResult.client_order_id,
    orderResult.clientRequestId,
    orderResult.client_request_id,
    orderData.clientOrderId,
    orderData.client_order_id,
    orderData.clientRequestId,
    orderData.client_request_id,
    orderId,
  );
  const remoteOrderId = firstTextReference(
    orderResult.id,
    orderResult.order_id,
    orderResult.orderId,
    orderData.supabase_id,
    orderData.supabaseId,
  );
  const activeOrderReference = remoteOrderId || orderId;
  const activeOrderId = isUuidLike(activeOrderReference) ? activeOrderReference : null;
  const eventReference = clientOrderId || orderId || firstTextReference(input.table.id, input.table.tableNumber) || 'open';

  const saved = firstTextReference(orderData.created_at, orderData.createdAt, orderResult.created_at, orderResult.createdAt);
  const opened = saved ? new Date(saved.replace(/^(\d{4}-\d{2}-\d{2}) (\d{2}:\d{2}:\d{2}(?:\.\d+)?)$/, '$1T$2Z')) : new Date();
  return {
    action: 'open',
    ...(Number.isFinite(opened.getTime()) ? { created_at: opened.toISOString() } : {}),
    table_id: input.table.id ?? null,
    table_number: input.table.tableNumber ?? null,
    active_order_id: activeOrderId,
    active_order_client_id: clientOrderId,
    client_order_id: clientOrderId,
    client_request_id: clientOrderId,
    guest_count: normalizeGuestCount(input.guestCount),
    customer_name:
      firstTextReference(input.customerName) ||
      `Table ${firstTextReference(input.table.tableNumber) || ''}`.trim(),
    client_event_id: `pos-tauri-table-session-${eventReference}`,
  };
}

export function buildOptimisticOccupiedTable<T extends object>(
  table: T,
  input: {
    orderId?: string | null;
    tableSessionId?: string | null;
    guestCount?: unknown;
    occupiedSince?: string | null;
    orderTotal?: unknown;
    paidTotal?: unknown;
    tipTotal?: unknown;
  },
): T & {
  status: 'occupied';
  currentOrderId?: string;
  tableSessionId: string | null;
  guestCount: number;
  occupiedSince?: string;
  unpaidBalance?: number;
  balance?: {
    order_total: number;
    paid_total: number;
    tip_total: number;
    outstanding_balance: number;
    payment_status: string;
  };
} {
  const orderTotal = Math.max(0, readMoney(input.orderTotal));
  const paidTotal = Math.max(0, readMoney(input.paidTotal));
  const tipTotal = Math.max(0, readMoney(input.tipTotal));
  const outstandingBalance = Number(Math.max(0, orderTotal - paidTotal).toFixed(2));
  const balance = orderTotal > 0
    ? {
        unpaidBalance: outstandingBalance,
        balance: {
          order_total: orderTotal,
          paid_total: paidTotal,
          tip_total: tipTotal,
          outstanding_balance: outstandingBalance,
          payment_status: outstandingBalance <= 0.005 ? 'paid' : paidTotal > 0 ? 'partially_paid' : 'pending',
        },
      }
    : {};

  return {
    ...table,
    status: 'occupied',
    ...(input.orderId ? { currentOrderId: input.orderId } : {}),
    tableSessionId: input.tableSessionId || null,
    guestCount: normalizeGuestCount(input.guestCount),
    ...(input.occupiedSince ? { occupiedSince: input.occupiedSince } : {}),
    ...balance,
  };
}

export function buildReleasedTableAfterSettlement<T extends object>(
  table: T,
  releaseStatus: Extract<TableStatus, 'available' | 'cleaning'> = 'available',
): T & {
  status: Extract<TableStatus, 'available' | 'cleaning'>;
  currentOrderId?: undefined;
  tableSessionId: null;
  guestCount: null;
  occupiedSince?: undefined;
  unpaidBalance: 0;
  balance: null;
} {
  return {
    ...table,
    status: releaseStatus,
    currentOrderId: undefined,
    tableSessionId: null,
    guestCount: null,
    occupiedSince: undefined,
    unpaidBalance: 0,
    balance: null,
  };
}

export function buildOrderServiceTableMetadata(orderData: OrderLike): {
  tableNumber?: string;
  table_number?: string;
  tableId?: string;
  table_id?: string;
  tableSessionId?: string;
  table_session_id?: string;
  guestCount?: number;
  guest_count?: number;
} {
  const tableNumber = orderData.tableNumber ?? orderData.table_number;
  const tableId = orderData.tableId ?? orderData.table_id;
  const tableSessionId = orderData.tableSessionId ?? orderData.table_session_id;
  const rawGuestCount = orderData.guestCount ?? orderData.guest_count;
  const tableService = isTableServiceOrder(orderData);

  if (!tableService && !hasValue(tableNumber) && !hasValue(tableId) && !hasValue(tableSessionId)) {
    return {};
  }

  const metadata: {
    tableNumber?: string;
    table_number?: string;
    tableId?: string;
    table_id?: string;
    tableSessionId?: string;
    table_session_id?: string;
    guestCount?: number;
    guest_count?: number;
  } = {};

  if (hasValue(tableNumber)) {
    const normalizedTableNumber = String(tableNumber).trim();
    metadata.tableNumber = normalizedTableNumber;
    metadata.table_number = normalizedTableNumber;
  }

  if (hasValue(tableId)) {
    const normalizedTableId = String(tableId).trim();
    metadata.tableId = normalizedTableId;
    metadata.table_id = normalizedTableId;
  }

  if (hasValue(tableSessionId)) {
    const normalizedSessionId = String(tableSessionId).trim();
    metadata.tableSessionId = normalizedSessionId;
    metadata.table_session_id = normalizedSessionId;
  }

  if (rawGuestCount !== null && rawGuestCount !== undefined && rawGuestCount !== '') {
    const normalizedCovers = normalizeGuestCount(rawGuestCount);
    metadata.guestCount = normalizedCovers;
    metadata.guest_count = normalizedCovers;
  } else if (tableService) {
    metadata.guestCount = 1;
    metadata.guest_count = 1;
  }

  return metadata;
}

export function buildTableSessionPaymentPayload(input: {
  orderId: string;
  tableSessionId: string;
  amount: unknown;
  method: 'cash' | 'card' | 'online' | 'digital_wallet' | 'split' | 'gift_card' | 'other';
  tipAmount?: unknown;
  seatNumber?: unknown;
  idempotencyKey?: string | null;
  items?: Array<Record<string, unknown>>;
}) {
  const amount = Math.max(0, Number(input.amount || 0));
  const tipAmount = Math.max(0, Number(input.tipAmount || 0));
  const amountCents = Math.round(amount * 100);
  const tipAmountCents = Math.round(tipAmount * 100);
  const seatNumber = input.seatNumber === null || input.seatNumber === undefined || input.seatNumber === ''
    ? null
    : normalizeGuestCount(input.seatNumber);

  return {
    order_id: input.orderId,
    table_session_id: input.tableSessionId,
    amount,
    amount_cents: amountCents,
    payment_method: input.method,
    tip_amount: tipAmount,
    tip_amount_cents: tipAmountCents,
    seat_number: seatNumber,
    idempotency_key: input.idempotencyKey || undefined,
    ...(input.items
      ? {
          items: input.items.map(item => {
            if (typeof item.item_amount_cents === 'number') {
              return item;
            }
            const itemAmount = Number(item.itemAmount ?? item.item_amount ?? item.amount ?? 0);
            return {
              ...item,
              item_amount_cents: Math.round(Math.max(0, itemAmount) * 100),
            };
          }),
        }
      : {}),
  };
}
