import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import React, { useState, useCallback, useMemo, useEffect } from 'react';
import { useI18n } from '../../contexts/i18n-context';
import toast from 'react-hot-toast';
import type { Order } from '../../types/orders';
import { formatCurrency, formatDate, formatTime } from '../../utils/format';
import { localizeKioskContextName, normalizeOrderTypeForDisplay, resolveOrderDisplayTitle } from '../../utils/orderDisplay';
import { Package, User, MapPin, CreditCard, Clock, Printer, X, Check, XCircle, Tag, Ban } from 'lucide-react';
import { getBridge } from '../../../lib';
import { calculateSubtotalFromItems } from './order-math';
import { readPrintedVatAmount } from '../../utils/printedVat';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { formatCompactOrderNumberForDisplay } from '../../utils/orderNumberUtils';
import { hasIncompleteWoltOrderDetails, woltOrderReference } from '../../../../../shared/platforms/wolt-order-presentation';
import { isKioskOriginOrder } from '../../../../../shared/order-approval';
import { formatDeliveryAddress, readDeliveryText } from '../../../../../shared/utils/delivery-address-display';
import { getPluginColor, getPluginName, isExternalPlugin } from '../../utils/plugin-icons';
import {
  BOX_CLOSURE_CANCELLATION_REASONS,
  BOX_REJECTION_REASONS,
  boxDecisionFailureMessageKey,
  boxRejectionReasonLabelKey,
  classifyBoxDecisionFailure,
  isBoxDecisionClosed,
  isBoxManualCheckRequired,
  isBoxOrder,
  isBoxRejectionReason,
  readBoxDisplayItems,
} from './box-order-decision';
import type { BoxDisplayItem, BoxRejectionReason } from './box-order-decision';
import { INCOMING_ORDER_APPROVAL_MARKER_ATTR } from '../../services/incomingOrderAlert';
import { observeQueuedPrintJob, printQueueReasonText } from '../printing/PrintQueuePanel';
import { usePrepTimePicker } from '../../hooks/usePrepTimePicker';
import { useOrderStore } from '../../hooks/useOrderStore';
import { CashHandIcon } from '../icons/PaymentMethodIcons';

interface OrderApprovalPanelProps {
  order: Order;
  /**
   * Approves the order. `false`: it was not approved (the caller already
   * told the operator why), so the panel stays open and reports no success.
   * The panel announces a success itself, once.
   */
  onApprove: (orderId: string, estimatedTime?: number) => Promise<boolean | void>;
  /**
   * Declines the order. `false`: it was not declined (the caller already
   * told the operator why), so the panel stays open and reports no success.
   */
  onDecline: (orderId: string, reason: string) => Promise<boolean | void>;
  /**
   * Asked when Decline is pressed, before the reason (founder rule 30/09 and
   * 01/10/2026: a refusal comes before any reason or PIN). `false`: the till
   * refuses to decline it (the caller already told the operator why), so
   * no reason is asked.
   */
  onBeforeDecline?: (orderId: string) => Promise<boolean>;
  onClose: () => void;
  viewOnly?: boolean;
  /**
   * Lets the operator close a pending order's panel (X, backdrop, Escape)
   * without deciding. Never while an approve or decline is in flight.
   */
  dismissible?: boolean;
  /** Opens the decline step as soon as the panel mounts. */
  initialDeclineOpen?: boolean;
}

const ESTIMATED_TIME_OPTIONS = [15, 20, 25, 30, 45, 60];
const DEFAULT_ESTIMATED_TIME = 20;
const DECLINE_REASON_MAX_LENGTH = 500;
const KIOSK_ORDER_NUMBER_PATTERN = /^#?[A-Za-z]+-[A-Za-z0-9]{1,16}-\d{8}-\d{6}-\d+$/;
const KIOSK_SHORT_ORDER_NUMBER_PATTERN = /^#?K[A-Za-z]*-\d+$/i;

function readFiniteNumber(value: unknown): number | null {
  if (typeof value === 'number') {
    return Number.isFinite(value) ? value : null;
  }

  if (typeof value === 'string' && value.trim()) {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : null;
  }

  return null;
}

function resolveOrderTotalAmount(order: unknown, fallback: number): number {
  const record = (order ?? {}) as Record<string, unknown>;
  const cents =
    readFiniteNumber(record.total_amount_cents) ??
    readFiniteNumber(record.totalAmountCents);
  if (cents !== null) {
    return cents / 100;
  }

  return (
    readFiniteNumber(record.total_amount) ??
    readFiniteNumber(record.totalAmount) ??
    fallback
  );
}

function isKioskOrderNumber(orderNumber: string): boolean {
  return (
    KIOSK_ORDER_NUMBER_PATTERN.test(orderNumber) ||
    KIOSK_SHORT_ORDER_NUMBER_PATTERN.test(orderNumber)
  );
}

/**
 * Safely parses items from JSON string format.
 * Handles parsing errors gracefully.
 * Requirements: 2.6
 *
 * @param items - Items that may be a JSON string or array
 * @returns Parsed array of items
 */
function parseItemsFromJson(items: any): any[] {
  if (!items) return [];

  // If already an array, return as-is
  if (Array.isArray(items)) return items;

  // If it's a string, try to parse as JSON
  if (typeof items === 'string') {
    try {
      const parsed = JSON.parse(items);
      if (Array.isArray(parsed)) return parsed;
      console.warn('[OrderApprovalPanel] Parsed JSON is not an array:', typeof parsed);
      return [];
    } catch (e) {
      console.warn('[OrderApprovalPanel] Failed to parse items JSON:', items, e);
      return [];
    }
  }

  console.warn('[OrderApprovalPanel] Items is not an array or string:', typeof items);
  return [];
}

function getOrderItemsCandidate(order: Order | any): any {
  return order?.items ?? order?.order_items ?? order?.orderItems;
}

function flattenCustomizationInput(customizations: any): any[] {
  if (!customizations) return [];
  if (Array.isArray(customizations)) return customizations;
  if (typeof customizations !== 'object') return [];

  const groupedCandidates = [
    customizations.added,
    customizations.selected,
    customizations.ingredients,
    customizations.items,
  ].filter(Array.isArray);

  const added = groupedCandidates.flat();
  const removed = Array.isArray(customizations.removed)
    ? customizations.removed.map((entry: any) => {
        if (typeof entry === 'string') {
          return { name: entry, isWithout: true };
        }
        return { ...entry, isWithout: true };
      })
    : [];

  if (added.length > 0 || removed.length > 0) {
    return [...added, ...removed];
  }

  return Object.values(customizations).flatMap((value: any) => (
    Array.isArray(value) ? value : [value]
  ));
}

function parseMetadataCandidate(value: unknown): Record<string, any> | null {
  if (!value) return null;
  if (typeof value === 'string') {
    try {
      const parsed = JSON.parse(value);
      return parsed && typeof parsed === 'object' && !Array.isArray(parsed)
        ? parsed as Record<string, any>
        : null;
    } catch {
      return null;
    }
  }
  return typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, any>
    : null;
}

function resolveKioskMetadata(order: Order | any): Record<string, any> | null {
  const metadata = parseMetadataCandidate(order?.ghost_metadata ?? order?.ghostMetadata);
  const kiosk = metadata?.kiosk;
  return kiosk && typeof kiosk === 'object' && !Array.isArray(kiosk)
    ? kiosk as Record<string, any>
    : null;
}

function resolveFoodDeliveryMetadata(order: Order | any): Record<string, any> | null {
  const metadata = parseMetadataCandidate(order?.ghost_metadata ?? order?.ghostMetadata);
  const foodDelivery = metadata?.food_delivery;
  return foodDelivery && typeof foodDelivery === 'object' && !Array.isArray(foodDelivery)
    ? foodDelivery as Record<string, any>
    : null;
}

function resolveRequestedPaymentMethod(order: Order | any): 'cash' | 'card' | 'online' | 'room_charge' | null {
  const kioskMetadata = resolveKioskMetadata(order);
  // Platform orders: the local orders.payment_method column no longer exists
  // and the derived method stays 'pending' until a payment row lands, so the
  // classified method travels in ghost_metadata.food_delivery instead.
  const foodDeliveryMetadata = resolveFoodDeliveryMetadata(order);
  if (foodDeliveryMetadata?.prepaid === true) {
    return 'online';
  }
  const candidates = [
    foodDeliveryMetadata?.payment_method,
    order?.payment_method,
    order?.paymentMethod,
    kioskMetadata?.payment_method,
    kioskMetadata?.paymentMethod,
  ];

  for (const candidate of candidates) {
    const normalized = String(candidate ?? '').trim().toLowerCase();
    if (normalized === 'cash' || normalized === 'card' || normalized === 'online' || normalized === 'room_charge') {
      return normalized;
    }
  }

  return null;
}

