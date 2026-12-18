import { isPartiallyRefundedOrder } from '../../../../../shared/pos/orders/order-refund-state';
import twintLogo from '../../../../../shared/payments/assets/twint-logo.png';
import React, { memo } from 'react';
import { useTranslation } from 'react-i18next';
import { Clock3, CreditCard, ShieldCheck, Split } from 'lucide-react';
import { platformRequestedTender, resolvePlatformPaymentPresentation } from '../../../../../shared/platforms/payment-presentation';
import { isFullyRefundedCompletedTable } from '../../../../../shared/pos/orders/returned-table-check';
import { isKioskOriginOrder } from '../../../../../shared/order-approval';
import { kioskRequestedTender, kioskOrderNumberOf } from '../../../../../shared/pos/orders/kiosk-order';
import { useTheme } from '../../contexts/theme-context';
import { useElapsedMinutes } from '../../hooks/useElapsedMinutes';
import { OrderStatusControls } from './OrderStatusControls';
import TableOrderIcon from '../icons/TableOrderIcon';
import { DeliveryScooterIcon, PickupHandBagIcon } from '../icons/OrderTypeGlyphs';
import { CashHandIcon } from '../icons/PaymentMethodIcons';
import type { Order, OrderStatus } from '../../types/orders';
import { driverReturnTime, type DriverReturnMetadata } from '../../types/driverReturn';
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
import { DispatchReadyLine } from '../../features/delivery-dispatch/DispatchReadyLine';
import { formatCurrency } from '../../utils/format';
import { deliveryAddressLine, formatDeliveryStreet } from '../../../../../shared/utils/delivery-address-display';
import { useDeliveryAddressFallback } from '../../hooks/useDeliveryAddressFallback';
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
  kitchenStage,
  // orderIndex is deprecated, using order.order_number instead
}) => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  // Renders this memoized card again when its minute changes; the time, colour and edge below read the clock on render.
  useElapsedMinutes(order.created_at || order.createdAt);

  const getStatusBadgeColor = (status: string) => getOrderStatusBadgeClasses(status);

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

  // Keep the original order glyph beside the order number and fulfillment type.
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
      const label = t('modals.editPaymentMethod.methods.cash', { defaultValue: 'Cash' });
      return (
        <>
          <CashHandIcon className="order-card-cash" label={label} />
          {label}
        </>
      );
    }
    if (method === 'card') {
      const label = t('modals.editPaymentMethod.methods.card', { defaultValue: 'Card' });
      return (
        <>
          <CreditCard size={iconSize} className="order-card-credit" role="img" aria-label={label} />
          {label}
        </>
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
  const isDelivery = orderTypeNormalized === 'delivery';
  const isPickup = ['pickup', 'takeaway', 'takeout', 'take_away', 'pick_up', 'pick-up'].includes(orderTypeNormalized);
  const address = isDelivery ? deliveryAddressLine(order.delivery_address, order.deliveryAddress, order.address) : '';
  const fallback = useDeliveryAddressFallback(order.id, String(customerPhoneNormalized), isDelivery && !address);
  const street = formatDeliveryStreet(address, fallback?.address);
  const paymentMethodNormalized = (order.payment_method || order.paymentMethod || '').toString().trim().toLowerCase();
  const paymentMethodPresentation =
    paymentMethodNormalized === 'split' ||
    paymentMethodNormalized === 'mixed'
      ? 'split'
      : paymentMethodNormalized;
  // Founder 31/10: the order type, translated (dine-in showed raw), sits on the order number's line.
  const orderTypeKey =
    orderTypeNormalized === 'dine-in' || orderTypeNormalized === 'dine_in' || orderTypeNormalized === 'table'
      ? 'dineIn'
      : orderTypeNormalized === 'room_service'
        ? 'roomService'
        : orderTypeNormalized;
  const orderTypeLabel = orderTypeKey ? t(`orders.type.${orderTypeKey}`, { defaultValue: orderTypeKey }) : '';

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
  const isBox = isBoxOrder(order);
  const orderPlugin = isBox ? 'box' : (order.plugin || order.order_plugin || order.platform || order.order_platform || '');
  const isExternal = isExternalPlatform(orderPlugin);
  const isKiosk = isKioskOriginOrder(order) || (!isExternal && !!kioskOrderNumberOf(order));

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

  return (
    <div
      data-theme={resolvedTheme}
      data-selected={isSelected}
      className={`order-card-glass relative cursor-pointer touch-feedback border ${deliveryOlderThan40
        ? 'border-red-600 order-card-overdue-pulse'
        : 'border-transparent'
      } border-l-4 ${deliveryOlderThan40 ? 'border-l-red-500' : leftEdgeColorClass} ${isSelected ? 'ring-2 ring-inset ring-(--pos-s-sel-bg) scale-[0.98]' : ''
      }`}
      onClick={() => onSelect(order.id)}
      onDoubleClick={() => onDoubleClick?.(order.id)}
    >
      <OrderSyncMark orderId={order.id} onOpen={onDoubleClick ? () => onDoubleClick(order.id) : undefined} />
      <div className="order-card-row">
        <div className="order-card-identity">
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
            <OrderTypeIcon orderType={orderTypeNormalized} />
            <span className="text-base sm:text-xl font-bold">{formatOrderNumber()}</span>
            {orderTypeLabel && (
              <span data-testid="order-card-type" className="order-card-muted text-sm sm:text-base font-semibold">
                {orderTypeLabel}
              </span>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-2">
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
              <span className={`order-card-time inline-flex items-center gap-1.5 text-sm sm:text-base font-semibold ${getTimeColorClass(order.created_at || order.createdAt)}`}>
                <Clock3 size={16} aria-hidden="true" />
                {t('orders.time.minutes', { minutes: getElapsedMinutes(order.created_at || order.createdAt) })}
              </span>
            )}
            <OrderRoutingBadge routingPath={order.routing_path} />
            {visibleKitchenStage && <KitchenStageBadge phase={visibleKitchenStage} />}
            {isBox && (order.is_test === true || order.is_test === 1 || order.isTest === true
              || order.integration_environment === 'sandbox' || order.integrationEnvironment === 'sandbox') && (
              <span data-testid="box-test-order-badge" className="text-xs font-semibold text-amber-700 dark:text-amber-300">
                {t('boxOrder.testOrder', { defaultValue: 'TEST · SANDBOX' })}
              </span>
            )}
          </div>
          {isKiosk ? (
            <svg viewBox="0 0 106 44" role="img" aria-label="Kiosk" data-brand="kiosk"
              className="order-card-channel order-card-brand" fill="currentColor">
              <g fill="none" stroke="currentColor" strokeWidth="2.3" strokeLinecap="round" strokeLinejoin="round">
                <rect x="3" y="3" width="23" height="31" rx="4" />
                <path d="M9 40h11m-6-6v6M11 9h7M18 21l10 4-4 2 4 5-3 2-4-6-2 3z" />
                <path d="M12 20h-2m4-4-2-2m6 1v-2" />
              </g>
              <text x="35" y="29" fontSize="21" fontWeight="800" letterSpacing=".25">KIOSK</text>
            </svg>
          ) : isExternal && (
            <PluginIcon plugin={orderPlugin} size={28} className="order-card-channel" orderCardTheme={resolvedTheme} showTooltip={false} />
          )}
        </div>

        {isDelivery && (
          <div className="order-card-address" data-testid="order-card-address">
            {incompleteWolt ? t('woltOrder.missingDetails') : street || (
              <span className="order-card-muted text-sm font-normal">
                {customerPhoneNormalized && !fallback
                  ? t('orderCard.loadingAddress')
                  : t('orderCard.addressNotAvailable')}
              </span>
            )}
          </div>
        )}
        {!isDelivery && !isPickup && (
          <div className="order-card-address">
            {customerNameNormalized}
            {customerPhoneNormalized && <div className="order-card-muted text-xs">{customerPhoneNormalized}</div>}
          </div>
        )}

        <div className="order-card-total">
          <span className="text-base sm:text-xl font-bold">
            {incompleteWolt ? '—' : formatCurrency(totalNormalized, order.currency ?? null)}
          </span>
          {!showPaymentPending && (
            <div className="order-card-method">
              {platformPaymentPresentation ? (
                <ShieldCheck
                  width={20}
                  height={20}
                  className="text-cyan-500"
                  strokeWidth={2}
                  role="img"
                  aria-label={platformPaymentA11y}
                />
              ) : <PaymentMethodIcon method={paymentMethodPresentation} />}
            </div>
          )}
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

      {/* Dispatch messages retain their own line, outside the street column. */}
      {isDelivery && showReturn && (
        <div className="mt-1 text-xs font-medium text-amber-800 dark:text-amber-300">
          {t('driverReturn.card', {
            driver: returned.driver,
            reason: t(`driverReturn.reasons.${returned.reason}`),
            time: driverReturnTime(returned.returnedAt),
          })}
        </div>
      )}
      {isDelivery && isDeliveredOrCompleted && (driverIdNormalized || driverNameNormalized) && (
        <div className="mt-1 flex items-center gap-1 text-xs font-medium text-green-700 dark:text-green-300">
          <DeliveryScooterIcon className="h-5 w-5" />
          {driverNameNormalized || t('orderCard.driverAssigned', 'Driver Assigned')}
        </div>
      )}
      {isDelivery && (driverIdNormalized ? <DriverAcceptanceLine order={order} /> : <DispatchReadyLine order={order} />)}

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
