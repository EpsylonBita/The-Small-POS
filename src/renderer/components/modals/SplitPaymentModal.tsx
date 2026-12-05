import { useSupportPaymentCritical } from '../../hooks/useSupportPaymentCritical';
import { getStoreCurrency } from '../../utils/store-currency';
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { roundMoney } from '@shared/utils/money';
import { useTranslation } from 'react-i18next';
import { motion, AnimatePresence, useReducedMotion, useIsPresent } from 'framer-motion';
import { BadgePercent, Check, ChevronDown, CreditCard, Loader2, Plus, ShoppingCart, Split, Trash2, Users } from 'lucide-react';
import toast from 'react-hot-toast';
import { paymentRefusalMessage } from '../../utils/paymentRefusalMessage';

import { getBridge } from '../../../lib';
import type { PaymentSettlementSnapshot } from '../../../lib/ipc-adapter';
import { usePaymentPrintPrompt } from '../../hooks/usePaymentPrintPrompt';
import { CentsMoneyInput } from '../ui/CentsMoneyInput';
import { createInFlightGuard, settleDraftPortions, settleTerminalPortion, toTerminalCardPortion, type InFlightGuard, type SplitOrderFinancials, type TerminalSettlementResult } from '../../utils/splitPaymentSettlement';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import './split-payment-modal.css';
import { PlatformHeldPaymentNotice, usePlatformHeldNoticeForOrderId } from '../ui/PlatformHeldPaymentNotice';
import { formatCurrency } from '../../utils/format';
import { isPaymentSetAsideError, PAYMENT_SET_ASIDE_TOAST_MS, throwIfPaymentSetAside } from '../../utils/paymentSetAside';
import { isPaymentNotSavedError, PAYMENT_NOT_SAVED_TOAST_MS, pendingNotSavedMessage, throwIfPaymentNotSaved, useUnsavedChargedPayments } from '../../utils/unsavedPayments';
import { UnsavedChargedPaymentBanner } from '../ui/UnsavedChargedPaymentBanner';
import {
  admitManualCard,
  lookupCardTerminal,
  manualCardAdmissionMetadata,
  manualCardNoticeText,
  manualCardRecordRefusalText,
  terminalLookupNotice,
  type ManualCardAdmission,
  type ManualCardAdmissionMetadata,
} from '../../services/ManualCardAdmissionService';
import {
  claimOrdinaryCollectionOwner,
  classifyOrdinaryTerminalReply,
  classifyOrdinaryWrite,
  noteOrdinaryTerminalTransaction,
  noteOrdinaryBatchWrite,
  noteOrdinaryWriteFacts,
  ordinaryCollectionView,
  probeOrdinaryOwner,
  readOrdinaryWriteReply,
  releaseOrdinaryOwnerBeforeSend,
  retainedOrdinaryOwner,
  runOrdinaryCollection,
  type OrdinaryCollectionFacts,
  type OrdinaryCollectionOwner,
  type OrdinaryCollectionScope,
  type OrdinaryCollectionVerdict,
  type OrdinaryTerminalVerdict,
} from '../../hooks/useOrderStore';
import { CashHandIcon } from '../icons/PaymentMethodIcons';

const formatMoney = formatCurrency;

export interface CartItem { name: string; quantity: number; totalPrice: number; price?: number; itemIndex?: number; isSynthetic?: boolean; [key: string]: any }
type TabMode = 'by-amount' | 'by-items';
type ReceiptMode = 'combined' | 'individual';
// `unsaved`: a terminal portion charged on this till whose payment could not
// be saved yet (30/09/2026): never a chargeable draft again.
type PortionStatus = 'draft' | 'processing' | 'paid' | 'unsaved';
type PaymentOrigin = 'manual' | 'terminal';

export interface SplitPortion {
  id: string; label: string; method: 'cash' | 'card'; amount: number; grossAmount: number; discountAmount: number;
  items: CartItem[]; status: PortionStatus; cashReceived?: number; changeGiven?: number; paymentId?: string;
  transactionRef?: string; paymentOrigin?: PaymentOrigin; terminalDeviceId?: string; paidAt?: string;
  collectedBy?: 'cashier_drawer' | 'driver_shift';
  /**
   * A card taken on the shop's own machine, recorded by hand. Set only after
   * manual card admission. Confirm checks admission again and records only
   * draft card portions explicitly marked for manual collection.
   */
  manualCardFallback?: boolean;
  /**
   * The discount the cashier asked for. `discountAmount` is the effective
   * part of it, never more than `grossAmount` (C2, 06/10/2026: digit entry of
   * the amount passes through 0,02 on its way to 25,00).
   */
  requestedDiscountAmount?: number;
}

export interface SplitPaymentResult {
  mode: TabMode; portions: SplitPortion[]; receiptMode: ReceiptMode; paymentIds: string[];
  paymentStatus: 'paid' | 'partially_paid'; remainingAmount: number; recordedAmount: number;
}

export interface SplitPaymentCollectionMode {
  enabled: boolean;
  allowDriverShift?: boolean;
  defaultCollectedBy?: 'cashier_drawer' | 'driver_shift';
  label?: string;
  description?: string;
}

/**
 * Salon simulation #80 (29/11/2026): the tip of a split order. The order's total keeps it, as a single payment's
 * amount does; the window shows it as the tip, never as an item or «Adjustment», and the first portion that covers
 * it carries it on its payment with its recipient. A payment of the order that already carries a tip places it.
 */
/** Who a tip goes to, as the payment records it. */
export type SplitTipRecipientRole = 'waiter' | 'cashier' | 'driver' | 'staff';

export interface SplitTip {
  amount: number;
  recipientRole?: SplitTipRecipientRole | null;
  recipientStaffId?: string | null;
  recipientStaffShiftId?: string | null;
}

/** The first portion of a split that has no order yet: the order is created with exactly this payment. */
export interface SplitFirstPayment {
  method: 'cash' | 'card'; amount: number; discountAmount: number; cashReceived?: number; changeGiven?: number;
  /** The order's tip, when this portion carries it (`SplitTip`). */
  tipAmount?: number; tipRecipientRole?: SplitTipRecipientRole; tipRecipientStaffId?: string; tipRecipientStaffShiftId?: string;
  transactionRef?: string; paymentOrigin: PaymentOrigin; terminalApproved: boolean; terminalDeviceId?: string;
  collectedBy?: 'cashier_drawer' | 'driver_shift';
  items?: Array<{ itemIndex: number; itemName: string; itemQuantity: number; itemAmount: number }>;
  /** A manual card's admission (`manualCardAdmissionMetadata`), for the admin's review. */
  metadata?: ManualCardAdmissionMetadata;
}

/**
 * Founder 01/11/2026 («Τίποτα»): a counter order that starts with Split is saved only with its first payment. With
 * `draft`, the window opens on the cart (`orderId` empty): nothing is read, claimed or written until a portion is
 * paid, a card is charged against the checkout `reference`, and `createOrder` saves the order together with that
 * first payment (the menu's checkout create) and answers its id. Every later portion records on that order.
 */
export interface SplitDraftCheckout {
  reference: string;
  createOrder: (payment: SplitFirstPayment) => Promise<string>;
}

interface SplitPaymentModalProps {
  isOpen: boolean; onClose: () => void; orderId: string; orderTotal: number; items: CartItem[];
  draft?: SplitDraftCheckout;
  onSplitComplete: (result: SplitPaymentResult) => void | Promise<void>; existingPayments?: any[];
  initialTender?: 'cash' | 'card'; currency?: string;
  initialMode?: TabMode; isGhostOrder?: boolean; collectionMode?: SplitPaymentCollectionMode;
  allowDiscounts?: boolean; isReconciliationPending?: boolean;
  /** Existing-order ordinary collection scope of this terminal; when set (null fails closed) every charge and confirm runs under the order's ordinary claim. */
  collectionScope?: OrdinaryCollectionScope | null;
  /** The order's tip (salon #80): carried by one portion's payment, never split as an item. */
  tip?: SplitTip;
}

type OrderFinancialState = SplitOrderFinancials;

interface SplitStateSnapshot {
  payments: any[];
  paidIndices: number[];
  financials: OrderFinancialState;
  outstanding: number;
}

const EMPTY_EXISTING_PAYMENTS: any[] = [];
// Gap review P0-01 (+ review round 2): the synchronous double-charge guard is
// MODULE-scoped, not per-instance. There is one physical payment terminal; a
// per-instance ref dies with the modal, so closing the modal during the
// pre-flight window and reopening it would hand a fresh, unlocked guard to a
// second charge while the first is still running headless on the ECR.
const terminalChargeGuard: InFlightGuard = createInFlightGuard();
// Sentinel id: the Confirm Split settlement holds the same guard so a manual
// confirm cannot run concurrently with an in-flight terminal charge (the
// review found Card-tap + Confirm during pre-flight double-collects).
const CONFIRM_SETTLEMENT_GUARD_ID = '__confirm-settlement__';
type DraftSettlement = Awaited<ReturnType<typeof settleDraftPortions>>;
type DirectSale = NonNullable<PaymentSettlementSnapshot['unresolvedDirectSale']>;
let nextGeneratedPortionId = 1;
// Module audit closure (2026-09-16): one rounding rule for the renderer. The local copy
// rounded on the binary product, so it sent 1.005 to 1.00.
const round2 = (value: number) => roundMoney(value);
const nextPortionId = () => `portion-${nextGeneratedPortionId++}-${Date.now()}`;
const unwrapBridgeArray = <T,>(result: any): T[] => Array.isArray(result) ? result : Array.isArray(result?.data) ? result.data : [];
const isCompletedPaymentRecord = (payment: any) => ['completed', 'paid'].includes(String(payment?.status || '').toLowerCase());
const getNetRecordedPaymentAmount = (payment: any) => round2(Math.max(
  0,
  Number(
    payment?.remainingRefundable
      ?? (Number(payment?.amount || 0) - Number(payment?.refundedAmount || 0)),
  ) || 0,
));
const extractPaymentId = (result: any) => (typeof result?.paymentId === 'string' ? result.paymentId : typeof result?.data?.paymentId === 'string' ? result.data.paymentId : undefined);
const extractTransactionDetails = (raw: any) => {
  const tx = raw?.transaction ?? raw?.data?.transaction ?? raw?.data ?? raw ?? {};
  return { success: raw?.success === true, status: String(tx?.status || raw?.status || '').toLowerCase(), transactionId: tx?.transactionId ?? tx?.id ?? raw?.transactionId ?? raw?.id ?? '', errorMessage: tx?.errorMessage ?? raw?.error ?? raw?.data?.error };
};
// C2 (06/10/2026): the cashier's discount is kept as asked and only its
// effective part follows the gross. Digit entry passes through 0,02 / 0,25 /
// 2,50 on the way to 25,00; clamping the stored discount at each keystroke
// turned a 5,00 discount into 0,02 for good.
export const applyPortionFinancials = (portion: SplitPortion, grossAmount: number, requestedDiscount = portion.requestedDiscountAmount ?? portion.discountAmount): SplitPortion => {
  const gross = round2(Math.max(0, grossAmount));
  const requested = round2(Math.max(0, Number.isFinite(requestedDiscount) ? requestedDiscount : 0));
  // A tip is not discounted (review 04/12/2026): a portion holding the tip line keeps at least its tip, or the
  // payment would carry a tip larger than the money received and the till would refuse it.
  const tipInPortion = round2(portion.items.reduce((sum, item) => sum + (item.isTip ? Math.max(0, Number(item.totalPrice) || 0) : 0), 0));
  const discount = round2(Math.min(requested, Math.max(0, gross - tipInPortion)));
  return { ...portion, grossAmount: gross, requestedDiscountAmount: requested, discountAmount: discount, amount: round2(gross - discount) };
};
// C1 (06/10/2026): only a terminal reply with the exact transaction and a
// final `declined` status proves the card was declined and no money moved
// (native also stops counting such a SALE). Those refusals are marked so the
// portion can say "declined, nothing charged"; any other failure may hide a
// charge and keeps its own message.
const provenCardDeclines = new WeakSet<Error>();
const isProvenDeclineReply = (raw: unknown, threw = false): boolean => !threw
  && classifyOrdinaryTerminalReply(raw, threw).verdict === 'not_sent'
  && extractTransactionDetails(raw).status.trim() === 'declined';
