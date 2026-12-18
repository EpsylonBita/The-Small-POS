import type { RecoveryActionLogEntry } from '../../../lib';

/**
 * How the Health window's history («Τι δοκιμάστηκε») reads one row of the
 * till's audit log (`recovery_action_log`).
 *
 * The log holds two different things: attempts to repair a problem, which
 * carry one of the four shipped outcomes, and plain records of something a
 * person or the till did (a payment's method changed, a platform order's cash
 * booked to its driver). A record is not a repair, so it never reads «not
 * confirmed»; it reads «recorded», and only for the kinds listed below whose
 * row is written in the same transaction as the action itself.
 */
export const HISTORY_STATES = ['resolved', 'recorded', 'pending', 'failed', 'unknown'] as const;
export type HistoryState = (typeof HISTORY_STATES)[number];

interface HistoryKind {
  /** Sentences live under `tillHealth.history.kinds.<key>.<state>`. */
  key: string;
  /** The till writes it by itself: nobody pressed anything for it. */
  automatic: boolean;
  /** A record written with the action it records; see the note above. */
  record: boolean;
  /** Meaning of success for a native writer that has no typed outcome field. */
  successfulOutcome?: 'pending' | 'resolved';
  /** States with a plain sentence; any other state falls back to the generic line. */
  states: readonly HistoryState[];
  /** States whose sentence counts orders (`_one` / `_other`), so repeats fold into one row. */
  counted: readonly HistoryState[];
}

const recordedAction = (key: string, automatic = false): HistoryKind => ({
  key, automatic, record: true, states: ['recorded'], counted: [],
});

const recoveryAction = (
  key: string, automatic = false, successfulOutcome?: HistoryKind['successfulOutcome'],
): HistoryKind => ({
  key, automatic, record: false, successfulOutcome,
  states: ['resolved', 'pending', 'failed', 'unknown'], counted: [],
});

/** Closed list, by `action_id`. Add a kind only with its sentences in all six locales. */
export const HISTORY_KINDS: Readonly<Record<string, HistoryKind>> = {
  // sync.rs: a platform order's print waited for its items; the till fetched them.
  hydrate_food_print_items: {
    key: 'orderItems', automatic: true, record: false,
    states: ['resolved', 'pending', 'failed', 'unknown'], counted: ['resolved'],
  },
  // platform_cash_assignment.rs: written inside the driver assignment's transaction.
  platform_cash_at_assignment: {
    key: 'platformCash', automatic: true, record: true,
    states: ['recorded'], counted: ['recorded'],
  },
  // platform_cash_assignment.rs: the tender a kiosk customer chose, written the same way.
  kiosk_tender_at_assignment: {
    key: 'kioskPayment', automatic: true, record: true,
    states: ['recorded'], counted: ['recorded'],
  },
  // payments.rs: written in the transaction that changes the method.
  manual_payment_method_correction: {
    key: 'paymentMethod', automatic: false, record: true,
    states: ['recorded'], counted: [],
  },
  // order_state.rs: the server refused a stale status of an order it already
  // holds completed and paid; the till adopted that final state by itself.
  auto_server_final: {
    key: 'orderFinalState', automatic: true, record: false,
    states: ['resolved'], counted: ['resolved'],
  },
  manager_approval: {
    key: 'managerApproval', automatic: false, record: true,
    states: ['recorded'], counted: [],
  },
  'manager_approval:void_payments': {
    key: 'paymentApproval', automatic: false, record: true,
    states: ['recorded'], counted: [],
  },
  'manager_approval:void_orders': {
    key: 'orderCancellationApproval', automatic: false, record: true,
    states: ['recorded'], counted: [],
  },
  order_customer_header_edit: recordedAction('orderCustomerDetails'),
  order_header_edit: recordedAction('orderDetails'),
  // orders.rs writes this audit after cancellation has reported success.
  order_cancel_owing: recoveryAction('cancelOwingOrder', false, 'resolved'),
  order_driver_change: recordedAction('orderDriver'),
  manual_order_cancel_v1: recordedAction('manualOrderCancellation'),
  confirm_legacy_shift_currency_v1: recordedAction('shiftCurrency'),
  z_record_payment: recordedAction('recordMissingPayment'),
  twint_receipt_returned_outside_pos: recordedAction('twintReturn'),
  payment_not_saved_resolved: recordedAction('unsavedPaymentReturn'),
  payment_set_aside: recordedAction('paymentSetAside'),
  payment_set_aside_resolved: recordedAction('paymentSetAsideReturn'),
  table_cancel_release_v1: recordedAction('releaseTableCancellation'),
  satellite_handover_released: recordedAction('releaseCashHandover'),
  phone_shift_closed_without_handover: recoveryAction('closeWithoutHandover', false, 'resolved'),
  parity_set_aside: recordedAction('setAside'),
  parity_set_aside_undo: recordedAction('undoSetAside'),
  // Support's group transaction verifies the local change. A scheduled send still needs confirmation.
  'queue.set_aside.v2': recordedAction('setAside'),
  'queue.return_to_queue.v2': recordedAction('undoSetAside'),
  'queue.retry_row.v2': {
    key: 'scheduleSupportRetry', automatic: false, record: false, successfulOutcome: 'pending',
    states: ['pending'], counted: [],
  },
  auto_retry: recoveryAction('defaultAddress', true),
  gift_closing_retry_v1: {
    key: 'retryGiftCardClose', automatic: false, record: false, states: ['pending'], counted: [],
  },
  print_orphan_attempt_closed: {
    key: 'closeOldPrintAttempt', automatic: true, record: false, states: ['resolved'], counted: [],
  },
  nativeCustomerAddressDefaultRetry: recoveryAction('defaultAddress'),
  resendOrderCustomerCorrection: recoveryAction('resendCustomerDetails'),
  keepServerOrderCustomerDetails: recoveryAction('keepCustomerDetails'),
  restoreLastKnownPrinterBrand: recoveryAction('printerBrand'),
  syncNow: recoveryAction('sendChanges'),
  runParitySyncNow: recoveryAction('sendChanges'),
  retryParityItem: recoveryAction('retrySending'),
  repairPaymentTotalConflict: recoveryAction('paymentTotal'),
  repairInvalidDriverOrderUpdate: recoveryAction('driverUpdate'),
  repairOrderUpdateReplayBlockers: recoveryAction('sendOrderChanges'),
  repairPlatformSettlementMismatch: recoveryAction('platformTakings'),
  settlePlatformOrder: recoveryAction('platformTakings'),
  resolveDuplicateCustomerConflict: recoveryAction('duplicateCustomer'),
  clearAllLegacyFinancialOrphans: recoveryAction('oldPaymentEntries'),
  printerReprobe: recoveryAction('checkPrinter'),
  testPrint: recoveryAction('testPrint'),
};

