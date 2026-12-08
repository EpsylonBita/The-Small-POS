import { isPartiallyRefundedOrder } from '../../../../../shared/pos/orders/order-refund-state';
import twintLogo from '../../../../../shared/payments/assets/twint-logo.png';
import React, { memo, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ShieldCheck, Split } from 'lucide-react';
import { platformRequestedTender, resolvePlatformPaymentPresentation } from '../../../../../shared/platforms/payment-presentation';
import { isFullyRefundedCompletedTable } from '../../../../../shared/pos/orders/returned-table-check';
import { kioskRequestedTender } from '../../../../../shared/pos/orders/kiosk-order';
import { useTheme } from '../../contexts/theme-context';
import { useElapsedMinutes } from '../../hooks/useElapsedMinutes';
import { OrderStatusControls } from './OrderStatusControls';
import TableOrderIcon from '../icons/TableOrderIcon';
import { DeliveryScooterIcon, PickupHandBagIcon } from '../icons/OrderTypeGlyphs';
import { CashHandIcon } from '../icons/PaymentMethodIcons';
import type { Order, OrderStatus } from '../../types/orders';
import { driverReturnTime, type DriverReturnMetadata } from '../../types/driverReturn';
import toast from 'react-hot-toast';
import { PluginIcon, isExternalPlatform } from '../../utils/plugin-icons';
import { OrderRoutingBadge } from './OrderRoutingBadge';
import { getOrderStatusBadgeClasses } from '../../utils/orderStatus';
import {
  localizeKioskContextName,
  normalizeOrderCustomerName,
  normalizeOrderTypeForDisplay,
} from '../../utils/orderDisplay';
import { formatGridOrderNumber } from '../../utils/gridOrderNumber';
import { hasIncompleteWoltOrderDetails } from '../../../../../shared/platforms/wolt-order-presentation';
import { formatCurrency } from '../../utils/format';
import { openExternalUrl } from '../../utils/external-url';
import {
  buildGoogleMapsDirectionsUrl,
  buildSingleDeliveryRouteStop,
  type StoreMapOrigin,
} from '../../utils/delivery-routing';
import { getBridge } from '../../../lib';
import { isBoxOrder } from './box-order-decision';
import type { LocalPreparationPhase } from '../../services/KdsLocalPhaseStore';
import { KitchenStageBadge } from './KitchenStageBadge';
import './OrderCard.css';
import { OrderSyncMark } from '../recovery/OrderSyncNotice';
import { DriverAcceptanceLine } from '../../features/delivery-dispatch/DriverAcceptanceLine';

interface OrderCardProps {
  order: Order | any;
  isSelected: boolean;
  onSelect: (id: string) => void;
  onDoubleClick?: (id: string) => void;
  onStatusChange?: (orderId: string, newStatus: OrderStatus) => Promise<void>;
  onDriverAssign?: (orderId: string) => void;
  onConvertToPickup?: (orderId: string) => void;
  showQuickActions?: boolean;
  orderIndex?: number; // Deprecated - order number now comes from order.order_number
  storeMapOrigin?: StoreMapOrigin | null;
  /** Local kitchen handoff stage from this terminal's KDS. Display only: never the canonical status. */
  kitchenStage?: LocalPreparationPhase;
}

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

function resolveOrderTotalAmount(order: unknown): number {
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
    0
  );
}