const cardNotApproved = (message: string | null | undefined, provenDecline: boolean): Error => {
  const error = new Error(message || 'Card payment was not approved');
  if (provenDecline) provenCardDeclines.add(error);
  return error;
};
const createPortion = (label: string, grossAmount: number): SplitPortion => applyPortionFinancials({ id: nextPortionId(), label, method: 'cash', amount: round2(grossAmount), grossAmount: round2(grossAmount), discountAmount: 0, items: [], status: 'draft', paymentOrigin: 'manual' }, grossAmount);
// Round 298 (third correction): a by-items portion is "compact-eligible" when it is an untouched draft --
// no assigned items, nothing payable, and no discount. Such cards render a short label / "no items" / 0,00 €
// summary instead of the full renderPortionDetails settlement stack, so the two initial empty People cards
// fit above the footer on first open. Any assigned items / positive amount / discount / paid|processing
// state flips it back to the full details + payment controls (no real functionality is removed).
const isEmptyByItemsPortion = (portion: SplitPortion): boolean => portion.status === 'draft' && portion.items.length === 0 && portion.amount <= 0.009 && portion.discountAmount <= 0.009;
const extractOrderFinancialState = (order: any, fallbackTotal: number): OrderFinancialState => {
  const totalAmount = round2(Number(order?.total_amount ?? order?.totalAmount ?? order?.total ?? fallbackTotal));
  const discountAmount = round2(Number(order?.discount_amount ?? order?.discountAmount ?? 0));
  const discountPercentage = round2(Number(order?.discount_percentage ?? order?.discountPercentage ?? 0));
  const taxAmount = round2(Number(order?.tax_amount ?? order?.taxAmount ?? order?.tax ?? 0));
  const deliveryFee = round2(Number(order?.delivery_fee ?? order?.deliveryFee ?? 0));
  const tipAmount = round2(Number(order?.tip_amount ?? order?.tipAmount ?? 0));
  // Prices include VAT: a missing subtotal holds it, nothing sits on top (07/10/2026).
  const subtotal = round2(Number(order?.subtotal ?? (totalAmount + discountAmount - deliveryFee - tipAmount)));
  return { totalAmount, subtotal, discountAmount, discountPercentage, taxAmount, deliveryFee, tipAmount };
};

const SplitAmountInput: React.FC<{
  amount: number; label: string; disabled: boolean; onAmountChange: (amount: number) => void;
}> = ({ amount, label, disabled, onAmountChange }) => (
  <CentsMoneyInput
    aria-label={label}
    className="liquid-glass-modal-input pos-glass-field min-h-touch w-full py-2 pl-12 pr-3 text-base tabular-nums font-medium disabled:cursor-not-allowed disabled:opacity-70"
    value={amount}
    disabled={disabled}
    onValueChange={(_, next) => onAmountChange(next)}
  />
);

// Keep an obsolete payment explanation out of the accessibility tree while its wrapper collapses.
const PaymentNoticeContent: React.FC<React.PropsWithChildren> = ({ children }) =>
  useIsPresent() ? children : null;