interface OrderItemsLookup {
  items: any[];
  /** The order's local DB copy, when it was read on the way (newer than the prop). */
  localCopy: Record<string, unknown> | null;
}

/**
 * Fetches order items with a clear fallback chain:
 * 1. Try local order items first
 * 2. Then local DB fetch
 * 3. Then Supabase fetch
 *
 * Requirements: 2.1, 2.5, 2.6
 *
 * @param order - The order object
 * @returns Promise resolving to the order items and the local DB copy read
 */
async function fetchOrderItems(order: Order): Promise<OrderItemsLookup> {
  // 1. Check local order first - handle JSON string format
  const localItems = getOrderItemsCandidate(order);
  const parsedLocalItems = parseItemsFromJson(localItems);

  if (parsedLocalItems.length > 0) {
    console.log('[OrderApprovalPanel] Using local order items:', parsedLocalItems.length);
    return { items: parsedLocalItems, localCopy: null };
  }

  // Need to fetch from backend
  if (!order.id || typeof window === 'undefined') {
    console.log('[OrderApprovalPanel] Cannot fetch items - no order ID or not in browser');
    return { items: [], localCopy: null };
  }

  const bridge = getBridge();
  let localCopy: Record<string, unknown> | null = null;

  // 2. Fetch from local DB by order ID
  try {
    console.log('[OrderApprovalPanel] Fetching from local DB for order:', order.id);
    const response: any = await bridge.orders.getById(order.id);
    const fetchedOrder = response?.data || response;

    if (fetchedOrder && typeof fetchedOrder === 'object') {
      localCopy = fetchedOrder as Record<string, unknown>;
      const dbItems = parseItemsFromJson(getOrderItemsCandidate(fetchedOrder));
      if (dbItems.length > 0) {
        console.log('[OrderApprovalPanel] Fetched items from local DB:', dbItems.length);
        return { items: dbItems, localCopy };
      }
    }
  } catch (e) {
    console.warn('[OrderApprovalPanel] Local DB fetch failed:', e);
  }

  // 3. Fetch from Supabase using supabase_id
  try {
    const supabaseId = order.supabase_id || order.supabaseId || order.id;
    console.log('[OrderApprovalPanel] Fetching from Supabase for order:', supabaseId);

    const response: any = await bridge.orders.fetchItemsFromSupabase(supabaseId);
    const itemsResult = response?.data || response;

    if (Array.isArray(itemsResult) && itemsResult.length > 0) {
      console.log('[OrderApprovalPanel] Fetched items from Supabase:', itemsResult.length);
      return { items: itemsResult, localCopy };
    }
  } catch (e) {
    console.warn('[OrderApprovalPanel] Supabase fetch failed:', e);
  }

  console.log('[OrderApprovalPanel] No items found after all fetch attempts');
  return { items: [], localCopy };
}

/**
 * The order store's last error, or null when it cannot be read. Its approve /
 * decline keep the native refusal there (`details.error`) and only answer
 * false to the screen.
 */
function readOrderStoreError(): unknown {
  try {
    return typeof useOrderStore.getState === 'function' ? useOrderStore.getState().error : null;
  } catch {
    return null;
  }
}

/**
 * The provider's lines of a BOX order that has no order items: a pending BOX
 * order gets them only once BOX confirms the accept. Read from the newest copy
 * of the order; display only, never items, totals, prints or kitchen work.
 */
function resolveBoxDisplayItems(order: unknown, localCopy: unknown): BoxDisplayItem[] {
  if (!isBoxOrder(order)) return [];
  const fromLocalCopy = readBoxDisplayItems(localCopy);
  return fromLocalCopy.length > 0 ? fromLocalCopy : readBoxDisplayItems(order);
}

function hasBoxDisplayItems(order: unknown, localCopy: unknown): boolean {
  return resolveBoxDisplayItems(order, localCopy).length > 0;
}

const isCancelledStatus = (status: unknown): boolean =>
  ['cancelled', 'canceled'].includes(String(status ?? '').toLowerCase());

/**
 * Staff close a pending BOX order whose decision the server closed: a plain
 * local cancel through the order store and the native status command, which
 * never calls BOX (the server takes it as a local close). The store accepts it
 * only once ITS copy carries the closed decision, so it re-reads the local
 * orders first when it does not yet. Already cancelled (BOX closed it as not
 * accepted meanwhile): nothing is left to do.
 */
async function closeBoxOrderWithClosedDecision(orderId: string): Promise<boolean> {
  const storeCopy = () => {
    const state = useOrderStore.getState();
    return [...state.orders, ...state.pendingExternalOrders].find((entry) => entry.id === orderId);
  };
  let copy = storeCopy();
  if (copy && !isBoxDecisionClosed(copy)) {
    await useOrderStore.getState().silentRefresh();
    copy = storeCopy();
  }
  if (copy && isCancelledStatus(copy.status)) {
    return true;
  }
  return useOrderStore.getState().updateOrderStatus(orderId, 'cancelled', {
    cancellationReason: BOX_CLOSURE_CANCELLATION_REASONS.manual_check_closed,
  });
}

/**
 * The "sent as" line under a translated BOX reason. Only the Greek value is
 * marked `lang="el"`, so assistive tech reads the rest in the UI language.
 */
function renderBoxReasonSentAs(line: string, value: string): React.ReactNode {
  const valueIndex = line.indexOf(value);
  if (valueIndex < 0) {
    return <span lang="el">{line}</span>;
  }
  return (
    <>
      {line.slice(0, valueIndex)}
      <span lang="el">{value}</span>
      {line.slice(valueIndex + value.length)}
    </>
  );
}