export const OrderCard = memo<OrderCardProps>(({
  order,
  isSelected,
  onSelect,
  onDoubleClick,
  onStatusChange,
  onDriverAssign,
  onConvertToPickup,
  showQuickActions = false,
  storeMapOrigin = null,
  kitchenStage,
  // orderIndex is deprecated, using order.order_number instead
}) => {
  const bridge = getBridge();
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  // Renders this memoized card again when its minute changes; the time, colour and edge below read the clock on render.
  useElapsedMinutes(order.created_at || order.createdAt);

  const getStatusBadgeColor = (status: string) => getOrderStatusBadgeClasses(status);

  const isPendingAndOld = () => {
    if (order.status !== 'pending') return false;
    const elapsedMinutes = getElapsedMinutes(order.created_at || order.createdAt);
    return elapsedMinutes > 5;
  };

  const getTimeColorClass = (createdAt: string) => {
    const now = new Date();
    const orderTime = new Date(createdAt);
    const diffMinutes = Math.floor((now.getTime() - orderTime.getTime()) / (1000 * 60));

    if (diffMinutes <= 30) {
      return 'text-green-500';
    } else if (diffMinutes <= 40) {
      return 'text-amber-500';
    } else {
      return 'text-red-500';
    }
  };

  const getElapsedMinutes = (createdAt: string) => {
    const now = new Date();
    const orderTime = new Date(createdAt);
    return Math.floor((now.getTime() - orderTime.getTime()) / (1000 * 60));
  };

  // Format the stable order number from the order itself
  // The same rule names this order in every other window (utils/gridOrderNumber.ts).
  const formatOrderNumber = () => formatGridOrderNumber(order);
  const incompleteWolt = hasIncompleteWoltOrderDetails(order);

  const getLeftEdgeColor = (createdAt: string) => {
    const minutes = getElapsedMinutes(createdAt);
    if (minutes <= 30) return 'border-l-white';
    if (minutes <= 40) return 'border-l-orange-500';
    return 'border-l-red-500';
  };

  const shouldShowRedGlow = (createdAt: string) => {
    const minutes = getElapsedMinutes(createdAt);
    return minutes > 40;
  };

  // Icon component for order type. Founder 31/10: «επανέφερε τα εικονίδια που δείχνουν το είδος της
  // παραγγελίας» -- it stands beside the payment icon again (the translated word stays beside the number).
  const OrderTypeIcon = ({ orderType }: { orderType: string }) => {
    if (orderType === 'delivery') {
      // Founder 31/10: delivery is his scooter rider; 28px, since the drawing has more in it than a 24px
      // glyph can hold. Yellow since 07/12/2026 (no orange on the POS).
      return <DeliveryScooterIcon className="h-7 w-7 text-[#facc15]" />;
    } else if (orderType === 'dine-in' || orderType === 'dine_in' || orderType === 'table') {
      // Table / dine-in order: same glyph as the OrderDashboard/OrderFlow chooser (TableOrderIcon)
      return (
        <TableOrderIcon
          className={`w-6 h-6 ${resolvedTheme === 'light' ? 'text-gray-700' : 'text-gray-300'}`}
          strokeWidth={1.6}
        />
      );
    } else {
      // Pickup / takeaway / default: founder 31/10, his hand holding the bag, in the theme-aware green
      // (light text-green-600 / dark text-green-400). The order-type chooser keeps its own bag.
      return (
        <PickupHandBagIcon
          className={`h-7 w-7 ${resolvedTheme === 'light' ? 'text-green-600' : 'text-green-400'}`}
        />
      );
    }
  };

  const PaymentMethodIcon = ({ method }: { method: string }) => {
    const iconSize = 20;

    if (method === 'twint') return <img src={twintLogo} alt="TWINT" className="h-5 w-auto rounded-sm" />;
    if (method === 'cash') {
      // Founder 01/11/2026: the till's one cash icon, his hand with notes, in place of the banknote.
      return (
        <span
          role="img"
          aria-label={t('modals.editPaymentMethod.methods.cash', { defaultValue: 'Cash' })}
          className="inline-flex"
          style={{ color: '#16a34a', width: iconSize, height: iconSize }}
        >
          <CashHandIcon className="h-full w-full" />
        </span>
      );
    }

    if (method === 'card') {
      return (
        <svg
          width={iconSize}
          height={iconSize}
          viewBox="0 0 24 24"
          fill="none"
          stroke="#52525b"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
          role="img"
          aria-label={t('modals.editPaymentMethod.methods.card', { defaultValue: 'Card' })}
        >
          <title>{t('modals.editPaymentMethod.methods.card', { defaultValue: 'Card' })}</title>
          <rect x="2" y="5" width="20" height="14" rx="2" />
          <path d="M2 10h20" />
          <path d="M6 15h4" />
        </svg>
      );
    }

    if (method === 'split' || method === 'mixed') {
      return (
        <Split
          width={iconSize}
          height={iconSize}
          className="text-purple-400"
          strokeWidth={2}
          role="img"
          aria-label={t('payment.split.title', { defaultValue: 'Split Payment' })}
        />
      );
    }

    return null;
  };

  const orderCreatedAt = order.created_at || order.createdAt;
  const isRedGlow = shouldShowRedGlow(orderCreatedAt);
  const orderTypeNormalized = normalizeOrderTypeForDisplay(
    (order.order_type || order.orderType || '').toString(),
  );
  const rawCustomerName = order.customer_name || order.customerName || '';
  // Hotel simulation #43: the kiosk's «Room 101» reads as the screen's «Δωμάτιο 101».
  const customerNameNormalized = localizeKioskContextName(
    normalizeOrderCustomerName(rawCustomerName) || '',
    (number) => String(t('roomsView.roomTitle', { number, defaultValue: `Room ${number}` })),
  );
  const customerPhoneNormalized = order.customer_phone || order.customerPhone || '';
  const deliveryAddressNormalized = order.delivery_address || order.address || (order as any).deliveryAddress || '';
  const paymentMethodNormalized = (order.payment_method || order.paymentMethod || '').toString().trim().toLowerCase();
  const paymentMethodPresentation =
    paymentMethodNormalized === 'split' ||
    paymentMethodNormalized === 'mixed'
      ? 'split'
      : paymentMethodNormalized;
  const [resolvedAddress, setResolvedAddress] = useState<string>('');
  // Founder 31/10: the order type, translated (dine-in showed raw), sits on the order number's line.
  const orderTypeKey =
    orderTypeNormalized === 'dine-in' || orderTypeNormalized === 'dine_in' || orderTypeNormalized === 'table'
      ? 'dineIn'
      : orderTypeNormalized === 'room_service'
        ? 'roomService'
        : orderTypeNormalized;
  const orderTypeLabel = orderTypeKey ? t(`orders.type.${orderTypeKey}`, { defaultValue: orderTypeKey }) : '';

  // Format address for display - only show street/road and number, not city, postal code, or floor
  const formatAddressForDisplay = (fullAddress: string): string => {
    if (!fullAddress) return '';

    // Remove floor info if present (e.g., "Floor: 0" or "Όροφος: 2")
    let addressWithoutFloor = fullAddress.replace(/,?\s*(?:Floor|Όροφος)\s*:?\s*\d+/gi, '');

    // Split by comma and take only the first part (street address)
    const parts = addressWithoutFloor.split(',').map(p => p.trim()).filter(Boolean);

    if (parts.length === 0) return fullAddress;

    // First part is typically the street address (e.g., "Iliados 10")
    return parts[0];
  };
  const requestedRef = useRef(false);
  const totalNormalized = resolveOrderTotalAmount(order);
  // Founder rule (30/09 and 01/10/2026): order → payment → grid. An order
  // whose stored label is not settled shows that first, never the chosen
  // tender's icon as if it were paid. Android parity (paymentBadgeShowsTender,
  // orders.paymentBadge.payPending): every unsettled label, a partly paid one
  // included, reads PAY PENDING.
  const paymentStatusNormalized = String(order.payment_status ?? order.paymentStatus ?? '')
    .trim()
    .toLowerCase();
  const orderStatusForPayment = String(order.status ?? '').trim().toLowerCase();
  const paymentSettled =
    paymentStatusNormalized === 'paid' || paymentStatusNormalized === 'completed';
  const partiallyRefunded = isPartiallyRefundedOrder({
    status: order.status,
    receivedCents: order.received_amount_cents ?? order.receivedAmountCents,
    refundedCents: order.refunded_amount_cents ?? order.refundedAmountCents,
  });
  const completedTableReturn = isFullyRefundedCompletedTable(order,
    Array.isArray(order.payment_receipts) ? order.payment_receipts : []);
  const platformPaymentPresentation = paymentSettled
    ? resolvePlatformPaymentPresentation(order)
    : null;
  const platformPaymentLabel = t('orderCard.platformPayment', { defaultValue: 'PLATFORM PAYMENT' });
  const platformPaymentA11y = t('orderCard.platformPaymentA11y', {
    defaultValue: 'Payment settled by platform; the store does not collect',
  });
  const showPaymentPending =
    !paymentSettled &&
    !completedTableReturn &&
    paymentStatusNormalized !== 'refunded' &&
    !['cancelled', 'canceled', 'refunded'].includes(orderStatusForPayment) &&
    totalNormalized > 0;
  // A kiosk order arrives unpaid with the tender its customer chose (founder 09/11/2026): the pending chip names
  // that tender until Complete records it. Android parity: getPaymentBadgeMeta (shared kioskRequestedTender).
  const kioskTender = showPaymentPending && paymentStatusNormalized !== 'processing'
    ? kioskRequestedTender(order)
    : null;
  const platformTender = showPaymentPending && paymentStatusNormalized !== 'processing'
    ? platformRequestedTender(order)
    : null;
  const pendingTender = kioskTender ?? platformTender;

  // Normalize plugin field (could be plugin/order_plugin or legacy platform)
  const orderPlugin = order.plugin || order.order_plugin || order.platform || order.order_platform || '';
  const isExternal = isExternalPlatform(orderPlugin);

  // Normalize driver info for display
  const driverIdNormalized = order.driver_id || order.driverId || '';
  const returned: DriverReturnMetadata | undefined = order.driver_return;
  const showReturn = returned && !driverIdNormalized &&
    ['pending', 'confirmed', 'preparing', 'ready', 'out_for_delivery'].includes(order.status);
  const driverNameNormalized = order.driverName || order.driver_name || '';
  const orderStatusNormalized = (order.status || '').toLowerCase();
  const isDeliveredOrCompleted = orderStatusNormalized === 'completed' || orderStatusNormalized === 'delivered';
  // Founder 31/10: history rows carry no «ολοκληρώθηκε» pill (the tab already says it); an active ready order keeps it.
  const showReadyStatusPill = orderStatusNormalized === 'ready';
  const readyStatusKey = orderStatusNormalized === 'ready' ? 'ready' : 'completed';
  const readyStatusBadgeClass = getStatusBadgeColor('ready');
  const readyStatusLabel = t(`orders.status.${readyStatusKey}`, {
    defaultValue: readyStatusKey === 'ready' ? 'Ready' : 'Completed'
  });

  // Debug: log driver info when order is delivered/completed
  if (orderTypeNormalized === 'delivery' && isDeliveredOrCompleted) {
    console.log('[OrderCard] Driver info for order:', {
      orderId: order.id,
      orderStatus: order.status,
      driver_id: order.driver_id,
      driverId: order.driverId,
      driver_name: order.driver_name,
      driverName: order.driverName,
      isDeliveredOrCompleted,
      driverIdNormalized,
      driverNameNormalized
    });
  }

  // Don't show red glow animation for delivered/completed/cancelled orders
  const isCancelled = orderStatusNormalized === 'cancelled';
  const isCanceled = orderStatusNormalized === 'canceled';
  const isCancelledTerminal = isCancelled || isCanceled;
  // Terminal (history) rows: completed / delivered / cancelled. These must NOT show the live age-based
  // elapsed-minute urgency timer or the age-based red/amber left edge -- only a calm timestamp.
  const isTerminalOrder = isDeliveredOrCompleted || isCancelledTerminal;
  // Kitchen marks outlive their orders: a closed row never shows a kitchen stage.
  const visibleKitchenStage = isTerminalOrder ? undefined : kitchenStage;
  const deliveryOlderThan40 =orderTypeNormalized === 'delivery' && isRedGlow && !isDeliveredOrCompleted && !isCancelledTerminal;

  // Left edge: age-based urgency only for active orders. Terminal rows use a neutral edge, except cancelled
  // keeps a calm semantic red (status-based, never age-based).
  const leftEdgeColorClass = isTerminalOrder
    ? (isCancelledTerminal ? 'border-l-red-600' : 'border-l-white/30')
    : getLeftEdgeColor(orderCreatedAt);

  // Calm timestamp for terminal rows: prefer the terminal/most-recent time, falling back to created_at only if
  // nothing else exists. Same-day shows time only; older shows a short date + time. Neutral, never urgent red.
  const terminalTimestampRaw =
    (order as any).completed_at || (order as any).completedAt ||
    (order as any).delivered_at || (order as any).deliveredAt ||
    (order as any).cancelled_at || (order as any).canceled_at ||
    (order as any).updated_at || (order as any).updatedAt ||
    order.created_at || order.createdAt || null;
  const formatTerminalStamp = (raw: string | null): string | null => {
    if (!raw) return null;
    const stamped = new Date(raw);
    if (Number.isNaN(stamped.getTime())) return null;
    const time = stamped.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
    const now = new Date();
    const sameDay =
      stamped.getFullYear() === now.getFullYear() &&
      stamped.getMonth() === now.getMonth() &&
      stamped.getDate() === now.getDate();
    return sameDay
      ? time
      : `${stamped.toLocaleDateString([], { day: '2-digit', month: '2-digit' })} ${time}`;
  };
  const terminalStatusKey =
    orderStatusNormalized === 'delivered'
      ? 'delivered'
      : isCancelledTerminal
        ? 'cancelled'
        : 'completed';
  const terminalStatusLabel = t(`orders.status.${terminalStatusKey}`, { defaultValue: terminalStatusKey });
  const terminalTimestamp = formatTerminalStamp(terminalTimestampRaw);
  // Founder 31/10: a history row sits under its own tab (Παραδόθηκαν / Ακυρωμένες), so it shows the time
  // alone; the status word only stands in when there is no time.
  const terminalTimestampLabel = terminalTimestamp ?? terminalStatusLabel;

  // Fallback: resolve address via customer lookup when missing
  // Checks both customer_addresses table and legacy customers.address field
  useEffect(() => {
    const shouldFetch = orderTypeNormalized === 'delivery' && !deliveryAddressNormalized && !!customerPhoneNormalized;
    if (!shouldFetch || requestedRef.current || typeof window === 'undefined') return;
    requestedRef.current = true;
    let cancelled = false;
    (async () => {
      try {
        const customer = (await bridge.customers.lookupByPhone(String(customerPhoneNormalized))) as any;
        if (!customer || cancelled) return;

        // Priority 1: Check customer_addresses array (new system)
        const addr = Array.isArray(customer.addresses) && customer.addresses.length > 0
          ? (customer.addresses.find((a: any) => a.is_default) || customer.addresses[0])
          : null;

        if (addr) {
          let parts: string[] = [];
          if (addr.street || addr.street_address) parts.push(addr.street || addr.street_address);
          if (addr.city) parts.push(addr.city);
          if (addr.postal_code) parts.push(addr.postal_code);
          let full = parts.filter(Boolean).join(', ');
          if (!cancelled) setResolvedAddress(full);
          return;
        }

        // Priority 2: Check legacy customer.address field (customers table)
        if (customer.address) {
          // Handle both string addresses and structured address objects
          if (typeof customer.address === 'string') {
            // Use the string address directly
            if (!cancelled) setResolvedAddress(customer.address);
          } else if (typeof customer.address === 'object') {
            // Build from structured object
            let parts: string[] = [];
            if (customer.address.street || customer.address.street_address) {
              parts.push(customer.address.street || customer.address.street_address);
            }
            if (customer.address.city) parts.push(customer.address.city);
            if (customer.address.postal_code) parts.push(customer.address.postal_code);
            let full = parts.filter(Boolean).join(', ');
            if (!cancelled) setResolvedAddress(full);
          }
        }
      } catch { }
    })();
    return () => { cancelled = true; };
  }, [order.id, orderTypeNormalized, deliveryAddressNormalized, customerPhoneNormalized]);

  return (
    <div
      // De-glass (founder-approved): the card used to be `backdrop-blur-sm` over a
      // translucent bg, which made EVERY card a live compositor blur surface. The
      // replacement paints what that blur actually averaged out to over the app's
      // AnimatedBackground: dark = white/10 over a black field with blurred
      // orbs ~= a dark gray (#232323, kept at /95 so a whisper of the orb glow
      // still reads through — plain alpha blending, no backdrop read); light =
      // #fffdf1 at 90% over the near-white field ~= solid #fefcee. The overdue
      // (>40 min) delivery treatment keeps its attention signal but is no longer a
      // perpetual repaint: a solid red border and left edge (Wave ΣΤ2 removed the red
      // inset wash) and a FINITE pulse (`order-card-overdue-pulse`, 4 cycles then
      // steady — see OrderCard.css) instead of infinite `animate-pulse`.
      className={`relative rounded-2xl sm:rounded-full py-3 sm:py-3 px-3 sm:px-6 cursor-pointer transform transition-all duration-300 ease-[cubic-bezier(0.32,0.72,0,1)] touch-feedback ${resolvedTheme === 'light'
        ? 'bg-[#fefcee] border border-(--pos-s-border) shadow-xs active:bg-[#f4f4f5]'
        : 'bg-[#232323]/95 border border-white/20 shadow-lg active:bg-[#343434]/95'
        } ${deliveryOlderThan40
          ? 'border-red-600 order-card-overdue-pulse'
          : ''
        } border-l-4 ${deliveryOlderThan40 ? 'border-l-red-500' : leftEdgeColorClass} ${isSelected ? 'ring-2 ring-inset ring-(--pos-s-sel-bg) scale-[0.98]' : ''
        }`}
      onClick={() => onSelect(order.id)}
      onDoubleClick={() => onDoubleClick?.(order.id)}
    >
        <OrderSyncMark orderId={order.id} onOpen={onDoubleClick ? () => onDoubleClick(order.id) : undefined} />
        <div className="flex items-center justify-between gap-2 sm:gap-4">
        {/* Left Section - Order Number & Time */}
        <div className="flex items-center gap-2 sm:gap-4 relative shrink-0">
          <div className="flex flex-col gap-0.5 sm:gap-1">
            <div className="flex items-baseline gap-2 sm:gap-3">
              <span className={`text-base sm:text-lg font-bold ${resolvedTheme === 'light' ? 'text-gray-900' : 'text-white'}`}>
                {formatOrderNumber()}
              </span>
              {orderTypeLabel && (
                <span data-testid="order-card-type" className="whitespace-nowrap text-sm sm:text-base font-semibold text-(--pos-s-muted)">
                  {orderTypeLabel}
                </span>
              )}
            </div>
            {showReadyStatusPill && (
              <span className={`inline-flex w-fit items-center gap-1 px-2 py-0.5 rounded-full text-[10px] sm:text-xs font-semibold border ${readyStatusBadgeClass}`}>
                <svg width="10" height="10" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="3" strokeLinecap="round" strokeLinejoin="round">
                  <path d="M20 6 9 17l-5-5" />
                </svg>
                {readyStatusLabel}
              </span>
            )}
            {isTerminalOrder ? (
              <span className={`text-xs sm:text-sm font-medium capitalize ${resolvedTheme === 'light' ? 'text-gray-500' : 'text-white/60'}`}>
                {terminalTimestampLabel}
              </span>
            ) : (
              <span className={`text-xs sm:text-sm font-medium ${getTimeColorClass(order.created_at || order.createdAt)}`}>
                {t('orders.time.minutes', { minutes: getElapsedMinutes(order.created_at || order.createdAt) })}
              </span>
            )}
            <OrderRoutingBadge routingPath={order.routing_path} />
          </div>
        </div>

        {/* Center Section - Customer / Address Info */}
        <div className="flex items-center gap-2 sm:gap-6 flex-1 mx-1 sm:mx-6 min-w-0">
          <div className="flex flex-col gap-0.5 sm:gap-1 min-w-0">
            {/* For delivery orders: Show address prominently (bold, bigger), then name & phone on same line below */}
            {orderTypeNormalized === 'delivery' ? (
              <>
                {/* Delivery address - bold, bigger text, centered (street only, no city/postal) */}
                  <div className="flex items-center gap-2 min-w-0">
                    {isExternal && (
                      // Platform orders must jump out of the grid at a glance
                      // (founder, 31/08) — the logo is the recognition anchor.
                      <PluginIcon plugin={orderPlugin} size={36} className="shrink-0" showTooltip={false} />
                    )}
                    <div className={`text-base sm:text-lg font-bold truncate min-w-0 ${resolvedTheme === 'light' ? 'text-gray-800' : 'text-white/90'}`}>
                      {incompleteWolt ? t('woltOrder.missingDetails') : (deliveryAddressNormalized || resolvedAddress)
                        ? formatAddressForDisplay(deliveryAddressNormalized || resolvedAddress)
                        : (customerPhoneNormalized && !resolvedAddress
                          ? <span className="italic font-normal">{t('orderCard.loadingAddress') || 'Loading address...'}</span>
                          : <span className="italic font-normal text-gray-400">{t('orderCard.addressNotAvailable') || 'Address not available'}</span>
                        )}
                    </div>
                  </div>
                {showReturn && (
                  <div className="text-xs font-medium text-amber-800 dark:text-amber-300">
                    {t('driverReturn.card', {
                      driver: returned.driver,
                      reason: t(`driverReturn.reasons.${returned.reason}`),
                      time: driverReturnTime(returned.returnedAt),
                    })}
                  </div>
                )}
                {/* Customer name & phone - same line, smaller text */}
                {(customerNameNormalized || customerPhoneNormalized) && (
                  <div className={`text-xs ${resolvedTheme === 'light' ? 'text-gray-600' : 'text-white/70'}`}>
                    {customerNameNormalized}{customerNameNormalized && customerPhoneNormalized && ' • '}{customerPhoneNormalized}
                  </div>
                )}
                {/* Driver badge for completed/delivered orders */}
                {isDeliveredOrCompleted && (driverIdNormalized || driverNameNormalized) && (
                  <div className="flex items-center gap-1 mt-1">
                    <span className={`inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-xs font-medium ${resolvedTheme === 'light'
                      ? 'bg-(--pos-s-surface-2) text-green-700 border border-(--pos-s-border)'
                      : 'bg-(--pos-s-surface-2) text-green-800 dark:text-green-300 border border-(--pos-s-border)'
                      }`}>
                      <DeliveryScooterIcon className="h-5 w-5" />
                      {driverNameNormalized || t('orderCard.driverAssigned', 'Driver Assigned')}
                    </span>
                  </div>
                )}
                {driverIdNormalized && <DriverAcceptanceLine order={order} />}
              </>
            ) : (
              <>
                {/* For non-delivery orders: Show customer name or order type */}
                  <div className="flex items-center gap-2 min-w-0">
                    {isExternal && (
                      // Same recognition anchor for pickup platform orders.
                      <PluginIcon plugin={orderPlugin} size={32} className="shrink-0" showTooltip={false} />
                    )}
                    {/* Founder 31/10: the type sits beside the order number; the title is the customer's name only. */}
                    {customerNameNormalized && (
                      <div className={`text-sm sm:text-base font-bold truncate min-w-0 ${resolvedTheme === 'light' ? 'text-gray-800' : 'text-white/90'}`}>
                        {customerNameNormalized}
                      </div>
                    )}
                  </div>
                {/* Show phone number */}
                {customerPhoneNormalized && (
                  <div className={`text-xs ${resolvedTheme === 'light' ? 'text-gray-600' : 'text-white/70'}`}>
                    {customerPhoneNormalized}
                  </div>
                )}
              </>
            )}
            {isBoxOrder(order) && (order.is_test === true || order.is_test === 1 || order.isTest === true
              || order.integration_environment === 'sandbox' || order.integrationEnvironment === 'sandbox') && (
              <span data-testid="box-test-order-badge" className="mt-1 inline-flex rounded-sm border border-(--pos-s-yellow) bg-(--pos-s-surface-2) px-2 py-0.5 text-xs font-semibold text-amber-700 dark:text-amber-300">
                {t('boxOrder.testOrder', { defaultValue: 'TEST · SANDBOX' })}
              </span>
            )}
            {/* Local kitchen handoff stage (this terminal's KDS), shown beside the canonical status, never replacing it */}
            {visibleKitchenStage && <KitchenStageBadge phase={visibleKitchenStage} className="mt-0.5" />}
          </div>
        </div>

        {/* Right Section - Price, Order Type, and Payment Icon */}
        <div className="flex flex-col items-center gap-1 sm:gap-2 mr-8 sm:mr-12 shrink-0">
          <span className={`text-base sm:text-xl font-bold ${resolvedTheme === 'light' ? 'text-gray-900' : 'text-white/90'
            }`}>
            {incompleteWolt ? '—' : formatCurrency(totalNormalized, order.currency ?? null)}
          </span>
          <div className="flex items-center gap-2">
            <span aria-hidden="true" data-testid="order-card-type-icon" className="inline-flex">
              <OrderTypeIcon orderType={orderTypeNormalized} />
            </span>
            {!showPaymentPending && (platformPaymentPresentation ? (
              <ShieldCheck
                width={20}
                height={20}
                className="text-cyan-500"
                strokeWidth={2}
                role="img"
                aria-label={platformPaymentA11y}
              />
            ) : <PaymentMethodIcon method={paymentMethodPresentation} />)}
          </div>
          {platformPaymentPresentation && (
            <span
              data-testid="order-card-platform-payment"
              aria-label={platformPaymentA11y}
              className={`text-[10px] sm:text-xs font-semibold whitespace-nowrap rounded-sm px-1.5 py-0.5 border border-(--pos-s-border) bg-(--pos-s-surface-2) ${resolvedTheme === 'light' ? 'text-cyan-700' : 'text-cyan-400'}`}
            >
              {platformPaymentLabel}
            </span>
          )}
          {partiallyRefunded && (
            <span data-testid="order-card-partial-refund" role="status"
              className="text-[10px] sm:text-xs font-semibold whitespace-nowrap rounded-sm px-1.5 py-0.5 border border-zinc-300 bg-zinc-100 text-zinc-600 dark:border-zinc-700 dark:bg-zinc-800 dark:text-zinc-400">
              {t('orderCard.partialRefund')}
            </span>
          )}
          {completedTableReturn ? (
            <span data-testid="order-card-payment-refunded" role="status" className="text-xs text-gray-500">
              {t('payment.status.refunded', { defaultValue: 'Refunded' })}
            </span>
          ) : showPaymentPending ? (
            <span
              data-testid="order-card-payment-pending"
              data-kiosk-tender={kioskTender ?? undefined}
              data-platform-tender={platformTender ?? undefined}
              role="status"
              aria-label={!kioskTender && platformTender
                ? platformTender === 'cash'
                  ? t('orderCard.platformCashPendingA11y', { defaultValue: 'Cash chosen on the platform; payment pending' })
                  : t('orderCard.platformCardPendingA11y', { defaultValue: 'Card chosen on the platform; payment pending' })
                : kioskTender === 'cash'
                  ? t('orderCard.kioskCashPendingA11y', { defaultValue: 'Cash chosen at the kiosk; payment pending' })
                  : kioskTender === 'card'
                    ? t('orderCard.kioskCardPendingA11y', { defaultValue: 'Card chosen at the kiosk; payment pending' })
                    : t('orderCard.paymentPendingA11y', { defaultValue: 'Payment pending' })}
              className={`text-[10px] sm:text-xs font-semibold tracking-wide whitespace-nowrap rounded-sm px-1.5 py-0.5 border border-(--pos-s-warn) bg-(--pos-s-warn-bg) ${resolvedTheme === 'light' ? 'text-amber-700' : 'text-amber-400'}`}
            >
              {pendingTender === 'cash'
                ? t('orderCard.kioskCashPending', { defaultValue: 'CASH' })
                : pendingTender === 'card'
                  ? t('orderCard.kioskCardPending', { defaultValue: 'CARD' })
                  : t('orderCard.paymentPending', { defaultValue: 'PAY PENDING' })}
            </span>
          ) : (
            paymentMethodPresentation === 'split' && (
              <span className="text-[10px] sm:text-xs font-semibold tracking-[0.25em] text-purple-400">
                {t('modals.payment.splitSimple', 'SPLIT')}
              </span>
            )
          )}
        </div>
      </div>

      {/* Map Icon - Centered on Right Edge (always for delivery) */}
      {orderTypeNormalized === 'delivery' && (() => {
        const routeStop = buildSingleDeliveryRouteStop({
          ...order,
          delivery_address: deliveryAddressNormalized || resolvedAddress,
          deliveryAddress: deliveryAddressNormalized || resolvedAddress,
        });
        const hasAddress = Boolean(routeStop);
        const mapsUrl = routeStop
          ? buildGoogleMapsDirectionsUrl(storeMapOrigin, routeStop)
          : null;
        const isEnabled = Boolean(mapsUrl);
        const disabledReason = t('orderCard.missingAddress') || 'No address available';
        return (
          <div
            onClick={(e) => {
              e.stopPropagation();
              if (!hasAddress) {
                toast.error(t('orderCard.missingAddress') || 'Delivery address not available');
                return;
              }
              if (!mapsUrl) {
                toast.error(t('orderCard.missingAddress') || 'Delivery address not available');
                return;
              }
              void openExternalUrl(mapsUrl);
            }}
            className={`absolute right-0 top-1/2 -translate-y-1/2 p-4 flex items-center justify-center ${isEnabled ? 'cursor-pointer active:scale-95 active:bg-white/10 rounded-full transition-all' : 'cursor-not-allowed opacity-40'}`}
            role="button"
            aria-label={isEnabled ? (t('orderCard.getDirections') || 'Get Directions') : disabledReason}
            aria-disabled={!isEnabled}
          >
            <svg
              width="32"
              height="32"
              viewBox="0 0 24 24"
              fill="none"
              stroke={isEnabled ? '#22c55e' : '#9ca3af'}
              strokeWidth="2.5"
              strokeLinecap="round"
              strokeLinejoin="round"
            >
              <path d="M21 10c0 7-9 13-9 13s-9-6-9-13a9 9 0 0 1 18 0z" />
              <circle cx="12" cy="10" r="3" />
            </svg>
          </div>
        );
      })()}

      {/* Quick Actions - Order Status Controls */}
      {showQuickActions && onStatusChange && onDriverAssign && (
        <div className={`mt-4 pt-4 border-t ${resolvedTheme === 'light' ? 'border-(--pos-s-border)' : 'border-white/10'
          }`}>
          <OrderStatusControls
            order={order}
            onStatusChange={onStatusChange}
            onDriverAssign={onDriverAssign}
            onConvertToPickup={onConvertToPickup}
            disabled={false}
          />
        </div>
      )}
    </div>
  );
});

OrderCard.displayName = 'OrderCard';
export default OrderCard; 