export const SplitPaymentModal: React.FC<SplitPaymentModalProps> = ({ isOpen, onClose: onPaymentClose, orderId, orderTotal, items, onSplitComplete, existingPayments = EMPTY_EXISTING_PAYMENTS, initialMode = 'by-amount', isGhostOrder = false, collectionMode, allowDiscounts = true, isReconciliationPending = false, collectionScope, initialTender, currency, draft, tip }) => {
  const formatCurrency = (value: number) => formatMoney(value, currency ?? getStoreCurrency());
  const { t } = useTranslation();
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  const supportPayment = useSupportPaymentCritical(isOpen);
  const onClose = useCallback(() => { supportPayment.close(); onPaymentClose(); }, [supportPayment, onPaymentClose]);
  const bridge = getBridge();
  // The order this window collects. A draft has none until its first portion creates it: the money paths read the
  // ref, so a Confirm that settles several portions records the second on the order the first one created, and the
  // window keeps its people and amounts (it is keyed by the checkout, not by the order id it gains).
  const orderIdRef = useRef(orderId);
  if (orderId) orderIdRef.current = orderId;
  const [createdOrderId, setCreatedOrderId] = useState<string | null>(null);
  const liveOrderId = orderId || createdOrderId || '';
  const isDraftView = Boolean(draft) && !liveOrderId;
  // The checkout's card SALE held before the order exists (coordinator 01/11/2026): read on open and after each card.
  const [draftSale, setDraftSale] = useState<DirectSale | null>(null);
  // The checkout's card SALE (a split on a cart): none, the approved original to record, or one not known yet.
  const readDraftSale = useCallback(async (): Promise<DirectSale | null> => {
    if (!draft || orderIdRef.current) return null;
    const answer: any = await bridge.ecr.checkoutDirectSale(draft.reference);
    return (answer?.directSale ?? null) as DirectSale | null;
  }, [bridge, draft]);
  const sessionKey = draft?.reference ?? orderId;
  const viewEpoch = useRef(0);
  useEffect(() => {
    const epoch = ++viewEpoch.current;
    return () => { if (viewEpoch.current === epoch) viewEpoch.current++; };
  }, [isOpen, sessionKey, collectionScope?.organizationId, collectionScope?.terminalId]);
  // Mirrors the module-scoped guard into render state so the UI can lock the
  // modal (close, inputs, Confirm) for the WHOLE guarded window — including
  // the pre-flight IPC that runs before portion.status flips to 'processing'.
  const [isTerminalChargeInFlight, setIsTerminalChargeInFlight] = useState(false);
  const { askForPaymentPrint, paymentPrintPromptModal } = usePaymentPrintPrompt();
  const personLabel = useCallback((index: number) => `${t('splitPayment.person', 'Person')} ${index + 1}`, [t]);

  const [activeTab, setActiveTab] = useState<TabMode>(initialMode);
  const [receiptMode, setReceiptMode] = useState<ReceiptMode>('combined');
  const [portions, setPortions] = useState<SplitPortion[]>([]);
  const [completedPayments, setCompletedPayments] = useState<any[]>([]);
  const [paidItemIndices, setPaidItemIndices] = useState<number[]>([]);
  const [itemAssignments, setItemAssignments] = useState<Record<number, string>>({});
  const [openAssignmentItemIndex, setOpenAssignmentItemIndex] = useState<number | null>(null);
  const [orderFinancials, setOrderFinancials] = useState<OrderFinancialState>({ totalAmount: round2(orderTotal), subtotal: round2(orderTotal), discountAmount: 0, discountPercentage: 0, taxAmount: 0, deliveryFee: 0, tipAmount: 0 });
  const [isInitializing, setIsInitializing] = useState(false);
  const [isProcessing, setIsProcessing] = useState(false);
  const [discountEditorPortionId, setDiscountEditorPortionId] = useState<string | null>(null);
  const [discountDraftValue, setDiscountDraftValue] = useState('');

  const defaultCollectedBy = useMemo<'cashier_drawer' | 'driver_shift' | undefined>(() => {
    if (!collectionMode?.enabled) {
      return undefined;
    }
    return collectionMode.defaultCollectedBy
      ?? (collectionMode.allowDriverShift ? 'driver_shift' : 'cashier_drawer');
  }, [collectionMode]);
  const withCollectionDefaults = useCallback((portion: SplitPortion): SplitPortion => (
    defaultCollectedBy ? { ...portion, collectedBy: portion.collectedBy ?? defaultCollectedBy } : portion
  ), [defaultCollectedBy]);

  const normalizedItems = useMemo<CartItem[]>(() => items.map((item, index) => {
    const quantity = Math.max(1, Number(item.quantity || 1));
    const itemIndex = Number.isInteger(item.itemIndex) ? Number(item.itemIndex) : index;
    const totalPrice = round2(Number(item.totalPrice ?? ((item.price || 0) * quantity)));
    const price = round2(quantity > 0 ? Number(item.price ?? (totalPrice / quantity)) : Number(item.price || 0));
    return { ...item, quantity, itemIndex, price, totalPrice };
  }), [items]);
  const buildFallbackSplitState = useCallback((): SplitStateSnapshot => {
    const payments = unwrapBridgeArray<any>(existingPayments).filter(isCompletedPaymentRecord);
    const financials = extractOrderFinancialState(null, orderTotal);
    return {
      payments,
      paidIndices: [],
      financials,
      outstanding: round2(Math.max(0, financials.totalAmount - payments.reduce((sum, payment) => sum + getNetRecordedPaymentAmount(payment), 0))),
    };
  }, [existingPayments, orderTotal]);
  const fetchLatestSplitState = useCallback(async (): Promise<SplitStateSnapshot> => {
    const currentOrderId = orderIdRef.current;
    // A cart with no order yet: its state is the cart itself, and no order is read.
    if (!currentOrderId) return buildFallbackSplitState();
    const [paymentResult, paidItemsResult, orderResult] = await Promise.all([
      bridge.payments.getOrderPayments(currentOrderId),
      bridge.payments.getPaidItems(currentOrderId),
      bridge.orders.getById(currentOrderId),
    ]);
    const payments = unwrapBridgeArray<any>(paymentResult).filter(isCompletedPaymentRecord);
    const paidIndices = unwrapBridgeArray<any>(paidItemsResult)
      .map((item: any) => Number(item?.itemIndex ?? item?.item_index))
      .filter((itemIndex: number) => Number.isInteger(itemIndex));
    const financials = extractOrderFinancialState(orderResult, orderTotal);
    return {
      payments,
      paidIndices,
      financials,
      outstanding: round2(Math.max(0, financials.totalAmount - payments.reduce((sum, payment) => sum + getNetRecordedPaymentAmount(payment), 0))),
    };
  }, [bridge, buildFallbackSplitState, orderTotal]);

  const alreadyPaidAmount = useMemo(
    () => round2(completedPayments.reduce((sum, payment) => sum + getNetRecordedPaymentAmount(payment), 0)),
    [completedPayments],
  );
  const paidItemIndexSet = useMemo(() => new Set(paidItemIndices), [paidItemIndices]);
  // The tip still to place (#80): read from the payments the window holds (the ledger, then its own records), so a
  // closed, recovered or reopened window never places it twice.
  const tipPlaced = useMemo(() => completedPayments.some((payment) => Number(payment?.tipAmount ?? payment?.tip_amount ?? 0) > 0.009), [completedPayments]);
  const pendingTip = useMemo(() => (tip && tip.amount > 0.009 && !tipPlaced ? round2(tip.amount) : 0), [tip, tipPlaced]);
  // Set when this window sends the tip; cleared only if that write fails (several portions record in one confirm).
  const tipTakenRef = useRef(false);
  const availableItems = useMemo(() => {
    const unpaidItems = normalizedItems.filter((item) => !paidItemIndexSet.has(Number(item.itemIndex ?? 0)));
    const unpaidTotal = round2(unpaidItems.reduce((sum, item) => sum + item.totalPrice, 0));
    const persistedOutstanding = round2(Math.max(0, orderFinancials.totalAmount - alreadyPaidAmount));
    const adjustment = round2(persistedOutstanding - pendingTip - unpaidTotal);
    const nextIndex = () => unpaidItems.reduce((max, item) => Math.max(max, Number(item.itemIndex ?? 0)), -1) + 1;
    if (Math.abs(adjustment) >= 0.01) unpaidItems.push({ name: adjustment < 0 ? t('splitPayment.priorPayments', 'Prior Payments') : t('splitPayment.balanceAdjustment', 'Balance Adjustment'), quantity: 1, price: adjustment, totalPrice: adjustment, itemIndex: nextIndex(), isSynthetic: true });
    // The tip is given to a person like a line here, so its share is covered; it never reaches the paid items.
    if (pendingTip > 0) unpaidItems.push({ name: t('splitPayment.tip', 'Tip'), quantity: 1, price: pendingTip, totalPrice: pendingTip, itemIndex: nextIndex(), isSynthetic: true, isTip: true });
    return unpaidItems;
  }, [alreadyPaidAmount, normalizedItems, orderFinancials.totalAmount, paidItemIndexSet, pendingTip, t]);
  const persistedOutstanding = useMemo(() => round2(Math.max(0, orderFinancials.totalAmount - alreadyPaidAmount)), [alreadyPaidAmount, orderFinancials.totalAmount]);
  const processingPortionId = useMemo(() => portions.find((portion) => portion.status === 'processing')?.id ?? null, [portions]);
  // Money the platform is holding (prepaid online, or COD its own rider
  // collected) is never collected here. Reuses the existing collect lock so
  // every confirm/portion path is covered at once, and the banner below says
  // why instead of leaving the operator to meet the write path's refusal as a
  // generic error (founder request, 16/09/2026).
  //
  // Read from the order's own disposition, NOT from `payment_status`: a failed
  // settlement honestly lowers that to `pending`, which reads exactly like
  // money still owed.
  const platformHeldNotice = usePlatformHeldNoticeForOrderId(liveOrderId, isOpen);
  const platformHeld = platformHeldNotice !== null;
  // A card of this order charged on this till and not saved yet (30/09/2026):
  // shown with Save payment again, and no portion is charged or confirmed
  // while it stands.
  // Saved again, the charged card's row is in the ledger: the retained
  // ordinary claim of the order settles from it and the split shows the order
  // as it now stands (`onUnsavedSavedRef` is set once the state readers exist).
  const onUnsavedSavedRef = useRef<() => Promise<void>>(async () => undefined);
  const onUnsavedSaved = useCallback(() => onUnsavedSavedRef.current(), []);
  // A first card charged before its order was saved is held under the checkout reference.
  const unsaved = useUnsavedChargedPayments(liveOrderId || draft?.reference || '', isOpen, t, formatCurrency, onUnsavedSaved);
  const unsavedLocked = unsaved.payments.length > 0;
  const isCloseLocked = isReconciliationPending || Boolean(processingPortionId) || isProcessing || isTerminalChargeInFlight;
  const activeDiscountTotal = useMemo(() => round2(portions.filter((portion) => portion.status !== 'paid').reduce((sum, portion) => sum + portion.discountAmount, 0)), [portions]);
  const assignedDraftAmount = useMemo(() => round2(portions.filter((portion) => portion.status !== 'paid').reduce((sum, portion) => sum + portion.amount, 0)), [portions]);
  const adjustedDue = useMemo(() => round2(Math.max(0, persistedOutstanding - activeDiscountTotal)), [activeDiscountTotal, persistedOutstanding]);
  const remaining = useMemo(() => round2(adjustedDue - assignedDraftAmount), [adjustedDue, assignedDraftAmount]);
  const hasPositiveAssignment = useMemo(() => portions.some((portion) => portion.status !== 'paid' && portion.amount > 0.009), [portions]);
  const anyItemsAssigned = useMemo(() => activeTab !== 'by-items' || availableItems.some((item) => itemAssignments[Number(item.itemIndex ?? 0)] !== undefined), [activeTab, availableItems, itemAssignments]);
  // C1 (06/10/2026): Confirm books a card portion only as an admitted manual
  // card (its notice is on screen). A card the terminal refused, or one not
  // charged yet, is never a confirmable draft.
  const hasCardDraftWithoutManualNotice = useMemo(() => portions.some((portion) => portion.status === 'draft' && portion.amount > 0.009 && portion.method === 'card' && portion.manualCardFallback !== true), [portions]);
  const canConfirm = useMemo(() => hasPositiveAssignment && !hasCardDraftWithoutManualNotice && anyItemsAssigned && remaining >= -0.01 && !unsavedLocked && !isInitializing && !isProcessing && !processingPortionId && !isTerminalChargeInFlight && !isReconciliationPending && !platformHeld, [anyItemsAssigned, hasCardDraftWithoutManualNotice, hasPositiveAssignment, isInitializing, isProcessing, isReconciliationPending, isTerminalChargeInFlight, platformHeld, processingPortionId, remaining, unsavedLocked]);

  const getPortion = useCallback((portionId: string) => portions.find((portion) => portion.id === portionId) ?? null, [portions]);
  const updatePortion = useCallback((portionId: string, updater: (portion: SplitPortion) => SplitPortion) => setPortions((current) => current.map((portion) => portion.id === portionId ? updater(portion) : portion)), []);
  const initializePortions = useCallback((mode: TabMode, amountDue: number) => {
    const half = round2(amountDue / 2);
    const initialPortions = initialTender ? [{ ...createPortion(personLabel(0), amountDue), method: initialTender }] : mode === 'by-items'
      ? [createPortion(personLabel(0), 0), createPortion(personLabel(1), 0)]
      : [createPortion(personLabel(0), half), createPortion(personLabel(1), round2(amountDue - half))];
    setPortions(initialPortions.map(withCollectionDefaults));
    setActiveTab(mode);
    setReceiptMode('combined');
    setItemAssignments({});
    setOpenAssignmentItemIndex(null);
    setDiscountEditorPortionId(null);
    setDiscountDraftValue('');
  }, [personLabel, withCollectionDefaults, initialTender]);
  const applySplitStateSnapshot = useCallback((snapshot: SplitStateSnapshot, options?: { resetDraft?: boolean; mode?: TabMode }) => {
    setOrderFinancials(snapshot.financials);
    setCompletedPayments(snapshot.payments);
    setPaidItemIndices(Array.from(new Set(snapshot.paidIndices)));
    if (options?.resetDraft) {
      // Default to initialMode (a stable prop), never the live activeTab. Every
      // caller passes an explicit mode, so this only changes the callback's
      // identity stability: depending on activeTab here made the load-state effect
      // (which depends on this callback) re-run on every tab click and reset the
      // tab back to initialMode, making the "By Item" tab unreachable.
      initializePortions(options.mode ?? initialMode, snapshot.outstanding);
    }
  }, [initialMode, initializePortions]);
  const hasLiveSplitStateDrift = useCallback((snapshot: SplitStateSnapshot) => {
    if (Math.abs(snapshot.financials.totalAmount - orderFinancials.totalAmount) >= 0.01) {
      return true;
    }
    if (Math.abs(snapshot.outstanding - persistedOutstanding) >= 0.01) {
      return true;
    }
    const snapshotPaidAmount = round2(snapshot.payments.reduce((sum, payment) => sum + getNetRecordedPaymentAmount(payment), 0));
    if (Math.abs(snapshotPaidAmount - alreadyPaidAmount) >= 0.01) {
      return true;
    }
    const currentPaid = Array.from(new Set(paidItemIndices)).sort((left, right) => left - right);
    const nextPaid = Array.from(new Set(snapshot.paidIndices)).sort((left, right) => left - right);
    return currentPaid.length !== nextPaid.length || currentPaid.some((value, index) => value !== nextPaid[index]);
  }, [alreadyPaidAmount, orderFinancials.totalAmount, paidItemIndices, persistedOutstanding]);

  useEffect(() => {
    let cancelled = false;
    if (!isOpen) return () => { cancelled = true; };
    const loadState = async () => {
      setIsInitializing(true);
      try {
        const snapshot = await fetchLatestSplitState();
        if (cancelled) return;
        applySplitStateSnapshot(snapshot, { resetDraft: true, mode: initialMode });
      } catch (error) {
        console.error('[SplitPaymentModal] Failed to load split state:', error);
        if (!cancelled) {
          applySplitStateSnapshot(buildFallbackSplitState(), { resetDraft: true, mode: initialMode });
        }
      } finally {
        if (!cancelled) setIsInitializing(false);
      }
    };
    void loadState();
    return () => { cancelled = true; };
    // `fetchLatestSplitState` reads the live order id; `sessionKey` reloads for another order or checkout, never
    // for the id a draft gains from its first portion.
  }, [applySplitStateSnapshot, buildFallbackSplitState, fetchLatestSplitState, initialMode, isOpen, sessionKey]);

  useEffect(() => {
    onUnsavedSavedRef.current = async () => {
      const retained = collectionScope === undefined || !orderIdRef.current ? null : retainedOrdinaryOwner(collectionScope, orderIdRef.current);
      if (retained) {
        await probeOrdinaryOwner(retained, async () => {
          const state = await fetchLatestSplitState();
          return { completedPayments: state.payments, value: state };
        }).catch(() => undefined);
      }
      try {
        applySplitStateSnapshot(await fetchLatestSplitState(), { resetDraft: true, mode: activeTab });
      } catch (error) {
        console.warn('[SplitPaymentModal] Split refresh after Save payment again failed:', error);
      }
    };
  }, [activeTab, applySplitStateSnapshot, collectionScope, fetchLatestSplitState]);

  const refreshDraftSale = useCallback(async () => {
    try { setDraftSale(await readDraftSale()); } catch (error) { console.warn('[SplitPaymentModal] Checkout SALE read failed:', error); }
  }, [readDraftSale]);
  useEffect(() => {
    if (!isOpen || !isDraftView) { setDraftSale(null); return; }
    void refreshDraftSale();
  }, [isDraftView, isOpen, refreshDraftSale]);

  const ensureLatestOutstanding = useCallback(async (attemptedAmount: number, mode: TabMode) => {
    const snapshot = await fetchLatestSplitState();
    if (hasLiveSplitStateDrift(snapshot) || attemptedAmount > snapshot.outstanding + 0.01) {
      applySplitStateSnapshot(snapshot, { resetDraft: true, mode });
      throw new Error(t('splitPayment.balanceChanged', {
        defaultValue: 'Order balance changed while split payment was open. The split was refreshed to the latest outstanding amount of {{amount}}.',
        amount: formatCurrency(snapshot.outstanding),
      }));
    }
  }, [applySplitStateSnapshot, fetchLatestSplitState, hasLiveSplitStateDrift, t]);

  useEffect(() => {
    if (activeTab !== 'by-items') return;
    setPortions((current) => current.map((portion) => {
      if (portion.status === 'paid') return portion;
      const assignedItems = availableItems.filter((item) => itemAssignments[Number(item.itemIndex ?? 0)] === portion.id);
      return applyPortionFinancials({ ...portion, items: assignedItems }, round2(assignedItems.reduce((sum, item) => sum + Number(item.totalPrice || 0), 0)));
    }));
  }, [activeTab, availableItems, itemAssignments]);

  const addPerson = useCallback(() => {
    if (!processingPortionId && !isProcessing) {
      setPortions((current) => [...current, withCollectionDefaults(createPortion(personLabel(current.length), 0))]);
    }
  }, [isProcessing, personLabel, processingPortionId, withCollectionDefaults]);
  const removePerson = useCallback((portionId: string) => { setPortions((current) => current.filter((portion) => portion.id !== portionId)); setItemAssignments((current) => Object.fromEntries(Object.entries(current).filter(([, value]) => value !== portionId))); if (discountEditorPortionId === portionId) { setDiscountEditorPortionId(null); setDiscountDraftValue(''); } }, [discountEditorPortionId]);
  const updatePortionGrossAmount = useCallback((portionId: string, grossAmount: number) => updatePortion(portionId, (portion) => portion.status !== 'draft' ? portion : applyPortionFinancials(portion, grossAmount)), [updatePortion]);
  const setPortionMethod = useCallback((portionId: string, method: 'cash' | 'card') => updatePortion(portionId, (portion) => portion.status !== 'draft' ? portion : { ...portion, method, manualCardFallback: false, paymentOrigin: 'manual', terminalDeviceId: method === 'card' ? portion.terminalDeviceId : undefined }), [updatePortion]);
  // C1 (06/10/2026): a Card tap that took no card money puts the portion back
  // to the method it had before, as a plain draft with no terminal and no
  // manual-card notice. A paid or charged-not-saved portion is never touched.
  const restorePortionMethod = useCallback((portionId: string, method: 'cash' | 'card') => updatePortion(portionId, (portion) => (portion.status === 'paid' || portion.status === 'unsaved' ? portion : { ...portion, method, status: 'draft', manualCardFallback: false, paymentOrigin: 'manual', terminalDeviceId: undefined })), [updatePortion]);
  const setPortionCollectedBy = useCallback((portionId: string, collectedBy: 'cashier_drawer' | 'driver_shift') => updatePortion(portionId, (portion) => portion.status !== 'draft' ? portion : { ...portion, collectedBy }), [updatePortion]);
  const openDiscountEditor = useCallback((portionId: string) => { const portion = getPortion(portionId); if (!portion || portion.status !== 'draft' || portion.grossAmount <= 0.009) return; const requested = portion.requestedDiscountAmount ?? portion.discountAmount; setDiscountEditorPortionId(portionId); setDiscountDraftValue(requested ? requested.toFixed(2) : ''); }, [getPortion]);
  const saveDiscount = useCallback((portionId: string) => { const portion = getPortion(portionId); if (!portion || portion.status !== 'draft') return; updatePortion(portionId, (current) => applyPortionFinancials(current, current.grossAmount, round2(Number.parseFloat(discountDraftValue) || 0))); setDiscountEditorPortionId(null); setDiscountDraftValue(''); }, [discountDraftValue, getPortion, updatePortion]);
  const assignItem = useCallback((itemIndex: number, portionId: string | null) => { setItemAssignments((current) => { const next = { ...current }; if (portionId) next[itemIndex] = portionId; else delete next[itemIndex]; return next; }); setOpenAssignmentItemIndex(null); }, []);

  const appendCompletedPayment = useCallback((portion: SplitPortion, paymentId: string, paymentOrigin: PaymentOrigin, transactionRef?: string, terminalDeviceId?: string, tipAmount?: number) => {
    const createdAt = new Date().toISOString();
    const paymentItems = portion.items.filter((item) => !item.isTip).map((item) => ({ itemIndex: Number(item.itemIndex ?? 0), itemName: item.name, itemQuantity: item.quantity, itemAmount: item.totalPrice, createdAt }));
    setCompletedPayments((current) => [{ id: paymentId, orderId: orderIdRef.current, method: portion.method, amount: portion.amount, discountAmount: portion.discountAmount, status: 'completed', createdAt, updatedAt: createdAt, transactionRef, paymentOrigin, terminalApproved: paymentOrigin === 'terminal', terminalDeviceId, items: paymentItems, ...(tipAmount ? { tipAmount } : {}) }, ...current]);
    if (paymentItems.length > 0) setPaidItemIndices((current) => Array.from(new Set([...current, ...paymentItems.map((item) => item.itemIndex)])));
    setPortions((current) => current.map((currentPortion) => currentPortion.id === portion.id ? { ...currentPortion, status: 'paid', paymentId, paymentOrigin, transactionRef, terminalDeviceId, paidAt: createdAt } : currentPortion));
  }, []);

  const persistFinancials = useCallback(async (next: OrderFinancialState) => {
    await bridge.orders.updateFinancials({ orderId: orderIdRef.current, totalAmount: next.totalAmount, subtotal: next.subtotal, discountAmount: next.discountAmount, discountPercentage: next.discountPercentage, taxAmount: next.taxAmount, deliveryFee: next.deliveryFee, tipAmount: next.tipAmount });
    setOrderFinancials(next);
  }, [bridge]);

  const safePrintSplitReceipt = useCallback(async (paymentId: string) => { try { await bridge.payments.printSplitReceipt(paymentId); } catch (error) { console.warn('[SplitPaymentModal] Failed to print split receipt:', error); toast.error(t('orderDashboard.printFailed', { defaultValue: 'Receipt print failed' })); } }, [bridge, t]);
  const printFinalOrderDocuments = useCallback(async () => {
    const finalOrderId = orderIdRef.current;
    const shouldPrint = await askForPaymentPrint({
      orderId: finalOrderId,
      amount: orderFinancials.totalAmount,
    });
    if (!shouldPrint) return;

    try { await bridge.payments.printReceipt(finalOrderId); } catch (error) { console.warn('[SplitPaymentModal] Final receipt print failed:', error); toast.error(t('orderDashboard.printFailed', { defaultValue: 'Receipt print failed' })); }
    if (isGhostOrder) return;
    const fiscalEnabled = await bridge.settings.get('terminal', 'fiscal_print_enabled').catch(() => true);
    if (fiscalEnabled === false || fiscalEnabled === 'false' || fiscalEnabled === '0') return;
    try { const fiscalResult: any = await bridge.ecr.fiscalPrint(finalOrderId); if (fiscalResult?.skipped) return; } catch (error) { console.warn('[SplitPaymentModal] Fiscal print failed:', error); toast.error(t('orderDashboard.fiscalPrintFailed', { defaultValue: 'Cash register print failed' })); }
  }, [askForPaymentPrint, bridge, isGhostOrder, orderFinancials.totalAmount, t]);
  const recordPortionPayment = useCallback(async (portion: SplitPortion, paymentOrigin: PaymentOrigin, transactionRef?: string, terminalDeviceId?: string, onReply?: (raw: unknown, threw: boolean) => void, metadata?: ManualCardAdmissionMetadata) => {
    const paymentItems = activeTab === 'by-items' ? portion.items.filter((item) => !item.isTip).map((item) => ({ itemIndex: Number(item.itemIndex ?? 0), itemName: item.name, itemQuantity: item.quantity, itemAmount: item.totalPrice })) : undefined;
    // #80: the portion given the tip (by items), or the first portion that covers it, carries it with its recipient.
    const carriesTip = pendingTip > 0 && !tipTakenRef.current && tip != null
      && (activeTab === 'by-items' ? portion.items.some((item) => item.isTip) : portion.amount + 0.001 >= pendingTip);
    const tipFields = carriesTip && tip ? {
      tipAmount: pendingTip,
      tipRecipientRole: tip.recipientRole ?? undefined,
      tipRecipientStaffId: tip.recipientStaffId ?? undefined,
      tipRecipientStaffShiftId: tip.recipientStaffShiftId ?? undefined,
    } : {};
    if (carriesTip) tipTakenRef.current = true;
    let portionRecorded = false;
    try {
    if (!orderIdRef.current && draft) {
      // No order yet: it is saved now, together with this payment (a charged card's failed save is held by native
      // under the checkout and comes back as the typed «not saved» error).
      let createdId: string;
      try {
        createdId = await draft.createOrder({ method: portion.method, amount: portion.amount, discountAmount: portion.discountAmount, cashReceived: portion.method === 'cash' ? portion.amount : undefined, changeGiven: portion.method === 'cash' ? 0 : undefined, transactionRef, paymentOrigin, terminalApproved: paymentOrigin === 'terminal', terminalDeviceId, collectedBy: portion.collectedBy ?? defaultCollectedBy, items: paymentItems, ...tipFields, ...(metadata ? { metadata } : {}) });
      } catch (error) { onReply?.(undefined, true); throw error; }
      orderIdRef.current = createdId;
      setCreatedOrderId(createdId);
      const ledger = unwrapBridgeArray<any>(await bridge.payments.getOrderPayments(createdId)).filter(isCompletedPaymentRecord);
      const recorded = ledger.find((payment) => Math.abs(getNetRecordedPaymentAmount(payment) - portion.amount) < 0.01
        && (!transactionRef || (payment.transactionRef ?? payment.transaction_ref) === transactionRef)) ?? (ledger.length === 1 ? ledger[0] : undefined);
      const paymentId: string | undefined = recorded?.id ?? recorded?.paymentId;
      if (!paymentId) throw new Error('Missing paymentId after creating the split order');
      onReply?.({ success: true, paymentId, paymentPersisted: true }, false);
      appendCompletedPayment(portion, paymentId, paymentOrigin, transactionRef, terminalDeviceId, carriesTip ? pendingTip : undefined);
      portionRecorded = true;
      return paymentId;
    }
    const result: any = await bridge.payments.recordPayment({ orderId: orderIdRef.current, method: portion.method, amount: portion.amount, discountAmount: portion.discountAmount, cashReceived: portion.method === 'cash' ? portion.amount : undefined, changeGiven: portion.method === 'cash' ? 0 : undefined, transactionRef, paymentOrigin, terminalApproved: paymentOrigin === 'terminal', terminalDeviceId, collectedBy: portion.collectedBy ?? defaultCollectedBy, items: paymentItems, ...tipFields, ...(metadata ? { metadata } : {}) });
    onReply?.(result, false);
    // A charged card whose payment could not be saved: kept, never a draft.
    throwIfPaymentNotSaved(result, t, formatCurrency);
    // An approved card that found the order already paid is recorded set
    // aside for a manager to give back: never a collected portion.
    throwIfPaymentSetAside(result, t, formatCurrency);
    const paymentId = extractPaymentId(result); if (result?.success === false || !paymentId) throw new Error(result?.error || 'Missing paymentId after recording split payment');
    appendCompletedPayment(portion, paymentId, paymentOrigin, transactionRef, terminalDeviceId, carriesTip ? pendingTip : undefined);
    portionRecorded = true;
    return paymentId;
    } finally {
      // A tip whose payment was not recorded is free again for the next portion.
      if (carriesTip && !portionRecorded) tipTakenRef.current = false;
    }
  }, [activeTab, appendCompletedPayment, bridge, defaultCollectedBy, draft, pendingTip, t, tip]);

  const completeAndClose = useCallback(async (recordedPortions: SplitPortion[], paymentIds: string[], updatedOrderTotal: number, recordedAmount: number) => {
    const remainingAmount = round2(Math.max(0, updatedOrderTotal - (alreadyPaidAmount + recordedAmount)));
    const paymentStatus = remainingAmount <= 0.01 ? 'paid' : 'partially_paid';
    if (paymentStatus === 'paid') await printFinalOrderDocuments();
    await onSplitComplete({ mode: activeTab, portions: recordedPortions, receiptMode, paymentIds, paymentStatus, remainingAmount, recordedAmount: round2(recordedAmount) });
    toast.success(paymentStatus === 'paid' ? t('splitPayment.success', 'Split payment completed successfully') : t('splitPayment.partialSuccess', { defaultValue: 'Split payment recorded. Remaining balance: {{amount}}', amount: formatCurrency(remainingAmount) }));
    onClose();
  }, [activeTab, alreadyPaidAmount, onClose, onSplitComplete, printFinalOrderDocuments, receiptMode, t]);

  // The card terminal's binding: the order's SALE, or the checkout's SALE before the first portion creates the
  // order (native binds it to the checkout and refuses a second one while it is not recorded or not known).
  const chargeOptions = useCallback((deviceId: string, portionId: string) => (orderIdRef.current
    ? { deviceId, orderId: orderIdRef.current, reference: `${orderIdRef.current}:${portionId}` }
    : { deviceId, checkoutRequestId: draft?.reference ?? '', reference: `${draft?.reference ?? ''}:${portionId}` }), [draft]);
  const ordinaryRefusalText = useCallback((code: string) => paymentRefusalMessage(code, t) ?? (code === 'GIFT_CARD_TERMINAL_SCOPE_REQUIRED'
    ? t('giftCardCheckout.refusal.scope', 'This terminal has no confirmed organization or terminal identity. Pair the POS again.')
    : t('giftCardCheckout.refusal.admission', 'Earlier gift card attempts must be checked first.')), [t]);
  // Existing-order guard for one terminal charge and its write. Only an exact
  // decline proves nothing moved; an approved charge that is not booked stays
  // unknown and keeps the order's ordinary claim.
  const settleOrdinaryTerminalPortion = useCallback(async (owner: OrdinaryCollectionOwner, cardPortion: SplitPortion, terminal: { deviceId: string; name: string }, isCurrent: () => boolean, directSale?: DirectSale): Promise<TerminalSettlementResult> => {
    const seen: { charge: OrdinaryTerminalVerdict | null; write: OrdinaryCollectionFacts | null } = { charge: null, write: null };
    const noteWrite = (raw: unknown, threw: boolean) => { if (seen.write) return; seen.write = readOrdinaryWriteReply(raw, threw); noteOrdinaryWriteFacts(owner, seen.write); };
    const run = await runOrdinaryCollection<{ settlement?: TerminalSettlementResult; failure?: unknown }>(owner, { method: 'card', amount: cardPortion.amount, transactionRef: directSale?.id ?? null, idempotencyKey: null, settlementGeneration: null, terminalTransactionId: directSale?.id ?? null }, async () => {
      try {
        const settlement = await settleTerminalPortion(orderFinancials, cardPortion, {
          processPayment: async () => {
            if (!isCurrent()) throw new Error('The split payment view changed before card collection');
            if (directSale?.recoverable && directSale.id) {
              // This is the saved original approval, not another hardware send.
              seen.charge = { verdict: 'approved', transactionId: directSale.id, message: null };
              noteOrdinaryTerminalTransaction(owner, directSale.id);
              return { transactionId: directSale.id };
            }
            let rawPayment: unknown; let threw = false;
            try { rawPayment = await bridge.ecr.processPayment(cardPortion.amount, chargeOptions(terminal.deviceId, cardPortion.id)); } catch { threw = true; }
            const charge = classifyOrdinaryTerminalReply(rawPayment, threw);
            seen.charge = charge;
            if (charge.verdict !== 'approved') throw cardNotApproved(charge.message, isProvenDeclineReply(rawPayment, threw));
            noteOrdinaryTerminalTransaction(owner, charge.transactionId);
            return { transactionId: charge.transactionId };
          },
          recordPayment: async (transactionId: string) => {
            if (!isCurrent()) throw new Error('The split payment view changed before card recording');
            try { return await recordPortionPayment(cardPortion, 'terminal', transactionId, terminal.deviceId, noteWrite); } catch (error) { noteWrite(undefined, true); throw error; }
          },
          persistFinancials,
        });
        return { verdict: 'completed' as OrdinaryCollectionVerdict, value: { settlement } };
      } catch (failure) {
        const charge = seen.charge;
        const verdict: OrdinaryCollectionVerdict = !charge
          ? 'not_sent'
          : charge.verdict === 'approved'
            ? (seen.write && classifyOrdinaryWrite(seen.write) === 'completed' ? 'completed' : 'unknown')
            : charge.verdict;
        return { verdict, value: { failure } };
      }
    });
    if (run.status === 'refused') throw new Error(ordinaryRefusalText(run.code));
    if (run.status === 'completed' && run.value?.settlement) return run.value.settlement;
    const failure = run.value?.failure;
    throw failure instanceof Error ? failure : new Error(t('splitPayment.cardFailed', { defaultValue: 'Card payment failed' }));
  }, [bridge, chargeOptions, orderFinancials, ordinaryRefusalText, persistFinancials, recordPortionPayment, t]);
  // Existing-order guard for Confirm Split: every portion write under one
  // ordinary claim, each kept with its own reference. Any unknown write keeps
  // it; a booked write completes it; an earlier booked write never proves a
  // later unknown one.
  const settleOrdinaryDrafts = useCallback(async (owner: OrdinaryCollectionOwner, draftPortions: SplitPortion[], settle: (onReply: (raw: unknown, threw: boolean, transactionRef: string | null) => void) => Promise<DraftSettlement>): Promise<DraftSettlement> => {
    const writes: OrdinaryCollectionFacts[] = [];
    const first = draftPortions[0];
    const run = await runOrdinaryCollection<{ settlement?: DraftSettlement; failure?: unknown }>(owner, { method: first.method, amount: round2(draftPortions.reduce((sum, portion) => sum + portion.amount, 0)), transactionRef: first.transactionRef ?? null, idempotencyKey: null, settlementGeneration: null, terminalTransactionId: null }, async () => {
      let outcome: { settlement?: DraftSettlement; failure?: unknown };
      try {
        outcome = { settlement: await settle((raw, threw, transactionRef) => { const facts = readOrdinaryWriteReply(raw, threw); noteOrdinaryBatchWrite(owner, facts, transactionRef); writes.push(facts); }) };
      } catch (failure) {
        outcome = { failure };
      }
      const verdicts = writes.map(classifyOrdinaryWrite);
      const verdict: OrdinaryCollectionVerdict = verdicts.includes('unknown') ? 'unknown' : verdicts.includes('completed') ? 'completed' : 'not_sent';
      return { verdict, value: outcome };
    });
    if (run.status === 'refused') throw new Error(ordinaryRefusalText(run.code));
    if (run.status === 'completed' && run.value?.settlement && run.value.failure === undefined) return run.value.settlement;
    const failure = run.value?.failure;
    throw failure instanceof Error ? failure : new Error(t('splitPayment.failed', 'Split payment failed. Please try again.'));
  }, [ordinaryRefusalText, t]);
  const handleTerminalCardPayment = useCallback(async (portionId: string) => supportPayment.run(async () => {
    if (isReconciliationPending || platformHeld) return;
    if (unsavedLocked) { toast.error(pendingNotSavedMessage(unsaved.payments, t, formatCurrency), { duration: PAYMENT_NOT_SAVED_TOAST_MS }); return; }
    const startedEpoch = viewEpoch.current;
    const isCurrent = () => isOpen && viewEpoch.current === startedEpoch;
    const portion = getPortion(portionId); if (!portion || portion.status !== 'draft') return; if (portion.amount <= 0.009) return;
    // C1: the method this portion had before the tap; any outcome that takes no card money puts it back.
    const methodBeforeTap = portion.method;
    // Gap review P0-01: the guard must be armed synchronously BEFORE the first
    // await. The pre-flight IPC below yields long enough for a double-tap to
    // re-enter with portion.status still 'draft', and the ECR device mutex
    // queues a concurrent charge instead of rejecting it — the card was charged
    // twice. The state-based checks below stay as defense in depth only.
    if (!terminalChargeGuard.acquire(portionId)) { toast.error(t('splitPayment.cardBusy', { defaultValue: 'Another card payment is already in progress' })); return; }
    // Existing-order guard: claim the order before the first await (a cart with no order has none to claim).
    let ordinaryOwner: OrdinaryCollectionOwner | null = null;
    const claimedOrderId = orderIdRef.current;
    if (collectionScope !== undefined && claimedOrderId) {
      const claim = claimOrdinaryCollectionOwner(collectionScope, claimedOrderId);
      if (!claim.claimed) {
        if (claim.retained) {
          try {
            const sale = (await bridge.payments.getSettlementSnapshot(claimedOrderId)).unresolvedDirectSale;
            const original = ordinaryCollectionView(claim.retained)?.original;
            let recoveredLabel: string | null = null;
            if (isCurrent() && sale?.recoverable && sale.id && sale.deviceId && /^[A-Z]{3}$/.test(sale.currency?.toUpperCase() || '')
              && sale.amountCents === Math.round(portion.amount * 100) && original?.method === 'card'
              && Math.round(original.amount * 100) === sale.amountCents
              && (!original.terminalTransactionId || original.terminalTransactionId === sale.id)) {
              const cardPortion = toTerminalCardPortion(portion, sale.deviceId);
              noteOrdinaryTerminalTransaction(claim.retained, sale.id);
              await recordPortionPayment(cardPortion, 'terminal', sale.id, sale.deviceId);
              recoveredLabel = cardPortion.label;
            }
            // The retained original is continued from the ledger, never
            // resent: its row may have landed above or through Save payment
            // again (30/09/2026).
            const probe = await probeOrdinaryOwner(claim.retained, async () => {
              const state = await fetchLatestSplitState();
              return { completedPayments: state.payments, value: state };
            });
            if (isCurrent() && probe.status === 'completed' && probe.value) {
              applySplitStateSnapshot(probe.value, { resetDraft: true, mode: activeTab });
              toast.success(recoveredLabel
                ? t('splitPayment.portionPaid', { defaultValue: '{{person}} paid successfully', person: recoveredLabel })
                : t('orderDashboard.cardPaymentRecorded', { defaultValue: 'Card payment recorded.' }));
              terminalChargeGuard.release(portionId);
              return;
            }
          } catch (error) {
            if (isPaymentNotSavedError(error)) {
              terminalChargeGuard.release(portionId);
              toast.error(error.message, { duration: PAYMENT_NOT_SAVED_TOAST_MS });
              await unsaved.refresh();
              return;
            }
            if (isPaymentSetAsideError(error)) {
              terminalChargeGuard.release(portionId);
              toast.error(error.message, { duration: PAYMENT_SET_ASIDE_TOAST_MS });
              try { applySplitStateSnapshot(await fetchLatestSplitState(), { resetDraft: true, mode: activeTab }); } catch (refreshError) { console.warn('[SplitPaymentModal] Split refresh after a set-aside card failed:', refreshError); }
              return;
            }
            console.warn('[SplitPaymentModal] Original SALE recovery remains pending:', error);
          }
        }
        terminalChargeGuard.release(portionId); toast.error(ordinaryRefusalText(claim.code)); return;
      }
      ordinaryOwner = claim.owner;
    }
    setIsTerminalChargeInFlight(true);
    try {
      if (processingPortionId && processingPortionId !== portionId) { toast.error(t('splitPayment.cardBusy', { defaultValue: 'Another card payment is already in progress' })); return; }
      // Read fresh before any terminal is asked to charge.
      const pending = await unsaved.refresh();
      if (pending.length > 0) { toast.error(pendingNotSavedMessage(pending, t, formatCurrency), { duration: PAYMENT_NOT_SAVED_TOAST_MS }); return; }
      try { await ensureLatestOutstanding(portion.amount, activeTab); } catch (error) { toast.error(paymentRefusalMessage(error, t) ?? (error instanceof Error ? error.message : t('splitPayment.failed', 'Split payment failed. Please try again.'))); return; }
      if (!isCurrent()) return;
      // The order's unresolved SALE, or the checkout's: an approved original is recorded (never charged again).
      const sale = orderIdRef.current ? (await bridge.payments.getSettlementSnapshot(orderIdRef.current)).unresolvedDirectSale : await readDraftSale();
      if (!isCurrent()) return;
      if (sale && (!sale.recoverable || !sale.id || !sale.deviceId || !/^[A-Z]{3}$/.test(sale.currency?.toUpperCase() || '')
        || sale.amountCents !== Math.round(portion.amount * 100))) {
        toast.error(ordinaryRefusalText('DIRECT_SALE_RECONCILIATION_REQUIRED'));
        return;
      }
      setPortionMethod(portionId, 'card');
      let terminal: { deviceId: string; name: string } | null = sale?.recoverable && sale.deviceId
        ? { deviceId: sale.deviceId, name: sale.deviceId } : null;
      if (!terminal) {
        const lookup = await lookupCardTerminal();
        if (!isCurrent()) return;
        if (lookup.kind !== 'ready') {
          // D (06/10/2026, Android parity): a configured terminal that is busy,
          // disconnected or unreadable takes no card and never turns into a
          // manual card. With no terminal at all, manual card admission
          // offers one, and Confirm asks again before it records.
          const admission = lookup.kind === 'none' ? await admitManualCard() : null;
          if (!isCurrent()) return;
          if (admission?.admitted) {
            updatePortion(portionId, (current) => (current.status !== 'draft' ? current : { ...current, method: 'card', manualCardFallback: true, paymentOrigin: 'manual', terminalDeviceId: undefined }));
            return;
          }
          restorePortionMethod(portionId, methodBeforeTap);
          toast.error(manualCardNoticeText(t, admission ? admission.reason : terminalLookupNotice(lookup) ?? 'terminal_check_failed'));
          return;
        }
        terminal = { deviceId: lookup.deviceId, name: lookup.name };
      }
      // Gap review P0-02: `portion` was captured before the setPortionMethod
      // write above landed in state, so recording from it persisted an approved
      // terminal charge as method 'cash' with a cashReceived amount. Everything
      // downstream — state update, settlement, recording, completion — operates
      // on the normalized card portion instead of the stale capture.
      const cardPortion = toTerminalCardPortion(portion, terminal.deviceId);
      updatePortion(portionId, (current) => toTerminalCardPortion(current, terminal!.deviceId));
      let settlement: TerminalSettlementResult;
      try {
        settlement = ordinaryOwner ? await settleOrdinaryTerminalPortion(ordinaryOwner, cardPortion, terminal, isCurrent, sale ?? undefined) : await settleTerminalPortion(orderFinancials, cardPortion, {
          processPayment: async () => {
            if (!isCurrent()) throw new Error('The split payment view changed before card collection');
            if (sale?.recoverable && sale.id) return { transactionId: sale.id };
            const rawPayment: any = await bridge.ecr.processPayment(cardPortion.amount, chargeOptions(terminal!.deviceId, cardPortion.id));
            const tx = extractTransactionDetails(rawPayment);
            if (!tx.success || tx.status !== 'approved' || !tx.transactionId) throw cardNotApproved(tx.errorMessage, isProvenDeclineReply(rawPayment));
            return { transactionId: tx.transactionId };
          },
          recordPayment: (transactionId) => {
            if (!isCurrent()) throw new Error('The split payment view changed before card recording');
            return recordPortionPayment(cardPortion, 'terminal', transactionId, terminal!.deviceId);
          },
          persistFinancials,
        });
      } catch (error) {
        if (isPaymentNotSavedError(error)) {
          // The card was charged and its payment is not saved yet: the portion
          // is never a chargeable draft again; its record offers Save payment
          // again and every other portion waits.
          toast.error(error.message, { duration: PAYMENT_NOT_SAVED_TOAST_MS });
          updatePortion(portionId, (current) => ({ ...current, status: 'unsaved' }));
          await unsaved.refresh();
          return;
        }
        if (isPaymentSetAsideError(error)) {
          // The card was charged and recorded set aside: tell the cashier not
          // to charge again, and show the order as it now stands.
          toast.error(error.message, { duration: PAYMENT_SET_ASIDE_TOAST_MS });
          try {
            applySplitStateSnapshot(await fetchLatestSplitState(), { resetDraft: true, mode: activeTab });
          } catch (refreshError) {
            console.warn('[SplitPaymentModal] Split refresh after a set-aside card failed:', refreshError);
          }
          return;
        }
        console.error('[SplitPaymentModal] Terminal card payment failed:', error);
        // C1 (06/10/2026): the portion never stays a card draft that Confirm
        // could book as a manual card for money the terminal refused. Only a
        // proven decline says nothing was charged; any other failure may hide
        // a charge (native then holds the order's unresolved SALE) and keeps
        // its own message.
        restorePortionMethod(portionId, methodBeforeTap);
        toast.error(error instanceof Error && provenCardDeclines.has(error)
          ? t('payment.messages.cardDeclinedNothingCharged', { defaultValue: 'The card was declined. Nothing was charged.' })
          : paymentRefusalMessage(error, t) ?? (error instanceof Error ? error.message : t('splitPayment.cardFailed', { defaultValue: 'Card payment failed' })));
        return;
      }
      if (!isCurrent()) return;
      if (settlement.discountPersistFailed) toast.error(t('splitPayment.discountPersistFailed', { defaultValue: 'Payment recorded, but the discount could not be saved to the order. Review the order total before closing it.' }));
      try {
        if (receiptMode === 'individual') await safePrintSplitReceipt(settlement.paymentId);
        const nextRemaining = round2(Math.max(0, settlement.financials.totalAmount - (alreadyPaidAmount + cardPortion.amount)));
        if (nextRemaining <= 0.01) { await completeAndClose([{ ...cardPortion, status: 'paid', paymentId: settlement.paymentId, transactionRef: settlement.transactionId }], [settlement.paymentId], settlement.financials.totalAmount, cardPortion.amount); return; }
        toast.success(t('splitPayment.portionPaid', { defaultValue: '{{person}} paid successfully', person: cardPortion.label }));
      } catch (error) {
        console.error('[SplitPaymentModal] Split completion failed after payment was recorded:', error);
        toast.error(paymentRefusalMessage(error, t) ?? (error instanceof Error ? error.message : t('splitPayment.failed', 'Split payment failed. Please try again.')));
      }
    } finally {
      // Ends the claim only while nothing was sent under it.
      if (ordinaryOwner) releaseOrdinaryOwnerBeforeSend(ordinaryOwner);
      terminalChargeGuard.release(portionId);
      setIsTerminalChargeInFlight(false);
      if (draft && !orderIdRef.current) void refreshDraftSale();
    }
  }), [supportPayment, activeTab, alreadyPaidAmount, applySplitStateSnapshot, bridge, chargeOptions, collectionScope, completeAndClose, ensureLatestOutstanding, fetchLatestSplitState, getPortion, isOpen, isReconciliationPending, orderFinancials, orderId, ordinaryRefusalText, persistFinancials, platformHeld, processingPortionId, readDraftSale, receiptMode, recordPortionPayment, restorePortionMethod, safePrintSplitReceipt, setPortionMethod, settleOrdinaryTerminalPortion, t, unsaved, unsavedLocked, updatePortion]);

  const saveDraftSale = useCallback(() => {
    if (!draftSale?.recoverable || !draftSale.amountCents) return;
    const amount = round2(draftSale.amountCents / 100);
    const matching = portions.find((portion) => portion.status === 'draft' && Math.round(portion.amount * 100) === draftSale.amountCents);
    if (matching) { void handleTerminalCardPayment(matching.id); return; }
    // No person has that amount: one is added with it, and its Card records the held SALE.
    setPortions((current) => [withCollectionDefaults({ ...createPortion(personLabel(current.length), amount), method: 'card' }), ...current]);
    toast(t('splitPayment.checkoutSalePersonAdded', { defaultValue: 'A person with {{amount}} was added for the card already charged. Press Card on that person to save it.', amount: formatCurrency(amount) }));
  }, [draftSale, handleTerminalCardPayment, personLabel, portions, t, withCollectionDefaults]);

  const handleConfirm = useCallback(async () => supportPayment.run(async () => {
    if (!canConfirm) return;
    const startedEpoch = viewEpoch.current;
    const isCurrent = () => isOpen && viewEpoch.current === startedEpoch;
    const draftPortions = portions.filter((portion) => portion.status === 'draft' && portion.amount > 0.009); if (!draftPortions.length) return;
    // C1 (06/10/2026), defensively behind canConfirm: Confirm books a card
    // portion only as an admitted manual card, never a card the terminal
    // refused or did not charge.
    if (draftPortions.some((portion) => portion.method === 'card' && portion.manualCardFallback !== true)) return;
    const manualCardIds = new Set(draftPortions.filter((portion) => portion.method === 'card').map((portion) => portion.id));
    // Review round 2 P0: Confirm must hold the SAME synchronous guard as the
    // terminal charge. During a Card tap's pre-flight IPC the portion is still
    // 'draft' and canConfirm's state checks pass, so an un-guarded Confirm
    // would record the portion as a manual payment while the terminal flow
    // proceeds to charge the card for it a second time.
    if (!terminalChargeGuard.acquire(CONFIRM_SETTLEMENT_GUARD_ID)) { toast.error(t('splitPayment.cardBusy', { defaultValue: 'Another card payment is already in progress' })); return; }
    // Existing-order guard: claim the order before the first await (a cart with no order has none to claim).
    let ordinaryOwner: OrdinaryCollectionOwner | null = null;
    if (collectionScope !== undefined && orderIdRef.current) {
      const claim = claimOrdinaryCollectionOwner(collectionScope, orderIdRef.current);
      if (!claim.claimed) { terminalChargeGuard.release(CONFIRM_SETTLEMENT_GUARD_ID); toast.error(ordinaryRefusalText(claim.code)); return; }
      ordinaryOwner = claim.owner;
    }
    setIsProcessing(true);
    try {
      const pending = await unsaved.refresh();
      if (pending.length > 0) { toast.error(pendingNotSavedMessage(pending, t, formatCurrency), { duration: PAYMENT_NOT_SAVED_TOAST_MS }); return; }
      if (orderIdRef.current ? (await bridge.payments.getSettlementSnapshot(orderIdRef.current)).unresolvedDirectSale : await readDraftSale()) {
        throw new Error(ordinaryRefusalText('DIRECT_SALE_RECONCILIATION_REQUIRED'));
      }
      if (!isCurrent()) return;
      await ensureLatestOutstanding(round2(draftPortions.reduce((sum, portion) => sum + portion.amount, 0)), activeTab);
      if (!isCurrent()) return;
      let manualAdmission: ManualCardAdmission | null = null;
      if (manualCardIds.size > 0) {
        // Manual card admission is checked again right
        // before it is recorded. A refusal records nothing at all; a definite
        // one (a terminal or a provider is now there) withdraws the offer.
        const admission = await admitManualCard();
        if (!isCurrent()) return;
        if (!admission.admitted) {
          if (admission.reason !== 'unavailable') {
            setPortions((current) => current.map((portion) => (manualCardIds.has(portion.id) && portion.status === 'draft' ? { ...portion, manualCardFallback: false } : portion)));
          }
          toast.error(manualCardRecordRefusalText(t, admission.reason));
          return;
        }
        manualAdmission = admission;
      }
      const portionOrigins = new Map<string, PaymentOrigin>(draftPortions.map((portion) => [portion.id, portion.method === 'card' ? (portion.paymentOrigin || 'manual') : 'manual']));
      const settleDrafts = (onReply?: (raw: unknown, threw: boolean, transactionRef: string | null) => void) => settleDraftPortions(orderFinancials, draftPortions, {
        recordPayment: async (portion) => {
          if (!isCurrent()) throw new Error('The split payment view changed before recording');
          let replied = false;
          const noteReply = onReply && ((raw: unknown, threw: boolean) => { replied = true; onReply(raw, threw, portion.transactionRef ?? null); });
          const origin = portionOrigins.get(portion.id) ?? 'manual';
          // A manual card carries its admission for the admin's review (founder 01/11/2026).
          const metadata = portion.method === 'card' && origin === 'manual' ? manualCardAdmissionMetadata(manualAdmission) : undefined;
          try { return await recordPortionPayment(portion, origin, portion.transactionRef, portion.terminalDeviceId, noteReply, metadata); }
          catch (error) { if (onReply && !replied) onReply(undefined, true, portion.transactionRef ?? null); throw error; }
        },
        persistFinancials,
        onPortionSettled: receiptMode === 'individual' ? async (_portion, paymentId) => { await safePrintSplitReceipt(paymentId); } : undefined,
      });
      const settlement = ordinaryOwner ? await settleOrdinaryDrafts(ordinaryOwner, draftPortions, settleDrafts) : await settleDrafts();
      if (!isCurrent()) return;
      if (settlement.discountPersistFailures.length > 0) toast.error(t('splitPayment.discountPersistFailed', { defaultValue: 'Payment recorded, but the discount could not be saved to the order. Review the order total before closing it.' }));
      const recordedPortions: SplitPortion[] = draftPortions.map((portion, index) => ({ ...portion, status: 'paid', paymentId: settlement.paymentIds[index], paymentOrigin: portionOrigins.get(portion.id) ?? 'manual' }));
      await completeAndClose(recordedPortions, settlement.paymentIds, settlement.financials.totalAmount, recordedPortions.reduce((sum, portion) => sum + portion.amount, 0));
    } catch (error) {
      if (isPaymentNotSavedError(error)) {
        toast.error(error.message, { duration: PAYMENT_NOT_SAVED_TOAST_MS });
        await unsaved.refresh();
        try { applySplitStateSnapshot(await fetchLatestSplitState(), { resetDraft: true, mode: activeTab }); } catch (refreshError) { console.warn('[SplitPaymentModal] Split refresh after a charged payment not saved failed:', refreshError); }
        return;
      }
      console.error('[SplitPaymentModal] Split confirmation failed:', error);
      toast.error(paymentRefusalMessage(error, t) ?? (error instanceof Error ? error.message : t('splitPayment.failed', 'Split payment failed. Please try again.')));
    } finally {
      // Ends the claim only while nothing was sent under it.
      if (ordinaryOwner) releaseOrdinaryOwnerBeforeSend(ordinaryOwner);
      terminalChargeGuard.release(CONFIRM_SETTLEMENT_GUARD_ID);
      setIsProcessing(false);
    }
  }), [supportPayment, activeTab, applySplitStateSnapshot, bridge, canConfirm, collectionScope, completeAndClose, ensureLatestOutstanding, fetchLatestSplitState, isOpen, orderFinancials, orderId, ordinaryRefusalText, persistFinancials, portions, readDraftSale, receiptMode, recordPortionPayment, safePrintSplitReceipt, settleOrdinaryDrafts, t, unsaved]);

  const MethodToggle: React.FC<{ portion: SplitPortion }> = ({ portion }) => {
    const locked = portion.status !== 'draft' || isProcessing || isTerminalChargeInFlight || isReconciliationPending || platformHeld;
    return (
      <div className="split-payment-methods" role="group" aria-label={portion.label}>
        <button
          type="button"
          disabled={locked}
          aria-pressed={portion.method === 'cash'}
          onClick={() => setPortionMethod(portion.id, 'cash')}
          className="split-payment-method"
        >
          <CashHandIcon className="h-3.5 w-3.5" />
          {t('splitPayment.cash', 'Cash')}
        </button>
        <button
          type="button"
          disabled={locked}
          aria-pressed={portion.method === 'card'}
          onClick={() => void handleTerminalCardPayment(portion.id)}
          className="split-payment-method"
        >
          {portion.status === 'processing' ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <CreditCard className="h-3.5 w-3.5" />}
          {t('splitPayment.card', 'Card')}
        </button>
      </div>
    );
  };
  const renderCollectionOwner = (portion: SplitPortion) => {
    if (!collectionMode?.enabled) {
      return null;
    }
    const locked = portion.status !== 'draft' || isProcessing || isTerminalChargeInFlight || isReconciliationPending || platformHeld;
    const showDriverShift = collectionMode.allowDriverShift === true;
    const selectedOwner = portion.collectedBy ?? defaultCollectedBy ?? 'cashier_drawer';
    return (
      <div className="space-y-1">
        <p className="text-[11px] font-semibold text-(--pos-s-muted)">
          {collectionMode.label || t('splitPayment.collectedBy', { defaultValue: 'Collected By' })}
        </p>
        <AnimatePresence initial={false}>

          {collectionMode.description ? (
            <motion.p key="collectionmode-description" {...revealMotion} className="text-xs liquid-glass-modal-text-muted">{collectionMode.description}</motion.p>
          ) : null}

        </AnimatePresence>
        <div className="flex gap-2">
          <button
            type="button"
            disabled={locked}
            onClick={() => setPortionCollectedBy(portion.id, 'cashier_drawer')}
            className={`flex-1 min-h-touch rounded-2xl px-3 py-1.5 text-xs font-medium transition-all ${selectedOwner !== 'driver_shift' ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) shadow-(--pos-s-depth-yellow)' : 'pos-glass-field'} ${locked ? 'cursor-not-allowed opacity-70' : ''}`}
          >
            {t('splitPayment.cashierDrawer', { defaultValue: 'Cashier' })}
          </button>
          {showDriverShift ? (
            <button
              type="button"
              disabled={locked}
              onClick={() => setPortionCollectedBy(portion.id, 'driver_shift')}
              className={`flex-1 min-h-touch rounded-2xl px-3 py-1.5 text-xs font-medium transition-all ${selectedOwner === 'driver_shift' ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) shadow-(--pos-s-depth-yellow)' : 'pos-glass-field'} ${locked ? 'cursor-not-allowed opacity-70' : ''}`}
            >
              {t('splitPayment.driverShift', { defaultValue: 'Driver' })}
            </button>
          ) : null}
        </div>
      </div>
    );
  };
  const renderPortionDetails = (portion: SplitPortion) => {
    // A zero-discount portion has Subtotal == Payable, so the Subtotal/Discount rows are suppressed and only
    // the Payable line shows -- keeps the default by-amount person cards compact enough to clear the fixed
    // footer on first open. The rows return as soon as a discount is applied (discount logic is unchanged).
    const hasDiscount = portion.discountAmount > 0.009;
    return (
    <div className="split-payment-details">
      {hasDiscount && (
        <>
          <div className="flex items-center justify-between text-xs liquid-glass-modal-text-muted">
            <span>{t('modals.orderDetails.subtotal', { defaultValue: 'Subtotal' })}</span>
            <span>{formatCurrency(portion.grossAmount)}</span>
          </div>
          <div className="flex items-center justify-between text-xs text-green-700 dark:text-green-300">
            <span>{t('modals.orderDetails.discount', { defaultValue: 'Discount' })}</span>
            <span>-{formatCurrency(portion.discountAmount)}</span>
          </div>
        </>
      )}
      <div className="split-payment-payable flex items-center justify-between text-sm font-semibold">
        <span>{t('splitPayment.payable', { defaultValue: 'Payable' })}</span>
        <span>{formatCurrency(portion.amount)}</span>
      </div>
      <AnimatePresence initial={false}>

        {portion.status === 'paid' ? (
          <motion.div key="portion-status-paid" {...revealMotion} className="pos-glass-form-card px-3! py-2! text-xs text-emerald-700 dark:text-emerald-200">
            {t('modals.orderDetails.paid', { defaultValue: 'Paid' })} • {t(portion.method === 'card' ? 'modals.orderDetails.card' : 'modals.orderDetails.cash', { defaultValue: portion.method === 'card' ? 'Card' : 'Cash' })}
            {portion.paymentOrigin === 'terminal' ? ` • ${t('splitPayment.terminalApproved', { defaultValue: 'Terminal' })}` : ''}
          </motion.div>
        ) : portion.status === 'processing' ? (
          <motion.div key="portion-processing" {...revealMotion} className="pos-glass-form-card px-3! py-2! text-xs liquid-glass-modal-text">
            {t('splitPayment.waitingForApproval', { defaultValue: 'Waiting for card approval on the payment terminal...' })}
          </motion.div>
        ) : portion.status === 'unsaved' ? (
          <motion.div key="portion-unsaved" {...revealMotion} data-testid={`split-portion-unsaved-${portion.id}`} className="pos-glass-form-card px-3! py-2! text-xs font-semibold text-red-800 dark:text-red-200">
            {t('splitPayment.portionNotSaved', { defaultValue: 'Card charged, payment not saved yet. Do not charge again.' })}
          </motion.div>
        ) : (
          <>
            {renderCollectionOwner(portion)}
            {allowDiscounts && !isDraftView ? (
              <>
                <button
                  type="button"
                  disabled={portion.grossAmount <= 0.009}
                  onClick={() => openDiscountEditor(portion.id)}
                  className="pos-glass-field inline-flex min-h-touch items-center justify-center gap-2 px-4 py-2 text-sm font-semibold disabled:cursor-not-allowed disabled:opacity-55"
                >
                  <BadgePercent className="h-3.5 w-3.5" />
                  {t('splitPayment.discount', { defaultValue: 'Discount' })}
                </button>
                <AnimatePresence initial={false}>

                  {discountEditorPortionId === portion.id ? (
                    <motion.div key="discounteditorportionid-portion-id" {...revealMotion} className="pos-glass-form-card flex items-center gap-2 p-2!">
                      <div className="relative flex-1">
                        <span className="absolute left-3 top-1/2 -translate-y-1/2 text-sm text-(--pos-s-muted)">{currency ?? getStoreCurrency() ?? '—'}</span>
                        <SplitAmountInput
                          amount={Number(discountDraftValue) || 0}
                          label={t('splitPayment.discount', { defaultValue: 'Discount' })}
                          disabled={isProcessing || isTerminalChargeInFlight}
                          onAmountChange={(amount) => setDiscountDraftValue(amount.toFixed(2))}
                        />
                      </div>
                      <button
                        type="button"
                        onClick={() => saveDiscount(portion.id)}
                        className="pos-solid-btn pos-solid-btn--sm"
                      >
                        {t('common.actions.apply', { defaultValue: 'Apply' })}
                      </button>
                      <button
                        type="button"
                        onClick={() => { setDiscountEditorPortionId(null); setDiscountDraftValue(''); }}
                        className="pos-solid-btn pos-solid-btn--sm"
                      >
                        {t('common.actions.cancel', { defaultValue: 'Cancel' })}
                      </button>
                    </motion.div>
                  ) : null}

                </AnimatePresence>
              </>
            ) : null}
            <AnimatePresence initial={false}>

              {portion.method === 'card' && portion.manualCardFallback ? (
                <motion.div key="portion-method-card-portion-manualcardfallback" {...revealMotion}>
                  <PaymentNoticeContent>
                    <div role="status" className="pos-glass-form-card flex items-start gap-2.5 p-3! text-[13px] leading-5 liquid-glass-modal-text [&_svg]:size-[18px] [&_svg]:shrink-0 [&_p]:m-0">
                  <CreditCard aria-hidden="true" />
                  <p>{t('payment.manualCard.portionNotice', { defaultValue: "No card terminal is connected to this till. Take this amount on the shop's own card machine; on confirm it is recorded as a manual card payment." })}</p>
                </div>
                  </PaymentNoticeContent>
                </motion.div>
              ) : null}

            </AnimatePresence>
          </>
        )}

      </AnimatePresence>
    </div>
    );
  };
  const renderByAmountTab = () => (
    <div className="space-y-3">
      <div className="flex gap-2">
        <button type="button" onClick={() => {
          const half = round2(adjustedDue / 2);
          setPortions([createPortion(personLabel(0), half), createPortion(personLabel(1), round2(adjustedDue - half))]);
        }} className="pos-glass-field min-h-touch flex-1 px-4 py-2 text-sm font-medium">
          {t('splitPayment.halfHalf', '50 / 50')}
        </button>
        <button type="button" onClick={() => {
          const third = round2(adjustedDue / 3);
          setPortions([createPortion(personLabel(0), third), createPortion(personLabel(1), third), createPortion(personLabel(2), round2(adjustedDue - third * 2))]);
        }} className="pos-glass-field min-h-touch flex-1 px-4 py-2 text-sm font-medium">
          {t('splitPayment.threeWay', '3-Way Equal')}
        </button>
        <button type="button" onClick={() => setPortions([createPortion(personLabel(0), 0), createPortion(personLabel(1), 0)])}
          className="pos-glass-field min-h-touch flex-1 px-4 py-2 text-sm font-medium">
          {t('splitPayment.custom', 'Custom')}
        </button>
      </div>
      <div className="space-y-3">
        <AnimatePresence initial={false}>
          {portions.map((portion) => (
              <motion.div key={portion.id} {...revealMotion}
                className="pos-glass-form-card px-4! py-3! space-y-2">
                <div className="flex items-center justify-between">
                  <span className="flex items-center gap-2 text-sm font-semibold liquid-glass-modal-text">
                    <Users className="h-4 w-4 text-(--pos-s-muted)" />{portion.label}
                  </span>
                  {portions.length > 2 && portion.status === 'draft' && (
                    <button type="button" onClick={() => removePerson(portion.id)}
                      aria-label={t('splitPayment.removePerson', 'Remove person')}
                      className="pos-icon-btn pos-icon-btn--danger">
                      <Trash2 className="h-4 w-4" />
                    </button>
                  )}
                </div>
                <div className="split-payment-amount-row flex items-center gap-3">
                  <div className="relative min-w-0 flex-1">
                    <span className="absolute left-3 top-1/2 -translate-y-1/2 text-sm font-medium text-(--pos-s-muted)">{currency ?? getStoreCurrency() ?? '—'}</span>
                    <SplitAmountInput amount={portion.grossAmount} label={portion.label}
                      disabled={portion.status !== 'draft' || isProcessing || isTerminalChargeInFlight}
                      onAmountChange={(amount) => updatePortionGrossAmount(portion.id, amount)} />
                  </div>
                  <MethodToggle portion={portion} />
                </div>
                {renderPortionDetails(portion)}
              </motion.div>
            ))}
        </AnimatePresence>
      </div>
      <button type="button" onClick={addPerson} disabled={Boolean(processingPortionId) || isProcessing || isTerminalChargeInFlight}
        className="pos-solid-btn pos-solid-btn--sm w-full gap-2">
        <Plus className="h-4 w-4" />{t('splitPayment.addPerson', 'Add Person')}
      </button>
    </div>
  );
  const renderByItemsTab = () => {
    const unassignedCount = availableItems.filter(
      (item) => itemAssignments[Number(item.itemIndex ?? 0)] === undefined,
    ).length;
    return (
      <div className="split-payment-items-grid grid grid-cols-2 gap-4">
        <div className="space-y-3">
          <h4 className="mb-2 flex items-center gap-1.5 text-xs font-semibold text-(--pos-s-muted)">
            <ShoppingCart className="h-3.5 w-3.5" />
            {t("splitPayment.orderItems", "Order Items")}
          </h4>
          {availableItems.map((item) => {
            const itemIndex = Number(item.itemIndex ?? 0);
            const assignedTo = itemAssignments[itemIndex];
            const assignedPortion = portions.find(
              (portion) => portion.id === assignedTo,
            );
            return (
              <div
                key={itemIndex}
                className="pos-glass-form-card p-2.5!"
              >
                <div className="mb-1.5 flex items-center justify-between">
                  <span className="flex-1 truncate text-sm font-medium liquid-glass-modal-text">
                    {item.quantity > 1 && (
                      <span className="mr-1 text-(--pos-s-muted)">
                        {item.quantity}x
                      </span>
                    )}
                    {item.name}
                  </span>
                  <span className="ml-2 whitespace-nowrap text-sm font-semibold text-emerald-500 dark:text-emerald-400">
                    {formatCurrency(item.totalPrice)}
                  </span>
                </div>
                <div className="space-y-1.5">
                  <button
                    type="button"
                    aria-expanded={openAssignmentItemIndex === itemIndex}
                    onClick={() =>
                      setOpenAssignmentItemIndex((current) =>
                        current === itemIndex ? null : itemIndex,
                      )
                    }
                    className="pos-glass-field min-h-touch flex w-full items-center justify-between gap-2 px-3 py-2.5 text-sm"
                  >
                    <span
                      className={`truncate ${assignedPortion ? "liquid-glass-modal-text" : "liquid-glass-modal-text-muted"}`}
                    >
                      {assignedPortion?.label ||
                        t("splitPayment.unassigned", "-- Unassigned --")}
                    </span>
                    <ChevronDown
                      className={`h-3.5 w-3.5 liquid-glass-modal-text-muted transition-transform ${openAssignmentItemIndex === itemIndex ? "rotate-180" : ""}`}
                    />
                  </button>
                  {openAssignmentItemIndex === itemIndex && (
                    <div className="pos-glass-form-card space-y-1 p-1!">
                      <button
                        type="button"
                        aria-pressed={!assignedTo}
                        onClick={() => assignItem(itemIndex, null)}
                        className={`min-h-touch w-full rounded-xl px-3 py-2 text-left text-xs transition-colors ${!assignedTo ? "bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg) shadow-(--pos-s-depth-card) active:shadow-(--pos-s-depth-press)" : "pos-glass-tap-card"}`}
                      >
                        {t("splitPayment.unassigned", "-- Unassigned --")}
                      </button>
                      {portions
                        .filter((portion) => portion.status !== "paid")
                        .map((portion) => (
                          <button
                            key={portion.id}
                            type="button"
                            aria-pressed={assignedTo === portion.id}
                            onClick={() => assignItem(itemIndex, portion.id)}
                            className={`min-h-touch w-full rounded-xl px-3 py-2 text-left text-xs transition-colors ${assignedTo === portion.id ? "bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg) shadow-(--pos-s-depth-card) active:shadow-(--pos-s-depth-press)" : "pos-glass-tap-card"}`}
                          >
                            {portion.label}
                          </button>
                        ))}
                    </div>
                  )}
                </div>
              </div>
            );
          })}
          <AnimatePresence initial={false}>

            {availableItems.length === 0 && (
              <motion.div key="splitnone" {...revealMotion} className="pos-glass-form-card p-2! text-center">
                <span className="text-xs font-medium text-emerald-500 dark:text-emerald-400">
                  {t("splitPayment.allItemsPaid", {
                    defaultValue:
                      "All remaining balance has already been allocated to previous item payments",
                  })}
                </span>
              </motion.div>
            )}

          </AnimatePresence>
          <AnimatePresence initial={false}>

            {availableItems.length > 0 && unassignedCount > 0 && (
              <motion.div key="splitleft" {...revealMotion} className="pos-glass-form-card p-2! text-center">
                <span className="text-xs font-medium text-amber-500 dark:text-amber-400">
                  {t("splitPayment.unassignedWarning", {
                    count: unassignedCount,
                  })}
                </span>
              </motion.div>
            )}

          </AnimatePresence>
        </div>
        <div className="space-y-3">
          <h4 className="mb-2 flex items-center gap-1.5 text-xs font-semibold text-(--pos-s-muted)">
            <Users className="h-3.5 w-3.5" />
            {t("splitPayment.people", "People")}
          </h4>
          {portions.map((portion) => (
            <div
              key={portion.id}
              className="pos-glass-form-card space-y-2 p-2.5!"
            >
              <div className="flex items-center justify-between">
                <span className="text-sm font-semibold liquid-glass-modal-text">
                  {portion.label}
                </span>
                {portions.length > 2 && portion.status === "draft" && (
                  <button
                    type="button"
                    onClick={() => removePerson(portion.id)}
                    aria-label={t("splitPayment.removePerson", "Remove person")}
                    className="pos-icon-btn pos-icon-btn--danger"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </button>
                )}
              </div>
              {isEmptyByItemsPortion(portion) ? (
                <>
                  <p className="split-payment-empty text-xs">
                    {t("splitPayment.noItems", "No items assigned")}
                  </p>
                  <div className="flex items-center justify-between">
                    <span className="text-sm font-bold text-emerald-500 dark:text-emerald-400">
                      {formatCurrency(portion.amount)}
                    </span>
                    <MethodToggle portion={portion} />
                  </div>
                </>
              ) : (
                <>
                  <AnimatePresence initial={false}>

                    {portion.items.length > 0 ? (
                      <ul className="space-y-0.5">
                        {portion.items.map((item) => (
                          <li
                            key={`${portion.id}-${item.itemIndex}`}
                            className="flex justify-between text-xs liquid-glass-modal-text-muted"
                          >
                            <span className="truncate">
                              {item.quantity > 1 && `${item.quantity}x `}
                              {item.name}
                            </span>
                            <span className="ml-1 whitespace-nowrap">
                              {formatCurrency(item.totalPrice)}
                            </span>
                          </li>
                        ))}
                      </ul>
                    ) : (
                      <motion.p key="portion-items-length-0-alternative" {...revealMotion} className="split-payment-empty text-xs">
                        {t("splitPayment.noItems", "No items assigned")}
                      </motion.p>
                    )}

                  </AnimatePresence>
                  <div className="pt-3">
                    <div className="mb-2 flex items-center justify-between">
                      <span className="text-sm font-bold text-emerald-500 dark:text-emerald-400">
                        {formatCurrency(portion.amount)}
                      </span>
                      <MethodToggle portion={portion} />
                    </div>
                    {renderPortionDetails(portion)}
                  </div>
                </>
              )}
            </div>
          ))}
          <button
            type="button"
            onClick={addPerson}
            disabled={
              Boolean(processingPortionId) ||
              isProcessing ||
              isTerminalChargeInFlight
            }
            className="pos-solid-btn pos-solid-btn--sm w-full gap-2"
          >
            <Plus className="h-3.5 w-3.5" />
            {t("splitPayment.addPerson", "Add Person")}
          </button>
        </div>
      </div>
    );
  };
  const footer = (
    <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-3 bg-(--pos-s-surface) px-6 pb-5 pt-2">
      <div className="flex gap-2">
        <button
          type="button"
          onClick={() => setReceiptMode("combined")}
          className={`min-h-touch rounded-2xl px-3 py-1.5 text-xs font-medium transition-all ${receiptMode === "combined" ? "border-(--pos-s-sel-bg) bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) split-payment-segment-selected" : "pos-glass-field"}`}
        >
          {t("splitPayment.receiptCombined", "All Together")}
        </button>
        <button
          type="button"
          onClick={() => setReceiptMode("individual")}
          className={`min-h-touch rounded-2xl px-3 py-1.5 text-xs font-medium transition-all ${receiptMode === "individual" ? "border-(--pos-s-sel-bg) bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) split-payment-segment-selected" : "pos-glass-field"}`}
        >
          {t("splitPayment.receiptIndividual", "Separate")}
        </button>
      </div>
      <div className="split-payment-summary text-xs">
        {alreadyPaidAmount > 0 && (
          <span className="liquid-glass-modal-text-muted">
            {t("splitPayment.alreadyPaid", "Already Paid")}:{" "}
            <span className="font-bold text-emerald-700 dark:text-emerald-400">
              {formatCurrency(alreadyPaidAmount)}
            </span>
          </span>
        )}
        {activeDiscountTotal > 0 && (
          <span className="liquid-glass-modal-text-muted">
            {t("modals.orderDetails.discount", { defaultValue: "Discount" })}:{" "}
            <span className="font-bold text-green-700 dark:text-green-300">
              -{formatCurrency(activeDiscountTotal)}
            </span>
          </span>
        )}
        <span className="liquid-glass-modal-text-muted">
          {t("splitPayment.outstanding", "Due")}:{" "}
          <span className="font-bold liquid-glass-modal-text">
            {formatCurrency(persistedOutstanding)}
          </span>
        </span>
        <span className="liquid-glass-modal-text-muted">
          {t("splitPayment.total", "Total")}:{" "}
          <span className="font-bold liquid-glass-modal-text">
            {formatCurrency(orderFinancials.totalAmount)}
          </span>
        </span>
        <span className="liquid-glass-modal-text-muted">
          {t("splitPayment.assigned", "Assigned")}:{" "}
          <span className="font-bold text-emerald-700 dark:text-emerald-400">
            {formatCurrency(assignedDraftAmount)}
          </span>
        </span>
        {pendingTip > 0 && (
          <span className="liquid-glass-modal-text-muted" data-testid="split-tip-row">
            {t("splitPayment.tip", "Tip")}:{" "}
            <span className="font-bold liquid-glass-modal-text">{formatCurrency(pendingTip)}</span>
            {activeTab !== "by-items" && (
              <span> · {t("splitPayment.tipWithFirstPortion", "goes with the first payment that covers it")}</span>
            )}
          </span>
        )}
        <span className="liquid-glass-modal-text-muted">
          {t("splitPayment.remaining", "Remaining")}:{" "}
          <span
            className={`font-bold ${Math.abs(remaining) < 0.01 ? "text-emerald-700 dark:text-emerald-400" : "text-amber-700 dark:text-amber-400"}`}
          >
            {formatCurrency(remaining)}
          </span>
        </span>
      </div>
      <button
        type="button"
        onClick={handleConfirm}
        disabled={!canConfirm}
        className="split-payment-confirm"
      >
        {isProcessing ? (
          <>
            <Loader2 className="h-4 w-4 animate-spin" />
            {t("splitPayment.processing", "Processing...")}
          </>
        ) : (
          <>
            <Check className="h-4 w-4" />
            {t("splitPayment.confirm", "Confirm Split")}
          </>
        )}
      </button>
    </div>
  );
  return (
    <>
      <LiquidGlassModal
        isOpen={isOpen}
        onClose={onClose}
        title={t("splitPayment.title", "Split Payment")}
        size="xl"
        className="split-payment-modal max-w-4xl! max-h-[96vh]! [&>.liquid-glass-modal-header]:border-b-0!"
        closeMode="request"
        closeDisabled={isCloseLocked}
        closeOnBackdrop={false}
        closeOnEscape={!isCloseLocked}
        footer={footer}
        contentClassName="flex min-h-0 flex-col overflow-hidden px-6! py-3!"
      >
          <div
            className="relative flex min-h-0 flex-1 flex-col space-y-3"
            aria-busy={isReconciliationPending}
            inert={isReconciliationPending ? true : undefined}
          >
            <AnimatePresence initial={false}>

              {isReconciliationPending && (
                <motion.div key="isreconciliationpending" {...revealMotion} className="pos-glass-form-card absolute inset-0 z-50 flex items-center justify-center backdrop-blur-sm">
                  <Loader2 className="h-8 w-8 animate-spin text-emerald-600 dark:text-emerald-300" />
                </motion.div>
              )}

            </AnimatePresence>
          <PlatformHeldPaymentNotice
            notice={platformHeldNotice}
            showBlockedAction
            className="shrink-0"
          />
          <AnimatePresence initial={false}>

            {draftSale ? (
              <motion.div key="draftsale" {...revealMotion} role="alert" data-testid="split-checkout-sale" className="pos-glass-form-card flex items-start gap-2.5 p-3! text-[13px] leading-5 liquid-glass-modal-text [&_svg]:size-[18px] [&_svg]:shrink-0 [&_p]:m-0 shrink-0">
                <CreditCard aria-hidden="true" />
                <div className="min-w-0 flex-1 space-y-2">
                  <p>{draftSale.recoverable
                    ? t('splitPayment.checkoutSaleHeld', { defaultValue: 'A card payment of {{amount}} was already charged for this order and is not saved yet. Save it as this order\'s payment; do not charge the card again.', amount: formatCurrency((draftSale.amountCents ?? 0) / 100) })
                    : t('splitPayment.checkoutSaleUnknown', { defaultValue: 'The card terminal did not answer for {{amount}}. Check the terminal\'s last transaction before taking another payment. This order cannot be left until the card is checked.', amount: formatCurrency((draftSale.amountCents ?? 0) / 100) })}</p>
                  {draftSale.recoverable ? (
                    <button type="button" className="pos-solid-btn pos-solid-btn--sm" disabled={isTerminalChargeInFlight || isProcessing} onClick={saveDraftSale}>
                      {t('splitPayment.saveCardPayment', 'Save card payment')}
                    </button>
                  ) : (
                    <button type="button" className="pos-solid-btn pos-solid-btn--sm" onClick={() => void refreshDraftSale()}>
                      {t('splitPayment.checkAgain', 'Check again')}
                    </button>
                  )}
                </div>
              </motion.div>
            ) : null}

          </AnimatePresence>
          <UnsavedChargedPaymentBanner
            payments={unsaved.payments}
            onSaveAgain={async () => supportPayment.run(async () => {
              await unsaved.saveAgain();
              try { applySplitStateSnapshot(await fetchLatestSplitState(), { resetDraft: true, mode: activeTab }); } catch (refreshError) { console.warn('[SplitPaymentModal] Split refresh after Save payment again failed:', refreshError); }
            })}
            isSaving={unsaved.isSaving}
            className="shrink-0"
          />
          <div className="split-payment-total shrink-0">
            <p className="mb-0.5 text-sm liquid-glass-modal-text-muted">
              {t("splitPayment.orderTotal", "Order Total")}
            </p>
            <p className="text-2xl font-bold tracking-tight text-emerald-500 dark:text-emerald-400">
              {formatCurrency(orderFinancials.totalAmount)}
            </p>
            <AnimatePresence initial={false}>

              {alreadyPaidAmount > 0 && (
                <motion.p key="alreadypaidamount-0" {...revealMotion} className="mt-2 text-sm liquid-glass-modal-text-muted">
                  {t("splitPayment.alreadyPaidSummary", {
                    defaultValue: "Already paid {{paid}}. Remaining due {{due}}",
                    paid: formatCurrency(alreadyPaidAmount),
                    due: formatCurrency(persistedOutstanding),
                  })}
                </motion.p>
              )}

            </AnimatePresence>
          </div>
          <AnimatePresence initial={false}>

            {isInitializing ? (
              <motion.div key="isinitializing" {...revealMotion} className="pos-glass-form-card flex shrink-0 items-center gap-3">
                <Loader2 className="h-5 w-5 animate-spin liquid-glass-modal-text-muted" />
                <div>
                  <h3 className="font-semibold liquid-glass-modal-text">
                    {t("splitPayment.loading", "Loading split payment")}
                  </h3>
                  <p className="text-sm liquid-glass-modal-text-muted">
                    {t("splitPayment.loadingHint", {
                      defaultValue:
                        "Checking existing split payments and paid items...",
                    })}
                  </p>
                </div>
              </motion.div>
            ) : (
              <>
                <div className="flex shrink-0 gap-2">
                  <button
                    type="button"
                    onClick={() => setActiveTab("by-amount")}
                    className={`flex flex-1 min-h-touch items-center justify-center gap-2 rounded-2xl py-2 text-sm font-medium transition-all ${activeTab === "by-amount" ? "bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) shadow-xs split-payment-segment-selected" : "pos-glass-field"}`}
                  >
                    <Split className="h-4 w-4" />
                    {t("splitPayment.byAmount", "By Amount")}
                  </button>
                  <button
                    type="button"
                    onClick={() => setActiveTab("by-items")}
                    className={`flex flex-1 min-h-touch items-center justify-center gap-2 rounded-2xl py-2 text-sm font-medium transition-all ${activeTab === "by-items" ? "bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) shadow-xs split-payment-segment-selected" : "pos-glass-field"}`}
                  >
                    <ShoppingCart className="h-4 w-4" />
                    {t("splitPayment.byItems", "By Items")}
                  </button>
                </div>
                <div className="min-h-0 flex-1 overflow-y-auto scrollbar-hide pb-24 scroll-pb-24">
                  {activeTab === "by-amount"
                    ? renderByAmountTab()
                    : renderByItemsTab()}
                </div>
              </>
            )}

          </AnimatePresence>
        </div>
      </LiquidGlassModal>
      {paymentPrintPromptModal}
    </>
  );
};