export function OrderApprovalPanel({
  order,
  onApprove,
  onDecline,
  onBeforeDecline,
  onClose,
  viewOnly = false,
  dismissible = false,
  initialDeclineOpen = false,
}: OrderApprovalPanelProps) {
  const bridge = getBridge();
  const { t } = useI18n();
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  // What staff picked; null keeps the default (20′, or less inside the
  // platform's pickup window — see usePrepTimePicker).
  const [pickedTime, setPickedTime] = useState<number | null>(null);
  const [isApproving, setIsApproving] = useState(false);
  const [isDeclining, setIsDeclining] = useState(false);
  const [isCheckingDecline, setIsCheckingDecline] = useState(false);
  const [showDeclineModal, setShowDeclineModal] = useState(initialDeclineOpen && !viewOnly);
  const [declineReason, setDeclineReason] = useState('');
  // BOX only accepts its own Greek reasons, so a BOX decline is a choice from
  // that list instead of free text. Never carried over to another order.
  const [selectedBoxReason, setSelectedBoxReason] = useState<BoxRejectionReason | null>(null);
  const [isPrinting, setIsPrinting] = useState(false);
  const [isLoadingItems, setIsLoadingItems] = useState(false);
  const [itemsLoadError, setItemsLoadError] = useState<string | null>(null);
  const [isClosingOrder, setIsClosingOrder] = useState(false);
  // The order's local DB copy read while looking for its items. A pending BOX
  // order has none until BOX confirms the accept, so this copy is always read
  // for it, and it may already carry the server's closed decision.
  const [localCopy, setLocalCopy] = useState<Record<string, unknown> | null>(null);
  const isBox = isBoxOrder(order);
  // The server closed this BOX decision (BOX expired or refused it, or the
  // outcome is unknown and staff check it with BOX): no accept, decline or
  // prep time any more, only closing the order here, without any BOX call.
  const isBoxDecisionClosedHere =
    isBox &&
    !viewOnly &&
    String(order.status ?? '').toLowerCase() === 'pending' &&
    (isBoxDecisionClosed(order) || isBoxDecisionClosed(localCopy));
  const isBoxManualCheck =
    isBoxDecisionClosedHere && (isBoxManualCheckRequired(order) || isBoxManualCheckRequired(localCopy));
  const isBusy = isApproving || isDeclining || isCheckingDecline || isClosingOrder;
  // Nothing is left to decide on a closed BOX decision, so its panel can be
  // dismissed like a dismissible one.
  const canClose = viewOnly || ((dismissible || isBoxDecisionClosedHere) && !isBusy);
  const showCloseButton = viewOnly || dismissible || isBoxDecisionClosedHere;

  useEffect(() => {
    setSelectedBoxReason(null);
  }, [order.id]);

  // Tells the app-shell incoming-order alert that this order's approval is
  // on screen (it hit-tests these marked elements). A view-only panel cannot
  // accept anything, so it carries no marker.
  const approvalMarker = viewOnly
    ? {}
    : { [INCOMING_ORDER_APPROVAL_MARKER_ATTR]: order.id };

  // Normalize fields to handle different shapes
  const rawOrderNumber = order.order_number || order.orderNumber || '';
  const orderType = normalizeOrderTypeForDisplay(
    (order.order_type || order.orderType || '').toString(),
  );
  const customerName = localizeKioskContextName(resolveOrderDisplayTitle({
    orderType,
    customerName: order.customer_name || order.customerName || '',
    pickupLabel: t('orders.type.pickup', { defaultValue: 'Pickup' }),
    fallbackLabel: t('orderApprovalPanel.guestCustomer', { defaultValue: 'Guest' }),
  }), (number) => String(t('roomsView.roomTitle', { number, defaultValue: `Room ${number}` })));
  const customerPhone = order.customer_phone || order.customerPhone || '';
  const createdAtRaw = order.created_at || order.createdAt;
  const orderNumber = woltOrderReference(order) ?? formatCompactOrderNumberForDisplay(
    order.display_order_number || order.displayOrderNumber || rawOrderNumber, createdAtRaw,
  );
  const isKioskOrder = isKioskOriginOrder(order) || isKioskOrderNumber(rawOrderNumber.trim());
  const createdAt = createdAtRaw ? new Date(createdAtRaw) : null;
  // Platform identity: bridge payloads are camelCase, admin API is snake_case.
  const orderAsRecord = order as unknown as Record<string, unknown>;
  const rawPlatform = order.plugin || order.platform
    || (typeof orderAsRecord['order_plugin'] === 'string' ? (orderAsRecord['order_plugin'] as string) : '');
  const orderPlatform = rawPlatform && isExternalPlugin(rawPlatform) ? rawPlatform : null;
  const externalOrderId = (['external_plugin_order_id', 'externalPluginOrderId', 'external_platform_order_id', 'externalPlatformOrderId']
    .map((key) => orderAsRecord[key])
    .find((value): value is string => typeof value === 'string' && value.trim().length > 0)) ?? null;
  const orderDeliveryAddress = formatDeliveryAddress(
    readDeliveryText(order.delivery_address, order.deliveryAddress, order.address),
    readDeliveryText(order.delivery_city, order.deliveryCity),
    readDeliveryText(order.delivery_postal_code, order.deliveryPostalCode),
  );
  // An order's location is one snapshot. Never fill its missing components
  // from a customer's default, especially for an external provider order.
  const canUseCustomerAddress = orderType === 'delivery'
    && !orderPlatform && !externalOrderId && !isBox && !orderDeliveryAddress;
  const [customerAddress, setCustomerAddress] = React.useState<{
    orderId: string;
    phone: string;
    address: string;
  } | null>(null);
  const deliveryAddress = orderDeliveryAddress || (
    canUseCustomerAddress && customerAddress?.orderId === order.id && customerAddress.phone === customerPhone
      ? customerAddress.address
      : ''
  );
  const [fullOrder, setFullOrder] = React.useState<Order>(order);
  // Riders and staff match platform orders by the platform's short code
  // (efood: a 4-digit number), not our long internal order number.
  const platformShortCode = orderPlatform
    ? String(resolveFoodDeliveryMetadata(order)?.short_code ?? '').trim() || null
    : null;
  const headerOrderNumber = platformShortCode ?? orderNumber;
  // The platform's pickup window, when its own fleet delivers: the longer
  // times are locked and the most it takes is offered (shared with Android).
  const { picker: prepTimePicker, minutesToSend } = usePrepTimePicker({
    ghostMetadata: isBox ? null : orderAsRecord['ghost_metadata'] ?? orderAsRecord['ghostMetadata'],
    options: ESTIMATED_TIME_OPTIONS,
    defaultMinutes: DEFAULT_ESTIMATED_TIME,
    selected: pickedTime,
  });
  const estimatedTime = prepTimePicker.selected;
  const pickupWindowPlatform = orderPlatform ? getPluginName(orderPlatform) : '';
  const pickupWindowLabel = prepTimePicker.maxMinutes === null
    ? null
    : prepTimePicker.passed
      ? t('orderApprovalPanel.pickupWindowPassed', {
        platform: pickupWindowPlatform,
        min: prepTimePicker.selected,
        defaultValue: "{{platform}}'s latest pickup time has passed: {{min}}′ will be sent.",
      })
      : prepTimePicker.providerEstimateMinutes === null
        ? t('orderApprovalPanel.pickupWindowNoEstimate', {
          platform: pickupWindowPlatform,
          max: prepTimePicker.maxMinutes,
          defaultValue: '{{platform}}: up to {{max}}′',
        })
        : t('orderApprovalPanel.pickupWindow', {
          platform: pickupWindowPlatform,
          estimate: prepTimePicker.providerEstimateMinutes,
          max: prepTimePicker.maxMinutes,
          defaultValue: '{{platform}}: {{estimate}}′ · up to {{max}}′',
        });

  // Additional delivery fields (snake_case from normalized data)
  const deliveryFloor = order.delivery_floor || '';
  const deliveryNotes = order.delivery_notes || '';
  const nameOnRinger = order.name_on_ringer || '';
  const requestedPaymentMethod = resolveRequestedPaymentMethod(fullOrder || order);
  const incompleteWolt = hasIncompleteWoltOrderDetails(fullOrder || order);
  // Platform cash = cash on delivery: the rider hands off on this line, so it
  // must carry the exact amount to collect.
  const isPlatformCashOnDelivery = requestedPaymentMethod === 'cash' && Boolean(orderPlatform);
  // THE-437: who ends up with the cash decides what the store must do. With
  // the platform's own rider the platform banks it — the till never sees it.
  const codCollectedByPlatform =
    isPlatformCashOnDelivery &&
    String(resolveFoodDeliveryMetadata(fullOrder || order)?.delivery_provider ?? '')
      .trim()
      .toLowerCase() === 'platform_delivery';
  const collectAmountLabel = formatCurrency(resolveOrderTotalAmount(fullOrder || order, 0));
  const paymentMethodLabel = incompleteWolt ? '—' : requestedPaymentMethod === 'cash'
    ? (isPlatformCashOnDelivery
        ? t('orderApprovalPanel.paymentCashOnDelivery', { defaultValue: 'Cash on delivery' })
        : t('orderApprovalPanel.paymentCash', { defaultValue: 'Cash' }))
    : requestedPaymentMethod === 'card'
      ? t('orderApprovalPanel.paymentCard', { defaultValue: 'Card' })
      : requestedPaymentMethod === 'online'
        ? t('orderApprovalPanel.paymentOnline', { defaultValue: 'Paid online' })
        : requestedPaymentMethod === 'room_charge'
          // Hotel simulation #43: the guest chose «charge to my room» on the room's QR kiosk.
          ? t('modals.payment.roomChargeLabel', { defaultValue: 'Charge to room' })
          : t('orderApprovalPanel.paymentPending', { defaultValue: 'Pending' });
  const paymentMethodDescription = incompleteWolt ? t('woltOrder.missingDetails') : requestedPaymentMethod === 'cash'
    ? (codCollectedByPlatform
        ? t('orderApprovalPanel.paymentCashOnDeliveryPlatformDescription', {
            defaultValue: "The platform's rider collects {{amount}} — the platform settles it to you by bank.",
            amount: collectAmountLabel,
          })
        : isPlatformCashOnDelivery
        ? t('orderApprovalPanel.paymentCashOnDeliveryDescription', {
            defaultValue: 'Collect {{amount}} from the customer at handoff.',
            amount: collectAmountLabel,
          })
        : t('orderApprovalPanel.paymentCashDescription', { defaultValue: 'Customer selected cash payment at the linked terminal.' }))
    : requestedPaymentMethod === 'card'
      ? t('orderApprovalPanel.paymentCardDescription', { defaultValue: 'Customer selected card payment at the linked terminal.' })
      : requestedPaymentMethod === 'online'
        ? t('orderApprovalPanel.paymentOnlineDescription', { defaultValue: 'The platform already collected the payment — do not charge again.' })
        : requestedPaymentMethod === 'room_charge'
          ? t('orderApprovalPanel.paymentRoomChargeDescription', { defaultValue: "Approving adds it to the room's bill. Do not collect at the door." })
          : t('orderApprovalPanel.paymentPendingDescription', { defaultValue: 'Payment method is not available yet.' });

  // Fetch full order details if items are missing
  // Requirements: 2.1, 2.5, 2.6
  React.useEffect(() => {
    const loadOrderItems = async () => {
      // Check if items are missing or empty using the parse function
      const currentItems = parseItemsFromJson(getOrderItemsCandidate(order));

      if (currentItems.length > 0) {
        // Items already present, update fullOrder
        setFullOrder({ ...order, items: currentItems });
        return;
      }

      // Need to fetch items
      setIsLoadingItems(true);
      setItemsLoadError(null);

      try {
        const { items, localCopy: readCopy } = await fetchOrderItems(order);
        if (readCopy) setLocalCopy(readCopy);
        if (items.length > 0) {
          setFullOrder({ ...order, items });
        } else if (!hasBoxDisplayItems(order, readCopy)) {
          setItemsLoadError(t('orderApprovalPanel.noItems', { defaultValue: 'No items found' }));
        }
      } catch (e) {
        console.error('[OrderApprovalPanel] Failed to load order items:', e);
        setItemsLoadError(t('orderApprovalPanel.loadItemsFailed', { defaultValue: 'Failed to load items' }));
      } finally {
        setIsLoadingItems(false);
      }
    };

    loadOrderItems();
  }, [order.id, t]);

  React.useEffect(() => {
    setCustomerAddress(null);
    if (!canUseCustomerAddress || !customerPhone || typeof window === 'undefined') return;
    let active = true;
    (async () => {
      try {
        const customer: any = await getBridge().customers.lookupByPhone(String(customerPhone));
        if (!active || !customer) return;
        const addr: any = Array.isArray(customer.addresses) && customer.addresses.length > 0
          ? (customer.addresses.find((a: any) => a.is_default) || customer.addresses[0])
          : null;
        if (addr) {
          setCustomerAddress({
            orderId: order.id,
            phone: customerPhone,
            address: formatDeliveryAddress(addr.street, addr.city, addr.postal_code),
          });
        }
      } catch {}
    })();
    return () => { active = false; };
  }, [canUseCustomerAddress, order.id, customerPhone]);

  /**
   * Retry loading items when user clicks retry button
   * Requirements: 2.5
   */
  const handleRetryLoadItems = useCallback(async () => {
    setIsLoadingItems(true);
    setItemsLoadError(null);

    try {
      const { items, localCopy: readCopy } = await fetchOrderItems(order);
      if (readCopy) setLocalCopy(readCopy);
      if (items.length > 0) {
        setFullOrder({ ...order, items });
      } else if (!hasBoxDisplayItems(order, readCopy)) {
        setItemsLoadError(t('orderApprovalPanel.noItems', { defaultValue: 'No items found' }));
      }
    } catch (e) {
      console.error('[OrderApprovalPanel] Retry failed:', e);
      setItemsLoadError(t('orderApprovalPanel.loadItemsFailed', { defaultValue: 'Failed to load items' }));
    } finally {
      setIsLoadingItems(false);
    }
  }, [order, t]);

  // A BOX order without order items (pending until BOX confirms the accept)
  // shows the provider's lines instead: display only, so no subtotal is
  // derived from them and the total stays the order's own.
  const canonicalItemCount = useMemo(
    () => parseItemsFromJson(getOrderItemsCandidate(fullOrder || order)).length,
    [fullOrder, order],
  );
  const boxDisplayItems = useMemo(
    () => (canonicalItemCount > 0 ? [] : resolveBoxDisplayItems(order, localCopy)),
    [canonicalItemCount, order, localCopy],
  );
  const showsBoxDisplayItems = boxDisplayItems.length > 0;

  /**
   * Normalizes order items for display.
   * Extracts customizations/ingredients as sub-items with prices.
   * Requirements: 2.1, 2.2
   */
  const normalizedItems = useMemo(() => {
    // Use fullOrder which may have been fetched with complete data
    const orderToUse = fullOrder || order;

    // Parse items using the helper function
    const items = parseItemsFromJson(getOrderItemsCandidate(orderToUse));

    console.log('[OrderApprovalPanel] Normalizing items:', items.length);

    // Deduplicate items by id to prevent showing duplicates
    const seenIds = new Set<string>();
    const uniqueItems = items.filter((item: any) => {
      const itemId = item.id || item.menu_item_id || `${item.name}-${item.quantity}-${item.price}`;
      if (seenIds.has(itemId)) {
        console.log('[OrderApprovalPanel] Filtering duplicate item:', itemId);
        return false;
      }
      seenIds.add(itemId);
      return true;
    });

    console.log('[OrderApprovalPanel] Unique items after dedup:', uniqueItems.length);

    // The provider's lines are each their own line: never deduplicated.
    const lines: any[] = uniqueItems.length > 0 ? uniqueItems : boxDisplayItems;

    return lines.map((item: any) => {
      // Extract customizations/ingredients - handle both array and object formats
      // Requirements: 2.2 - Display customizations as sub-items with prices
      let customizationsList: { name: string; price: number; isWithout?: boolean; isLittle?: boolean; categoryName?: string }[] = [];
      const rawCustomizations = item.customizations || item.modifiers || item.ingredients || item.selectedIngredients;

      // Helper to extract price from ingredient object - check all possible price fields
      const extractPrice = (c: any): number => {
        const parsePrice = (val: any): number => {
          if (val === null || val === undefined) return 0;
          const num = typeof val === 'string' ? parseFloat(val) : Number(val);
          return isNaN(num) ? 0 : num;
        };

        // Check ingredient object first (most common structure from Supabase)
        if (c.ingredient) {
          const ing = c.ingredient;
          const pickupPrice = parsePrice(ing.pickup_price);
          const deliveryPrice = parsePrice(ing.delivery_price);
          const price = parsePrice(ing.price);
          const basePrice = parsePrice(ing.base_price);

          if (pickupPrice > 0) return pickupPrice;
          if (deliveryPrice > 0) return deliveryPrice;
          if (price > 0) return price;
          if (basePrice > 0) return basePrice;
        }

        // Check direct price fields on the customization object
        const directPickup = parsePrice(c.pickup_price);
        const directDelivery = parsePrice(c.delivery_price);
        const directPrice = parsePrice(c.price);
        const additionalPrice = parsePrice(c.additionalPrice);
        const extraPrice = parsePrice(c.extra_price);
        const directBase = parsePrice(c.base_price);

        if (directPickup > 0) return directPickup;
        if (directDelivery > 0) return directDelivery;
        if (directPrice > 0) return directPrice;
        if (additionalPrice > 0) return additionalPrice;
        if (extraPrice > 0) return extraPrice;
        if (directBase > 0) return directBase;

        return 0;
      };

      // Helper to extract name from customization object
      const extractName = (c: any): string => {
        if (c.ingredient?.name) return c.ingredient.name;
        if (c.ingredient?.name_en) return c.ingredient.name_en;
        if (c.ingredient?.name_el) return c.ingredient.name_el;
        if (c.name) return c.name;
        if (c.name_en) return c.name_en;
        if (c.name_el) return c.name_el;
        if (c.optionName) return c.optionName;
        if (c.label) return c.label;
        return 'Unknown';
      };

      // Helper to extract category name from customization
      const extractCategoryName = (c: any): string | undefined => {
        return c.ingredient?.category_name || c.category_name || c.categoryName || c.group_name || c.groupName || undefined;
      };

      // Helper to check if item is "without" (removed)
      const isWithoutItem = (c: any): boolean => {
        return c.isWithout === true || c.is_without === true || c.without === true;
      };
      const isLittleItem = (c: any): boolean => {
        return c.isLittle === true || c.is_little === true || c.little === true;
      };

      const resolveCategoryPath = (rawItem: any): string | null => {
        const explicitPath =
          (typeof rawItem?.category_path === 'string' && rawItem.category_path.trim()) ||
          (typeof rawItem?.categoryPath === 'string' && rawItem.categoryPath.trim()) ||
          '';
        if (explicitPath) {
          const [primary] = explicitPath.split('>');
          const normalizedPrimary = typeof primary === 'string' ? primary.trim() : '';
          if (normalizedPrimary) return normalizedPrimary;
          return explicitPath;
        }

        const category =
          rawItem?.categoryName ||
          rawItem?.category_name ||
          rawItem?.category?.name ||
          rawItem?.menu_item?.category_name ||
          rawItem?.menu_item?.categoryName ||
          '';
        const normalizedCategory = typeof category === 'string' ? category.trim() : '';
        if (normalizedCategory) return normalizedCategory;

        const fallbackSubcategory =
          rawItem?.subcategory_name ||
          rawItem?.subcategoryName ||
          rawItem?.sub_category_name ||
          rawItem?.subCategoryName ||
          '';
        const normalizedSubcategory =
          typeof fallbackSubcategory === 'string' ? fallbackSubcategory.trim() : '';
        return normalizedSubcategory || null;
      };

      const customizationEntries = flattenCustomizationInput(rawCustomizations);
      customizationsList = customizationEntries
        .filter((c: any) => c && (c.ingredient || c.name || c.name_en || c.name_el || c.customizationId))
        .map((c: any) => ({
          name: extractName(c),
          price: extractPrice(c),
          isWithout: isWithoutItem(c),
          isLittle: isLittleItem(c),
          categoryName: extractCategoryName(c)
        }));

      // Get item price - prefer unit_price, then price
      const unitPrice = typeof item.unit_price === 'number' ? item.unit_price :
                        typeof item.price === 'number' ? item.price : 0;

      const itemNotes = [
        item.special_instructions,
        item.specialInstructions,
        item.notes,
        item.instructions
      ]
        .map((value: any) => (typeof value === 'string' ? value.trim() : ''))
        .filter((value: string) => Boolean(value))
        .filter(
          (value: string, index: number, array: string[]) =>
            array.findIndex((existing: string) => existing.toLowerCase() === value.toLowerCase()) === index
        )
        .join(' | ');

      return {
        name: item.name || item.menu_item_name || item.menuItemName || item.title || item.product_name || 'Item',
        quantity: item.quantity || 1,
        price: unitPrice,
        total_price: item.total_price || item.totalPrice || (unitPrice * (item.quantity || 1)),
        special_instructions: itemNotes || undefined,
        customizations: customizationsList,
        categoryName: item.categoryName || item.category_name || null, // Main category (e.g., "Crepes")
        categoryPath: resolveCategoryPath(item),
      };
    });
  }, [fullOrder, order, boxDisplayItems, t]);

  // Calculate subtotal from items using total_price values
  // Requirements: 2.3, 6.1, 6.3
  const subtotal = useMemo(() => {
    if (showsBoxDisplayItems) return 0;
    return calculateSubtotalFromItems(normalizedItems.map(item => ({
      total_price: item.total_price,
      unit_price: item.price,
      quantity: item.quantity
    })));
  }, [normalizedItems, showsBoxDisplayItems]);
  // The VAT the order's slip prints (founder rule 21/10/2026), as every till
  // screen shows it: the stored VAT only when a fiscal plugin or the owner's
  // «VAT on receipts» switch prints it. The Z always totals the stored VAT.
  const taxAmount = readPrintedVatAmount(fullOrder || order);
  const deliveryFee = order.deliveryFee ?? 0;
  const discountAmount = order.discount_amount || 0;
  const discountPercentage = order.discount_percentage || 0;
  const totalAmount = resolveOrderTotalAmount(fullOrder || order, subtotal);

  /**
   * What staff read after a failed BOX accept / decline: the server may have
   * closed the decision (BOX_DECISION_CLOSED / _EXPIRED / _REFUSED) or left it
   * to a check with BOX (BOX_DECISION_MANUAL_CHECK); only an ordinary failure
   * says to retry while the order is pending. The callers answer false or
   * throw a bare error, so the native refusal is read from the order store's
   * error, when the store set it during this decision.
   */
  const boxDecisionFailureMessage = useCallback((error: unknown, storeErrorBefore: unknown): string => {
    const storeError = readOrderStoreError();
    const freshStoreError = storeError !== storeErrorBefore ? storeError : null;
    return t(boxDecisionFailureMessageKey(classifyBoxDecisionFailure(error, freshStoreError)));
  }, [t]);

  const handleApprove = useCallback(async () => {
    if (!estimatedTime) {
      toast.error(t('orderApprovalPanel.selectTime'));
      return;
    }
    setIsApproving(true);
    const storeErrorBefore = isBox ? readOrderStoreError() : null;
    try {
      // Read the window again now: the most the platform takes keeps shrinking.
      const approved = await onApprove(order.id, isBox ? estimatedTime : minutesToSend());
      // Not approved: the caller said why, and the order stays open here.
      // Never "Approved" next to that message (round 3 item DR4).
      if (approved === false) return;
      toast.success(t('orderApprovalPanel.approved'));
      onClose();
    } catch (error) {
      toast.error(isBox ? boxDecisionFailureMessage(error, storeErrorBefore) : t('orderApprovalPanel.approveFailed'));
    } finally {
      setIsApproving(false);
    }
  }, [isBox, order.id, estimatedTime, minutesToSend, onApprove, onClose, boxDecisionFailureMessage, t]);

  const handleDecline = useCallback(async () => {
    let reasonToSend: string;
    if (isBox) {
      // Sent verbatim: BOX rejects anything but its exact Greek enum value.
      if (!isBoxRejectionReason(selectedBoxReason)) {
        toast.error(t('boxOrder.reasonRequired', { defaultValue: 'Choose a reason to decline this BOX order.' }));
        return;
      }
      reasonToSend = selectedBoxReason;
    } else {
      const trimmedReason = declineReason.trim();
      if (!trimmedReason) {
        toast.error(t('orderApprovalPanel.reasonRequired'));
        return;
      }
      reasonToSend = trimmedReason;
    }
    setIsDeclining(true);
    const storeErrorBefore = isBox ? readOrderStoreError() : null;
    try {
      const declined = await onDecline(order.id, reasonToSend);
      // Not declined (refused, or it failed): the caller said why, and the
      // order stays open here. Never "Declined" next to that message.
      if (declined === false) return;
      toast.success(t('orderApprovalPanel.declined'));
      onClose();
    } catch (error) {
      toast.error(isBox ? boxDecisionFailureMessage(error, storeErrorBefore) : t('orderApprovalPanel.declineFailed'));
    } finally {
      setIsDeclining(false);
      setShowDeclineModal(false);
    }
  }, [isBox, selectedBoxReason, order.id, declineReason, onDecline, onClose, boxDecisionFailureMessage, t]);

  const handleCloseBoxOrder = useCallback(async () => {
    setIsClosingOrder(true);
    try {
      if (!(await closeBoxOrderWithClosedDecision(order.id))) {
        toast.error(t('boxOrder.closeOrderFailed', {
          defaultValue: 'The order could not be closed. Check the connection and try again.',
        }));
        return;
      }
      onClose();
    } catch (error) {
      console.warn('[OrderApprovalPanel] Closing the BOX order failed:', error);
      toast.error(t('boxOrder.closeOrderFailed', {
        defaultValue: 'The order could not be closed. Check the connection and try again.',
      }));
    } finally {
      setIsClosingOrder(false);
    }
  }, [order.id, onClose, t]);

  // Founder rule (30/09 and 01/10/2026): an order the till refuses to
  // decline (money was taken on it, or it is labelled paid with no payment
  // record here) is refused BEFORE the reason is asked. A check that cannot
  // run asks the reason anyway: the till refuses the decline itself too.
  const openDeclineModal = useCallback(async () => {
    setSelectedBoxReason(null);
    if (!onBeforeDecline) {
      setShowDeclineModal(true);
      return;
    }
    setIsCheckingDecline(true);
    try {
      if (await onBeforeDecline(order.id)) {
        setShowDeclineModal(true);
      }
    } catch (error) {
      console.warn('[OrderApprovalPanel] The decline check failed; the till checks again:', error);
      setShowDeclineModal(true);
    } finally {
      setIsCheckingDecline(false);
    }
  }, [onBeforeDecline, order.id]);

  const handlePrint = useCallback(async () => {
    console.log('[OrderApprovalPanel] Print button clicked, order ID:', order.id);
    setIsPrinting(true);
    try {
      const printType = order.order_type === 'delivery' ? 'delivery' : 'customer';
      console.log('[OrderApprovalPanel] Calling bridge.payments.printReceipt with order ID:', order.id);
      const result = await bridge.payments.printReceipt(order.id, printType);
      console.log('[OrderApprovalPanel] printReceipt result:', result);
      if (result?.success === false) {
        throw new Error(result.error || 'Print command returned failure');
      }
      if (result?.skipped) {
        // #9: receipt printing is disabled for this action — nothing was enqueued,
        // so don't claim a successful print.
        toast(
          t('orderApprovalPanel.printSkipped', {
            defaultValue: 'Receipt printing is turned off for this action.',
          }),
          { icon: 'ℹ️' },
        );
      } else if (result?.duplicate) {
        // #9: enqueue de-duped against an existing pending/printing job, so nothing
        // new was sent. Tell the operator instead of claiming a fresh reprint.
        toast(
          t('orderApprovalPanel.printAlreadyQueued', {
            defaultValue: 'This receipt is already queued or printing — not reprinted.',
          }),
          { icon: 'ℹ️' },
        );
      } else {
        // The reply only says the job is queued: read what the queue did with
        // it before naming an outcome, as the dashboard does (review
        // 06/10/2026; this panel said "printed" for a job that never printed).
        const jobId = typeof (result as any)?.jobId === 'string' ? (result as any).jobId : null;
        const outcome = jobId
          ? await observeQueuedPrintJob(bridge.printer.listJobs, jobId)
          : { kind: 'queued' as const };
        if (outcome.kind === 'sent') {
          toast.success(t('orderApprovalPanel.printSent', { defaultValue: 'Receipt sent to the printer.' }));
        } else if (outcome.kind === 'waiting') {
          toast(
            t('orderApprovalPanel.printWaitingForItems', {
              defaultValue:
                "Not printed yet: this order's items have not arrived from the delivery platform. The receipt prints by itself once they do.",
            }),
            { duration: 8000 },
          );
        } else if (outcome.kind === 'not_printed') {
          toast.error(
            printQueueReasonText(outcome.reasonCode, (key, defaultValue) => t(key, { defaultValue })) ??
              t('orderApprovalPanel.printNotPrinted', {
                defaultValue: 'The receipt was not printed. Check the print queue in Settings > Print Queue.',
              }),
            { duration: 8000 },
          );
        } else {
          toast(
            t('orderApprovalPanel.printQueued', {
              defaultValue: 'Receipt queued but not printed yet. Check the print queue if it does not come out.',
            }),
          );
        }
      }
    } catch (error) {
      console.error('[OrderApprovalPanel] Print error:', error);
      toast.error(t('orderApprovalPanel.printFailed') || 'Failed to print receipt');
    } finally {
      setIsPrinting(false);
    }
  }, [bridge.payments, bridge.printer, order.id, order.order_type, t]);


  const getOrderTypeLabel = (type: string) => {
    switch (type?.toLowerCase()) {
      case 'delivery': return t('orderDashboard.delivery', { defaultValue: 'Delivery' });
      case 'pickup': return t('orderDashboard.pickup', { defaultValue: 'Pickup' });
      case 'dine-in': return t('orderDashboard.dineIn', { defaultValue: 'Dine In' });
      // Hotel simulation #43: the badge read the raw «ROOM_SERVICE».
      case 'room_service': return t('orders.type.roomService', { defaultValue: 'Room service' });
      case 'service': return t('orders.type.service', { defaultValue: 'Services' });
      default: return type;
    }
  };

  const getStatusTextColor = (status: string) => {
    switch (status?.toLowerCase()) {
      case 'pending': return 'text-yellow-600 dark:text-yellow-400';
      case 'processing': return 'text-blue-600 dark:text-blue-400';
      case 'completed': return 'text-green-600 dark:text-green-400';
      case 'cancelled': return 'text-red-600 dark:text-red-400';
      default: return 'text-gray-600 dark:text-gray-400';
    }
  };

  return (
    <>
      <LiquidGlassModal
        isOpen
        onClose={canClose ? onClose : () => undefined}
        closeOnBackdrop={canClose}
        closeOnEscape={canClose}
        size="lg"
        className="max-h-[88vh]! max-w-3xl!"
        contentClassName="px-5 py-4 sm:px-6"
        ariaLabel={t('orderApprovalPanel.reviewOrder', { defaultValue: 'Review incoming order' })}
        header={(
          <div
            {...approvalMarker}
            className="shrink-0 px-5 py-4 sm:px-6"
          >
            <div className="flex items-start justify-between gap-4">
              <div className="min-w-0">
                <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                  <span className={`text-xs font-bold uppercase tracking-wide ${getStatusTextColor(order.status)}`}>
                    {t(`orders.status.${order.status}`, { defaultValue: order.status || 'Pending' })}
                  </span>
                  <span className="text-xs font-semibold uppercase tracking-wide liquid-glass-modal-text-muted">
                    {getOrderTypeLabel(orderType)}
                  </span>
                  <span className="text-xs font-semibold uppercase tracking-wide liquid-glass-modal-text-muted">
                    {paymentMethodLabel}
                  </span>
                  {orderPlatform && (
                    <span className="inline-flex items-center gap-1.5 text-xs font-bold uppercase tracking-wide text-(--pos-s-fg)">
                      <span
                        aria-hidden="true"
                        className="h-2.5 w-2.5 shrink-0 rounded-full"
                        style={{ backgroundColor: getPluginColor(orderPlatform) }}
                      />
                      {getPluginName(orderPlatform)}
                      {externalOrderId ? ` · ${externalOrderId}` : ''}
                    </span>
                  )}
                </div>
                <h2
                  id={`order-approval-title-${order.id}`}
                  className="mt-3 truncate text-2xl font-bold liquid-glass-modal-text"
                >
                  {isKioskOrder
                    ? t('orderApprovalPanel.kioskOrderNumber', {
                        number: headerOrderNumber,
                        defaultValue: `Order ${headerOrderNumber}`,
                      })
                    : t('orderApprovalPanel.orderNumber', {
                        number: headerOrderNumber,
                        defaultValue: `Order #${headerOrderNumber}`,
                      })}
                </h2>
                {createdAt && (
                  <p className="mt-1 text-sm liquid-glass-modal-text-muted">
                    {t('orderApprovalPanel.receivedAt', {
                      defaultValue: 'Received {{time}}',
                      time: `${formatDate(createdAt)} ${formatTime(createdAt, { hour: '2-digit', minute: '2-digit' })}`,
                    })}
                  </p>
                )}
              </div>
              <div className="text-right">
                <p className="text-xs font-bold uppercase tracking-wider liquid-glass-modal-text-muted">
                  {t('orderApprovalPanel.total', { defaultValue: 'Total' })}
                </p>
                <p className="text-3xl font-black liquid-glass-modal-text">
                  {incompleteWolt ? '—' : formatCurrency(totalAmount)}
                </p>
              </div>
              {showCloseButton ? (
                <button
                  type="button"
                  onClick={onClose}
                  disabled={!canClose}
                  className="liquid-glass-modal-close shrink-0"
                  aria-label={t('common.actions.close')}
                >
                  <X className="h-5 w-5" aria-hidden="true" />
                </button>
              ) : null}
            </div>
          </div>
        )}
        footer={(
          <div className="shrink-0 space-y-3 px-6 pb-5 pt-2">
            {isBoxDecisionClosedHere ? (
              <>
                <div
                  role="status"
                  data-testid="box-decision-closed"
                  className="pos-glass-form-card px-4! py-3!"
                >
                  {isBoxManualCheck ? (
                    <>
                      <p className="text-sm font-bold text-amber-700 dark:text-amber-300">
                        {t('boxOrder.manualCheckTitle', { defaultValue: 'Check this order with BOX' })}
                      </p>
                      <p className="mt-1 text-sm liquid-glass-modal-text">
                        {t('boxOrder.manualCheck', {
                          defaultValue: 'BOX did not confirm this order in time and may still have accepted it. Check with BOX before you prepare it or close it here.',
                        })}
                      </p>
                    </>
                  ) : (
                    <p className="text-sm font-semibold liquid-glass-modal-text">
                      {t('boxOrder.decisionClosed', {
                        defaultValue: 'BOX has closed this order. It can no longer be accepted or declined here.',
                      })}
                    </p>
                  )}
                </div>
                <button
                  type="button"
                  data-testid="box-close-order"
                  onClick={() => {
                    void handleCloseBoxOrder();
                  }}
                  disabled={isClosingOrder}
                  className="pos-solid-btn pos-solid-btn--md pos-solid-btn--danger pos-raised--tint [--pos-tint:#ef4444] min-h-13 w-full gap-2"
                >
                  <Ban className="h-4 w-4" />
                  {isClosingOrder
                    ? t('boxOrder.closingOrder', { defaultValue: 'Closing…' })
                    : t('boxOrder.closeOrder', { defaultValue: 'Close order' })}
                </button>
              </>
            ) : !viewOnly ? (
              <>
                <div className="flex flex-col gap-2 lg:flex-row lg:items-center">
                  <div className="flex flex-col gap-1 lg:w-48">
                    <div className="flex items-center gap-2 text-sm font-bold uppercase tracking-wider liquid-glass-modal-text-muted">
                      <Clock className="h-4 w-4" />
                      {t('orderApprovalPanel.estimatedTimeShort', { defaultValue: 'Prep time' })}
                    </div>
                    {pickupWindowLabel ? (
                      <p
                        data-testid="order-approval-pickup-window"
                        className="text-xs font-semibold text-(--pos-s-warn)"
                      >
                        {pickupWindowLabel}
                      </p>
                    ) : null}
                  </div>
                  <div
                    className="grid flex-1 gap-2"
                    style={{ gridTemplateColumns: `repeat(${prepTimePicker.choices.length}, minmax(0, 1fr))` }}
                  >
                    {prepTimePicker.choices.map(({ minutes: time, disabled, isMax }) => (
                      <button
                        key={time}
                        type="button"
                        onClick={() => setPickedTime(time)}
                        disabled={disabled}
                        data-testid={`order-approval-prep-${time}`}
                        className={`inline-flex min-h-11 flex-col items-center justify-center rounded-xl px-2 py-2 text-sm font-bold ${
                          estimatedTime === time ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)' : 'pos-glass-field'
                        }`}
                        aria-pressed={estimatedTime === time}
                      >
                        {time}{t('common.units.minutesShort', { defaultValue: 'm' })}
                        {isMax && !disabled ? (
                          <span className="block text-[0.65rem] font-semibold leading-none">
                            {t('orderApprovalPanel.maxChoice', { defaultValue: 'max' })}
                          </span>
                        ) : null}
                      </button>
                    ))}
                  </div>
                </div>
                <div className="grid grid-cols-[minmax(0,1fr)_minmax(8rem,0.45fr)] gap-3">
                  <button
                    type="button"
                    onClick={handleApprove}
                    disabled={isApproving || isDeclining || isCheckingDecline}
                    className="pos-solid-btn pos-solid-btn--md pos-solid-btn--primary pos-raised--tint [--pos-tint:var(--pos-s-yellow)] min-h-13 gap-2"
                  >
                    <Check className="h-4 w-4" />
                    {isApproving ? t('orderApprovalPanel.approving', { defaultValue: 'Approving...' }) : t('orderApprovalPanel.approveButton', { defaultValue: 'Approve' })}
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      void openDeclineModal();
                    }}
                    disabled={isApproving || isDeclining || isCheckingDecline}
                    className="pos-solid-btn pos-solid-btn--md pos-solid-btn--danger pos-raised--tint [--pos-tint:#ef4444] min-h-13 gap-2"
                  >
                    <XCircle className="h-4 w-4" />
                    {t('orderApprovalPanel.declineButton', { defaultValue: 'Decline' })}
                  </button>
                </div>
              </>
            ) : (
              <div className="grid grid-cols-2 gap-3">
                <button
                  type="button"
                  onClick={handlePrint}
                  disabled={isPrinting}
                  className="pos-solid-btn pos-solid-btn--md w-full gap-2"
                >
                  <Printer className="h-4 w-4" />
                  {isPrinting ? t('orderApprovalPanel.printing', { defaultValue: 'Printing...' }) : t('orderApprovalPanel.printReceipt', { defaultValue: 'Print receipt' })}
                </button>
                <button
                  type="button"
                  onClick={onClose}
                  className="pos-solid-btn pos-solid-btn--md w-full gap-2"
                >
                  {t('common.actions.close', { defaultValue: 'Close' })}
                </button>
              </div>
            )}
          </div>
        )}
      >
        <div className="space-y-3">
          <div className="grid gap-3 md:grid-cols-[minmax(0,1.1fr)_minmax(0,0.9fr)]">
            <section className="pos-glass-form-card">
              <div className="flex items-center gap-3">
                <User className="h-5 w-5 shrink-0 text-(--pos-s-muted)" aria-hidden="true" />
                <div className="min-w-0">
                  <p className="text-xs font-bold uppercase tracking-wider liquid-glass-modal-text-muted">
                    {t('orderApprovalPanel.name', { defaultValue: 'Customer' })}
                  </p>
                  <p className="truncate text-base font-bold liquid-glass-modal-text">
                    {customerName}
                  </p>
                  {customerPhone && (
                    <p className="truncate text-sm liquid-glass-modal-text-muted">
                      {customerPhone}
                    </p>
                  )}
                </div>
              </div>
            </section>

            <section className="pos-glass-form-card">
              <div className="flex items-center gap-3">
                {requestedPaymentMethod === 'cash' ? (
                  <CashHandIcon className="h-5 w-5 shrink-0 text-green-400" />
                ) : (
                  <CreditCard className={`h-5 w-5 shrink-0 ${
                    requestedPaymentMethod === 'card' || requestedPaymentMethod === 'online'
                      ? 'text-blue-400'
                      : 'liquid-glass-modal-text-muted'
                  }`} />
                )}
                <div className="min-w-0">
                  <p className="text-xs font-bold uppercase tracking-wider liquid-glass-modal-text-muted">
                    {t('orderApprovalPanel.paymentMethod', { defaultValue: 'Payment' })}
                  </p>
                  <p className="truncate text-base font-bold liquid-glass-modal-text">
                    {paymentMethodLabel}
                  </p>
                  <p className="line-clamp-2 text-sm liquid-glass-modal-text-muted">
                    {paymentMethodDescription}
                  </p>
                </div>
              </div>
            </section>
          </div>

          {/* It appears with the reveal and leaves at once: an exit animation keeps the last address on screen for
              a moment, and that address can belong to the previous order (the lookup answered late, the next order
              has no phone, or the same order turned out to be a provider order). */}
          <AnimatePresence initial={false}>{orderType === 'delivery' && (deliveryAddress || deliveryFloor || nameOnRinger || deliveryNotes) && (
            <motion.div key="glass-reveal-1" {...revealMotion} exit={undefined}><section className="pos-glass-form-card">
              <div className="flex items-start gap-3">
                <MapPin className="mt-0.5 h-5 w-5 shrink-0 text-(--pos-s-muted)" aria-hidden="true" />
                <div className="min-w-0 flex-1">
                  <p className="text-xs font-bold uppercase tracking-wider liquid-glass-modal-text-muted">
                    {t('orderApprovalPanel.address', { defaultValue: 'Address' })}
                  </p>
                  <p className="mt-1 font-semibold liquid-glass-modal-text">
                    {deliveryAddress}
                  </p>
                  {(deliveryFloor || nameOnRinger || deliveryNotes) && (
                    <p className="mt-1 text-sm liquid-glass-modal-text-muted">
                      {[deliveryFloor && `${t('orderApprovalPanel.floor', { defaultValue: 'Floor' })}: ${deliveryFloor}`, nameOnRinger && `${t('orderApprovalPanel.nameOnRinger', { defaultValue: 'Name on ringer' })}: ${nameOnRinger}`, deliveryNotes].filter(Boolean).join(' | ')}
                    </p>
                  )}
                </div>
              </div>
            </section></motion.div>
          )}</AnimatePresence>

          <section className="pos-glass-form-card overflow-hidden p-0!">
            <div className="flex items-center justify-between gap-3 px-4 py-3">
              <h4 className="flex items-center gap-2 text-sm font-bold uppercase tracking-wider liquid-glass-modal-text-muted">
                <Package className="h-4 w-4" />
                {t('orderApprovalPanel.orderItems', { defaultValue: 'Order Items' })}
              </h4>
              <span className="text-sm font-semibold liquid-glass-modal-text-muted">
                {t('orderApprovalPanel.itemsCount', {
                  defaultValue: '{{count}} items',
                  count: normalizedItems.length,
                })}
              </span>
            </div>

            {isLoadingItems ? (
              <div className="flex items-center justify-center py-10">
                <div className="h-9 w-9 animate-spin rounded-full border-b-2 border-(--pos-s-sel-bg)" />
              </div>
            ) : normalizedItems.length > 0 ? (
              <div className="max-h-[34vh] overflow-y-auto custom-scrollbar">
                {normalizedItems.map((item: { name: string; quantity: number; price: number; total_price: number; special_instructions?: string; customizations?: any[]; categoryName?: string | null; categoryPath?: string | null }, idx: number) => (
                  <div
                    key={idx}
                    className="pos-glass-form-card mx-3 mb-3 px-4! py-3!"
                  >
                    <div className="flex items-start justify-between gap-3">
                      <div className="flex min-w-0 flex-1 items-start gap-3">
                        <div className="shrink-0 text-sm font-bold text-(--pos-s-fg)">
                          {item.quantity}x
                        </div>
                        <div className="min-w-0 flex-1">
                          {(item.categoryPath || item.categoryName) && (
                            <div className="mb-0.5 text-[10px] font-bold uppercase tracking-wider liquid-glass-modal-text-muted">
                              {item.categoryPath || item.categoryName}
                            </div>
                          )}
                          <div className="wrap-break-word text-sm font-bold liquid-glass-modal-text">
                            {item.name}
                          </div>
                          {item.special_instructions && (
                            <div className="mt-1 text-xs italic liquid-glass-modal-text-muted">
                              {item.special_instructions}
                            </div>
                          )}
                          {item.customizations && item.customizations.length > 0 && (
                            <div className="mt-2 grid gap-1 text-xs liquid-glass-modal-text-muted sm:grid-cols-2">
                              {item.customizations.filter((c: any) => !c.isWithout).map((c: { name: string; price: number; isLittle?: boolean }, i: number) => (
                                <div key={`add-${i}`} className="flex justify-between gap-2">
                                  <span className="truncate">+ {c.name}{c.isLittle ? ` (${t('menu.itemModal.little', { defaultValue: 'Little' })})` : ''}</span>
                                  {c.price > 0 && <span>{formatCurrency(c.price)}</span>}
                                </div>
                              ))}
                              {item.customizations.filter((c: any) => c.isWithout).map((c: { name: string }, i: number) => (
                                <div key={`without-${i}`} className="flex items-center gap-1 text-red-400">
                                  <Ban className="h-3 w-3" />
                                  <span className="truncate line-through">{c.name}</span>
                                </div>
                              ))}
                            </div>
                          )}
                        </div>
                      </div>
                      <div className="shrink-0 text-sm font-bold liquid-glass-modal-text">
                        {formatCurrency(item.total_price)}
                      </div>
                    </div>
                  </div>
                ))}
              </div>
            ) : (
              <div className="py-8 text-center liquid-glass-modal-text-muted">
                <p className="mb-3">{itemsLoadError || t('orderApprovalPanel.noItems', { defaultValue: 'No items found' })}</p>
                <button
                  type="button"
                  onClick={handleRetryLoadItems}
                  disabled={isLoadingItems}
                  className="liquid-glass-modal-button"
                >
                  {t('orderApprovalPanel.retryLoadItems', { defaultValue: 'Try again' })}
                </button>
              </div>
            )}

            <div className="space-y-2 px-4 py-3">
              {!showsBoxDisplayItems ? (
                <div className="flex justify-between text-sm liquid-glass-modal-text-muted">
                  <span>{t('orderApprovalPanel.subtotal', { defaultValue: 'Subtotal' })}</span>
                  <span>{incompleteWolt ? '—' : formatCurrency(subtotal)}</span>
                </div>
              ) : null}
              <AnimatePresence initial={false}>{taxAmount > 0 && (
                <motion.div key="glass-reveal-2" {...revealMotion}><div className="flex justify-between text-sm liquid-glass-modal-text-muted">
                  <span>{t('orderApprovalPanel.tax', { defaultValue: 'Tax' })}</span>
                  <span>{formatCurrency(taxAmount)}</span>
                </div></motion.div>
              )}</AnimatePresence>
              <AnimatePresence initial={false}>{deliveryFee > 0 && (
                <motion.div key="glass-reveal-3" {...revealMotion}><div className="flex justify-between text-sm liquid-glass-modal-text-muted">
                  <span>{t('orderApprovalPanel.deliveryFee', { defaultValue: 'Delivery fee' })}</span>
                  <span>{formatCurrency(deliveryFee)}</span>
                </div></motion.div>
              )}</AnimatePresence>
              <AnimatePresence initial={false}>{discountAmount > 0 && (
                <motion.div key="glass-reveal-4" {...revealMotion}><div className="flex justify-between text-sm font-medium text-green-500">
                  <span className="inline-flex items-center gap-2">
                    <Tag className="h-4 w-4" aria-hidden="true" />
                    {t('orderApprovalPanel.discount', { defaultValue: 'Discount' })}
                    {discountPercentage > 0 && ` (${discountPercentage}%)`}
                  </span>
                  <span>-{formatCurrency(discountAmount)}</span>
                </div></motion.div>
              )}</AnimatePresence>
            </div>
          </section>
        </div>
      </LiquidGlassModal>

      <LiquidGlassModal
        isOpen={showDeclineModal && !isBoxDecisionClosedHere}
        onClose={() => {
          if (!isDeclining) {
            setShowDeclineModal(false);
          }
        }}
        title={t('orderApprovalPanel.declineReason', { defaultValue: 'Decline reason' })}
        size="sm"
        className="max-w-md! [&_.liquid-glass-modal-header]:border-b-0"
        closeOnBackdrop={!isDeclining}
        closeOnEscape={!isDeclining}
        footer={(
          <div className="flex gap-3 px-6 pb-5 pt-2">
            <button
              type="button"
              onClick={() => setShowDeclineModal(false)}
              disabled={isDeclining}
              className="liquid-glass-modal-button flex-1"
            >
              {t('common.actions.cancel', { defaultValue: 'Cancel' })}
            </button>
            <button
              type="button"
              onClick={handleDecline}
              disabled={isDeclining || (isBox ? !isBoxRejectionReason(selectedBoxReason) : !declineReason.trim())}
              className="pos-solid-btn pos-solid-btn--md pos-solid-btn--danger flex-1"
            >
              {isDeclining ? t('orderApprovalPanel.declining', { defaultValue: 'Declining...' }) : t('orderApprovalPanel.confirmDecline', { defaultValue: 'Confirm' })}
            </button>
          </div>
        )}
      >
        <div {...approvalMarker} className="space-y-3">
          <p className="text-sm liquid-glass-modal-text-muted">
            {isBox
              ? t('boxOrder.reasonPrompt', { defaultValue: 'BOX accepts only these reasons. Choose the one to send.' })
              : t('orderApprovalPanel.declinePromptDescription', {
                  defaultValue: 'Add the reason the customer will see when this order is denied.',
                })}
          </p>
          {isBox ? (
            <div
              role="radiogroup"
              aria-label={t('boxOrder.reasonLabel', { defaultValue: 'Reason sent to BOX' })}
              className="flex flex-col gap-2"
            >
              {BOX_REJECTION_REASONS.map((reason, index) => {
                const isSelected = selectedBoxReason === reason;
                const label = t(boxRejectionReasonLabelKey(reason), { defaultValue: reason });
                return (
                  <button
                    key={reason}
                    type="button"
                    role="radio"
                    aria-checked={isSelected}
                    data-testid={`box-reject-reason-${index}`}
                    onClick={() => setSelectedBoxReason(reason)}
                    disabled={isDeclining}
                    className={`pos-glass-tap-card flex min-h-11 w-full items-center justify-between px-4 py-2 text-left disabled:opacity-50 ${
                      isSelected ? 'bg-(--pos-s-sel-bg)! text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)!' : ''
                    }`}
                  >
                    <span className="flex min-w-0 flex-col items-start">
                      <span className="text-sm font-semibold">{label}</span>
                      {label !== reason ? (
                        <span className="text-xs font-normal liquid-glass-modal-text-muted">
                          {renderBoxReasonSentAs(
                            t('boxOrder.reasonSentAs', { defaultValue: 'Sent to BOX as: {{value}}', value: reason }),
                            reason,
                          )}
                        </span>
                      ) : null}
                    </span>
                    {isSelected ? <Check className="h-4 w-4 shrink-0" aria-hidden="true" /> : null}
                  </button>
                );
              })}
            </div>
          ) : (
            <>
              <textarea
                value={declineReason}
                onChange={(e) => setDeclineReason(e.target.value)}
                placeholder={t('orderApprovalPanel.declinePlaceholder', { defaultValue: 'Enter a reason...' })}
                className="liquid-glass-modal-input pos-glass-field min-h-32 w-full resize-none"
                maxLength={DECLINE_REASON_MAX_LENGTH}
                disabled={isDeclining}
              />
              <div className="text-right text-xs liquid-glass-modal-text-muted">
                {t('orderApprovalPanel.characterCount', {
                  defaultValue: '{{current}}/{{max}}',
                  current: declineReason.length,
                  max: DECLINE_REASON_MAX_LENGTH,
                })}
              </div>
            </>
          )}
        </div>
      </LiquidGlassModal>
    </>
  );
}