/**
 * Other rows the till writes with nobody acting. They keep the label they
 * already have (or the generic line); only their actor reads «Αυτόματα».
 */
export const AUTOMATIC_ACTION_IDS: readonly string[] = [
  'bind_order_create_base',
];

export type HistoryActor =
  | { type: 'staff'; name: string }
  | { type: 'shift'; name: string }
  | { type: 'automatic' }
  | { type: 'support' }
  | { type: 'unknown' };

export interface HistoryRow {
  /** Stable across renders: the newest entry's id. */
  id: string;
  /** Newest first; more than one only for a folded group. */
  entries: RecoveryActionLogEntry[];
  actionId: string;
  kind: HistoryKind | null;
  state: HistoryState;
  actor: HistoryActor;
  /** Set when the kind has a plain sentence for this state. */
  sentenceKey: string | null;
  count: number;
}

function historyKind(actionId: string): HistoryKind | null {
  return Object.prototype.hasOwnProperty.call(HISTORY_KINDS, actionId)
    ? HISTORY_KINDS[actionId]
    : null;
}

export function historyState(entry: RecoveryActionLogEntry): HistoryState {
  if (entry.actionId === 'manager_approval' && entry.outcome === 'resolved') {
    return entry.success ? 'recorded' : 'unknown';
  }
  if (entry.outcome) return entry.outcome;
  const kind = historyKind(entry.actionId);
  if (entry.success && kind?.record) return 'recorded';
  return (entry.success && kind?.successfulOutcome) || 'unknown';
}

/**
 * A stored name wins. «Αυτόματα» needs both: no staff id on the row and a
 * kind the till writes by itself. Every other row reads «no staff name»,
 * which is all the till knows: either the row holds no staff id (the order
 * corrections store none), or it holds the id of the till's shared sign-in,
 * which has no name of its own (the payment-method change stores that one).
 * The label must not suggest that an unknown person acted.
 */
export function historyActor(entry: RecoveryActionLogEntry): HistoryActor {
  const name = entry.actor?.staffName?.trim();
  if (name && entry.actorSource !== 'shift') return { type: 'staff', name };
  const staffId = entry.actor?.staffId;
  if (staffId?.startsWith('support:') || entry.id.startsWith('support:')) return { type: 'support' };
  // Rows the order notice writes for its own automatic resend.
  const automaticResend = entry.actionId === 'resendOrderCustomerCorrection'
    && (entry.id.startsWith('automatic:') || entry.id.startsWith('automatic-order-header:'));
  const selfWritten = automaticResend || historyKind(entry.actionId)?.automatic || AUTOMATIC_ACTION_IDS.includes(entry.actionId);
  if (selfWritten && !staffId) return { type: 'automatic' };
  return name ? { type: 'shift', name } : { type: 'unknown' };
}

/** The local calendar day of a timestamp; the raw text when it cannot be read. */
function localDay(timestamp: string): string {
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) return timestamp;
  return `${date.getFullYear()}-${date.getMonth() + 1}-${date.getDate()}`;
}

/**
 * One row per entry, except that automatic rows of the same kind that
 * finished the same way on the same day fold into one counted row, placed
 * where their newest entry was. Only finished rows fold: every pending,
 * failed or unconfirmed row stays on its own line.
 */
export function buildHistoryRows(entries: readonly RecoveryActionLogEntry[]): HistoryRow[] {
  const rows: HistoryRow[] = [];
  const groups = new Map<string, HistoryRow>();
  for (const entry of entries) {
    const kind = entry.actionId === 'manager_approval'
      ? historyKind(`manager_approval:${entry.approval ?? entry.issueCode}`) ?? HISTORY_KINDS.manager_approval
      : historyKind(entry.actionId);
    const state = historyState(entry);
    const actor = historyActor(entry);
    const hasSentence = kind?.states.includes(state);
    const folds = Boolean(kind && actor.type === 'automatic'
      && (state === 'resolved' || state === 'recorded')
      && kind.counted.includes(state));
    const groupKey = folds ? `${entry.actionId}|${state}|${localDay(entry.timestamp)}` : null;
    const group = groupKey ? groups.get(groupKey) : undefined;
    if (group) {
      group.entries.push(entry);
      group.count += 1;
      continue;
    }
    const row: HistoryRow = {
      id: entry.id,
      entries: [entry],
      actionId: entry.actionId,
      kind,
      state,
      actor,
      sentenceKey: kind && hasSentence ? `tillHealth.history.kinds.${kind.key}.${state}` : null,
      count: 1,
    };
    rows.push(row);
    if (groupKey) groups.set(groupKey, row);
  }
  return rows;
}
