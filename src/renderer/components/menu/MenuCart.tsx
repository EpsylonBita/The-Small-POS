import type { CouponEligibility } from '../../utils/couponErrors';
import { getStoreCurrency } from '../../utils/store-currency';
import React from 'react';
import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import { useTranslation } from 'react-i18next';
import { Trash2, AlertTriangle, Ban, Ticket, X, Loader2, Plus, ScanLine, Gift, CheckSquare, Square, Percent, RotateCcw, Award, MapPin } from 'lucide-react';
import { EmptyCartIllustration } from '../icons/EmptyCartIllustration';
import { useI18n } from '../../contexts/i18n-context';
import { useOnBarcodeScan } from '../../contexts/barcode-scanner-context';
import { useLoyaltyReader } from '../../hooks/useLoyaltyReader';
import { formatCurrency } from '../../utils/format';
import { canCheckoutWithDeliveryFeeStatus, type DeliveryFeeStatus } from '../../utils/delivery-fee';
import { parseMoneyInputValue } from '../../utils/moneyInput';
import { CentsMoneyInput } from '../ui/CentsMoneyInput';
import { OfflineDeliveryZonePicker } from './OfflineDeliveryZonePicker';
import type { ManualDeliveryZoneOption } from '../../../../../shared/utils/offline-delivery-zone';
import {
  applyDiscountToCartLines,
  clearDiscountFromCartLines,
  getCartLineTotal,
  roundMoney,
  type CartLineDiscountMode,
} from '../../utils/cart-line-discounts';
import { getBridge } from '../../../lib';
import toast from 'react-hot-toast';
import { ChangingValue } from '../ui/ChangingValue';
import {
  desktopRetailStockVerdict,
  loadBlockOverselling,
  loadUnsyncedRetailQuantities,
  orderLineStockLine,
  orderStockLines,
  refuseOversell,
  snapshotRetailStock,
} from '../../services/retail-stock-guard';

const BATCH_SELECT_HOLD_DURATION_MS = 650;
const LINE_PRICE_HOLD_DURATION_MS = 5000;
const LINE_PRICE_HOLD_TICK_MS = 100;

export interface CartItem {
  id: string | number;
  name: string;
  quantity: number;
  price: number;
  unitPrice?: number;
  unit_price?: number;
  totalPrice: number;
  total_price?: number;
  originalUnitPrice?: number | null;
  original_unit_price?: number | null;
  isPriceOverridden?: boolean;
  is_price_overridden?: boolean;
  discount?: number;
  discountAmount?: number;
  discount_amount?: number;
  discountBaseUnitPrice?: number;
  discountBaseTotalPrice?: number;
  lineDiscountMode?: CartLineDiscountMode;
  lineDiscountValue?: number;
  categoryName?: string; // Main category (e.g., "Crepes", "Waffles")
  flavorType?: 'savory' | 'sweet' | null; // Flavor type for display
  customizations?: Array<{
    ingredient: {
      id: string;
      name: string;
      name_en?: string;
      name_el?: string;
      price?: number;
      pickup_price?: number;
      delivery_price?: number;
      category_name?: string;
    };
    quantity: number;
    isLittle?: boolean;
    isWithout?: boolean;
  }>;
  notes?: string;
  is_offer_reward?: boolean;
  auto_added_by_offer?: boolean;
  offer_id?: string;
  offer_name?: string;
  reward_item_id?: string;
  reward_item_category_id?: string | null;
  reward_source_item_id?: string | null;
  reward_source_category_id?: string | null;
  reward_signature?: string;
}

export interface AppliedCoupon extends CouponEligibility {
  id: string;
  code: string;
  discount_type: 'percentage' | 'fixed_amount';
  discount_value: number;
}

export interface AppliedLoyaltyRedemption {
  customerId: string;
  customerName?: string | null;
  pointsRedeemed: number;
  discountAmount: number;
  pointsBalance?: number;
  tier?: string | null;
}

interface MenuCartProps {
  cartItems: CartItem[];
  onCheckout: () => void;
  onUpdateCart: (items: CartItem[]) => void;
  onEditItem?: (item: CartItem) => void;
  onRemoveItem?: (itemId: string | number) => void;
  discountPercentage?: number;
  manualDiscountMode?: 'percentage' | 'fixed';
  manualDiscountValue?: number;
  maxDiscountPercentage?: number;
  onDiscountChange?: (percentage: number) => void;
  onManualDiscountChange?: (mode: 'percentage' | 'fixed', value: number) => void;
  editMode?: boolean; // When true, shows "Save Changes" instead of "Complete Order"
  /** The finish button's words when not «Ολοκλήρωση παραγγελίας» (a salon sale: «Ολοκλήρωση πώλησης»). */
  completeLabel?: string;
  isSaving?: boolean; // When true, shows loading state on save button
  submissionBlocked?: boolean; // A retained original needs verification before another submission
  orderType?: 'pickup' | 'delivery' | 'dine-in'; // Order type for minimum order validation
  minimumOrderAmount?: number; // Minimum order amount for delivery zones
  deliveryFee?: number;
  deliveryFeeStatus?: DeliveryFeeStatus;
  /**
   * Shown with the "zone not checked" notice: re-opens the address so the
   * cashier can pick it from the suggestions. Without it the notice still
   * tells the cashier what to do.
   */
  onRepickDeliveryAddress?: () => void;
  /**
   * Offline week Ω6β: offline, an address that cannot be located gets its
   * zone from the cashier. While set, the cart shows the zone choice instead
   * of the "zone not checked" notice; checkout waits for a choice
   * (deliveryFeeStatus 'requires_zone_choice').
   */
  deliveryZoneChoice?: {
    options: ManualDeliveryZoneOption[];
    loading: boolean;
    selectedZoneId: string | null;
    onChoose: (zoneId: string) => void;
  } | null;
  allowManualDeliveryFee?: boolean;
  manualDeliveryFeeValue?: number;
  onManualDeliveryFeeChange?: (value: number) => void;
  // Coupon props
  appliedCoupon?: AppliedCoupon | null;
  onApplyCoupon?: (code: string) => void;
  onRemoveCoupon?: () => void;
  couponDiscount?: number;
  isValidatingCoupon?: boolean;
  couponError?: string | null;
  // Loyalty redemption props
  loyaltyRedemption?: AppliedLoyaltyRedemption | null;
  loyaltyDiscount?: number;
  loyaltyRedeemAvailable?: boolean;
  loyaltyRedeemLoading?: boolean;
  loyaltyRedeemDisabledReason?: string | null;
  loyaltyRedeemablePoints?: number;
  loyaltyRedeemableAmount?: number;
  onOpenLoyaltyRedeem?: () => void;
  onRemoveLoyaltyRedemption?: () => void;
  offerDiscountAmount?: number;
  matchedOfferNames?: string[];
  // Manual item props
  onAddManualItem?: (price: number, name?: string) => void;
  onLinePriceChange?: (itemId: string | number, newUnitPrice: number) => void;
  ghostModeFeatureEnabled?: boolean;
  ghostModeArmed?: boolean;
}

export const MenuCart: React.FC<MenuCartProps> = ({
  cartItems,
  onCheckout,
  onUpdateCart,
  onEditItem,
  onRemoveItem,
  discountPercentage = 0,
  manualDiscountMode = 'percentage',
  manualDiscountValue = 0,
  maxDiscountPercentage = 30,
  onDiscountChange,
  onManualDiscountChange,
  editMode = false,
  completeLabel,
  isSaving = false,
  submissionBlocked = false,
  orderType,
  minimumOrderAmount = 0,
  deliveryFee = 0,
  deliveryFeeStatus = 'resolved',
  onRepickDeliveryAddress,
  deliveryZoneChoice = null,
  allowManualDeliveryFee = false,
  manualDeliveryFeeValue = 0,
  onManualDeliveryFeeChange,
  appliedCoupon,
  onApplyCoupon,
  onRemoveCoupon,
  couponDiscount = 0,
  isValidatingCoupon = false,
  couponError,
  loyaltyRedemption = null,
  loyaltyDiscount,
  loyaltyRedeemAvailable = false,
  loyaltyRedeemLoading = false,
  loyaltyRedeemDisabledReason,
  loyaltyRedeemablePoints = 0,
  loyaltyRedeemableAmount = 0,
  onOpenLoyaltyRedeem,
  onRemoveLoyaltyRedemption,
  offerDiscountAmount = 0,
  matchedOfferNames = [],
  onAddManualItem,
  onLinePriceChange,
  ghostModeFeatureEnabled = false,
  ghostModeArmed = false,
}) => {
  const { t } = useTranslation();
  const cartItemsRef = React.useRef(cartItems);
  cartItemsRef.current = cartItems;
  // Existing order quantities have already left stock (or are counted by
  // the unsynced-sales command). Only additions made during this edit need
  // more stock. An empty cart marks the parent's next order load.
  const editStockBaseline = React.useRef<ReturnType<typeof orderStockLines> | null>(null);
  if (!editMode || cartItems.length === 0) editStockBaseline.current = null;
  else if (!editStockBaseline.current) editStockBaseline.current = orderStockLines(cartItems);

  /**
   * `retail.block_overselling` on retail lines (salon tickets, kept retail
   * lines): true when the shared rule refuses a line at its next quantity
   * (`increase`) or at its current one (the final check before payment).
   * These lines carry no stock, so it comes from the product snapshot; an
   * unknown stock never blocks. Edits check only quantities added beyond
   * the original order, whose stock is already deducted or held unsynced.
   */
  const retailStockRefused = React.useCallback(async (lineIds: Array<string | number>, increase: boolean): Promise<boolean> => {
    if (!(await loadBlockOverselling())) return false;
    const unsynced = await loadUnsyncedRetailQuantities({ force: !increase });
    for (const lineId of lineIds) {
      const before = cartItemsRef.current.find(line => line.id === lineId);
      const stockLine = before ? orderLineStockLine(before) : null;
      if (!stockLine?.retailProductId || stockLine.isDeposit) continue;
      const stock = await snapshotRetailStock(stockLine.retailProductId, stockLine.retailVariantId);
      const cart = cartItemsRef.current;
      const line = cart.find(candidate => candidate.id === lineId);
      if (!line) continue;
      const baseline = editMode ? editStockBaseline.current ?? [] : [];
      const originalQuantity = baseline.find(original => original.id === String(line.id))?.quantity ?? 0;
      const previousQuantity = Math.max(0, line.quantity - originalQuantity);
      const verdict = desktopRetailStockVerdict({
        blockOverselling: true,
        productId: stockLine.retailProductId,
        variantId: stockLine.retailVariantId,
        stock,
        nextQuantity: Math.max(0, line.quantity + (increase ? 1 : 0) - originalQuantity),
        editedLineId: String(line.id),
        previousQuantity: increase ? previousQuantity : undefined,
        lines: orderStockLines(cart).map(candidate => ({ ...candidate, quantity: Math.max(0,
          candidate.quantity - (baseline.find(original => original.id === candidate.id)?.quantity ?? 0)) })),
        unsynced,
      });
      const unit = (line as { unit_of_measure?: string; unitOfMeasure?: string }).unit_of_measure
        ?? (line as { unitOfMeasure?: string }).unitOfMeasure;
      if (refuseOversell(t, verdict, unit)) return true;
    }
    return false;
  }, [editMode, t]);

  const handleCheckoutClick = React.useCallback(() => {
    const retailLineIds = cartItems.filter(line => orderLineStockLine(line)).map(line => line.id);
    if (retailLineIds.length === 0) {
      onCheckout();
      return;
    }
    void retailStockRefused(retailLineIds, false).then(refused => {
      if (!refused) onCheckout();
    });
  }, [cartItems, editMode, onCheckout, retailStockRefused]);

  // Deduplicate cart items by ID to prevent React key warnings
  // This is a safety measure in case duplicates somehow make it into the cart
  const uniqueCartItems = React.useMemo(() => {
    const seen = new Set<string | number>();
    return cartItems.filter(item => {
      if (seen.has(item.id)) {
        console.warn('Duplicate cart item detected:', item.id);
        return false;
      }
      seen.add(item.id);
      return true;
    });
  }, [cartItems]);
  const { language } = useI18n();

  const [couponInput, setCouponInput] = React.useState('');
  const [isCouponModalOpen, setIsCouponModalOpen] = React.useState(false);
  const [showManualInput, setShowManualInput] = React.useState(false);
  const [manualPrice, setManualPrice] = React.useState('');
  const [manualName, setManualName] = React.useState('');
  const [manualDeliveryFeeInput, setManualDeliveryFeeInput] = React.useState('');
  const [isDiscountModalOpen, setIsDiscountModalOpen] = React.useState(false);
  const [discountModeDraft, setDiscountModeDraft] = React.useState<'percentage' | 'fixed'>(
    onManualDiscountChange ? manualDiscountMode : 'percentage'
  );
  const [discountDraft, setDiscountDraft] = React.useState<number>(
    onManualDiscountChange ? manualDiscountValue : discountPercentage || 0
  );
  const [discountManualInput, setDiscountManualInput] = React.useState<string>('');
  const [editingLineItemId, setEditingLineItemId] = React.useState<string | number | null>(null);
  const [linePriceDraft, setLinePriceDraft] = React.useState<string>('');
  const [holdingLineItemId, setHoldingLineItemId] = React.useState<string | number | null>(null);
  const [linePriceHoldProgress, setLinePriceHoldProgress] = React.useState<number>(0);
  const [isSelectionMode, setIsSelectionMode] = React.useState(false);
  const [selectedCartItemIds, setSelectedCartItemIds] = React.useState<Set<string | number>>(
    () => new Set()
  );
  const [isLineDiscountModalOpen, setIsLineDiscountModalOpen] = React.useState(false);
  const [lineDiscountModeDraft, setLineDiscountModeDraft] = React.useState<CartLineDiscountMode>('percentage');
  const [lineDiscountDraft, setLineDiscountDraft] = React.useState<number>(0);
  const [lineDiscountManualInput, setLineDiscountManualInput] = React.useState<string>('');
  const selectionHoldPointerIdRef = React.useRef<number | null>(null);
  const selectionHoldTriggeredRef = React.useRef(false);
  const selectionHoldTimeoutRef = React.useRef<ReturnType<typeof setTimeout> | null>(null);
  const holdStartAtRef = React.useRef<number | null>(null);
  const holdItemSnapshotRef = React.useRef<string | null>(null);
  const holdPointerIdRef = React.useRef<number | null>(null);
  const holdTimeoutRef = React.useRef<ReturnType<typeof setTimeout> | null>(null);
  const holdProgressIntervalRef = React.useRef<ReturnType<typeof setInterval> | null>(null);
  const couponInputRef = React.useRef<HTMLInputElement | null>(null);

  const discountPresetValues = React.useMemo(() => (
    Array.from({ length: 10 }, (_, index) => (index + 1) * 10)
  ), []);

  React.useEffect(() => {
    const mode = onManualDiscountChange ? manualDiscountMode : 'percentage';
    const value = onManualDiscountChange ? manualDiscountValue : discountPercentage || 0;
    setDiscountModeDraft(mode);
    setDiscountDraft(value || 0);
    setDiscountManualInput(value ? String(value) : '');
  }, [manualDiscountMode, manualDiscountValue, discountPercentage, onManualDiscountChange]);

  React.useEffect(() => {
    if (!isDiscountModalOpen && !isCouponModalOpen && !isLineDiscountModalOpen) {
      return;
    }

    const onEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setIsDiscountModalOpen(false);
        setIsCouponModalOpen(false);
        setIsLineDiscountModalOpen(false);
      }
    };

    window.addEventListener('keydown', onEscape);
    return () => {
      window.removeEventListener('keydown', onEscape);
    };
  }, [isDiscountModalOpen, isCouponModalOpen, isLineDiscountModalOpen]);

  React.useEffect(() => {
    if (!isCouponModalOpen) {
      return;
    }
    if (appliedCoupon) {
      setIsCouponModalOpen(false);
      setCouponInput('');
    }
  }, [isCouponModalOpen, appliedCoupon]);

  React.useEffect(() => {
    if (!isCouponModalOpen) {
      return;
    }

    const focusTimer = window.setTimeout(() => {
      couponInputRef.current?.focus();
    }, 20);

    return () => {
      window.clearTimeout(focusTimer);
    };
  }, [isCouponModalOpen]);

  React.useEffect(() => {
    if (!allowManualDeliveryFee) {
      setManualDeliveryFeeInput('');
      return;
    }

    const normalized = Math.max(0, manualDeliveryFeeValue || 0);
    setManualDeliveryFeeInput(
      normalized > 0 ? normalized.toFixed(2) : ''
    );
  }, [allowManualDeliveryFee, manualDeliveryFeeValue]);

  useOnBarcodeScan((barcode) => {
    if (!isCouponModalOpen || !onApplyCoupon) {
      return;
    }
    const scannedCode = (barcode || '').trim().toUpperCase();
    if (!scannedCode) {
      return;
    }
    setCouponInput(scannedCode);
    onApplyCoupon(scannedCode);
  }, [isCouponModalOpen, onApplyCoupon]);

  const handleLoyaltyCardScanned = React.useCallback(async (card: { uid: string }) => {
    const uid = (card?.uid || '').trim().toUpperCase();
    if (!uid) return;

    // If the coupon modal is open, fall through to apply the card UID as a coupon code
    if (isCouponModalOpen && onApplyCoupon) {
      setCouponInput(uid);
      onApplyCoupon(uid);
      return;
    }

    // Otherwise, perform a loyalty card lookup via IPC
    try {
      const bridge = getBridge();
      const result = await bridge.loyalty.lookupByCard(uid) as any;
      if (result?.success && result?.customer) {
        toast.success(t('loyalty.customerFound', { name: result.customer.customer_name || '', defaultValue: 'Loyalty customer found: {{name}}' }));
        if (result.customer.points_balance > 0) {
          toast(t('loyalty.balanceInfo', { points: result.customer.points_balance, defaultValue: 'Balance: {{points}} points' }), { icon: '\uD83C\uDF81' });
        }
      } else {
        toast.error(t('loyalty.cardNotFound', 'Card not linked to any loyalty account'));
      }
    } catch (err) {
      console.warn('[MenuCart] Loyalty card lookup failed:', err);
    }
  }, [isCouponModalOpen, onApplyCoupon, t]);

  const loyaltyFeatureEnabled = Boolean(onOpenLoyaltyRedeem || loyaltyRedemption);
  const { start: startLoyaltyReader } = useLoyaltyReader(
    isCouponModalOpen && loyaltyFeatureEnabled,
    loyaltyFeatureEnabled ? handleLoyaltyCardScanned : undefined,
  );

  const clearSelectionHoldTimer = React.useCallback(() => {
    if (selectionHoldTimeoutRef.current) {
      clearTimeout(selectionHoldTimeoutRef.current);
      selectionHoldTimeoutRef.current = null;
    }
    selectionHoldPointerIdRef.current = null;
  }, []);

  const exitSelectionMode = React.useCallback(() => {
    clearSelectionHoldTimer();
    selectionHoldTriggeredRef.current = false;
    setIsSelectionMode(false);
    setSelectedCartItemIds(new Set());
    setIsLineDiscountModalOpen(false);
  }, [clearSelectionHoldTimer]);

  const enterSelectionMode = React.useCallback((itemId: string | number) => {
    selectionHoldTriggeredRef.current = true;
    setIsSelectionMode(true);
    setSelectedCartItemIds(new Set([itemId]));
  }, []);

  const startSelectionHold = React.useCallback(
    (event: React.PointerEvent<HTMLDivElement>, itemId: string | number) => {
      if (event.pointerType === 'mouse' && event.button !== 0) {
        return;
      }

      clearSelectionHoldTimer();
      selectionHoldTriggeredRef.current = false;
      selectionHoldPointerIdRef.current = event.pointerId;
      try {
        event.currentTarget.setPointerCapture(event.pointerId);
      } catch {}

      selectionHoldTimeoutRef.current = setTimeout(() => {
        enterSelectionMode(itemId);
        clearSelectionHoldTimer();
      }, BATCH_SELECT_HOLD_DURATION_MS);
    },
    [clearSelectionHoldTimer, enterSelectionMode]
  );

  const handleSelectionPointerEnd = React.useCallback(
    (event: React.PointerEvent<HTMLDivElement>) => {
      if (
        selectionHoldPointerIdRef.current !== null &&
        event.pointerId !== selectionHoldPointerIdRef.current
      ) {
        return;
      }
      clearSelectionHoldTimer();
      if (selectionHoldTriggeredRef.current) {
        window.setTimeout(() => {
          selectionHoldTriggeredRef.current = false;
        }, 0);
      }
    },
    [clearSelectionHoldTimer]
  );

  const toggleSelectedCartItem = React.useCallback((itemId: string | number) => {
    setSelectedCartItemIds((prev) => {
      const next = new Set(prev);
      if (next.has(itemId)) {
        next.delete(itemId);
      } else {
        next.add(itemId);
      }
      return next;
    });
  }, []);

  const clearHoldTimers = React.useCallback(() => {
    if (holdTimeoutRef.current) {
      clearTimeout(holdTimeoutRef.current);
      holdTimeoutRef.current = null;
    }
    if (holdProgressIntervalRef.current) {
      clearInterval(holdProgressIntervalRef.current);
      holdProgressIntervalRef.current = null;
    }
  }, []);

  const cancelLinePriceHold = React.useCallback(() => {
    clearHoldTimers();
    holdStartAtRef.current = null;
    holdItemSnapshotRef.current = null;
    holdPointerIdRef.current = null;
    setHoldingLineItemId(null);
    setLinePriceHoldProgress(0);
  }, [clearHoldTimers]);

  const closeLinePriceModal = React.useCallback(() => {
    setEditingLineItemId(null);
    setLinePriceDraft('');
  }, []);

  const openLinePriceModal = React.useCallback((itemId: string | number, unitPrice: number) => {
    setEditingLineItemId(itemId);
    setLinePriceDraft(unitPrice.toFixed(2));
  }, []);

  const applyLinePriceDraft = React.useCallback(() => {
    if (editingLineItemId === null) {
      return;
    }

    const next = linePriceDraft.trim() ? parseMoneyInputValue(linePriceDraft) : Number.NaN;
    if (!Number.isFinite(next) || next < 0) {
      return;
    }

    const targetItem = cartItems.find((ci) => ci.id === editingLineItemId);
    if (!targetItem) {
      closeLinePriceModal();
      return;
    }

    const baselinePrice =
      targetItem.unitPrice ||
      targetItem.price ||
      ((targetItem.totalPrice || 0) / Math.max(targetItem.quantity || 1, 1));

    if (onLinePriceChange) {
      onLinePriceChange(editingLineItemId, next);
    } else {
      const updatedItems = cartItems.map(ci =>
        ci.id === editingLineItemId
          ? {
              ...ci,
              price: next,
              unitPrice: next,
              unit_price: next,
              totalPrice: roundMoney(next * ci.quantity),
              total_price: roundMoney(next * ci.quantity),
              originalUnitPrice: ci.originalUnitPrice ?? baselinePrice,
              original_unit_price: ci.originalUnitPrice ?? baselinePrice,
              isPriceOverridden:
                Math.abs(next - (ci.originalUnitPrice ?? baselinePrice)) > 0.0001,
              is_price_overridden:
                Math.abs(next - (ci.originalUnitPrice ?? baselinePrice)) > 0.0001,
              discount: 0,
              discountAmount: 0,
              discount_amount: 0,
              discountBaseUnitPrice: undefined,
              discountBaseTotalPrice: undefined,
              lineDiscountMode: undefined,
              lineDiscountValue: undefined,
            }
          : ci
      );
      onUpdateCart(updatedItems);
    }

    closeLinePriceModal();
  }, [editingLineItemId, linePriceDraft, cartItems, onLinePriceChange, onUpdateCart, closeLinePriceModal]);

  const startLinePriceHold = React.useCallback(
    (
      event: React.PointerEvent<HTMLButtonElement>,
      itemId: string | number,
      unitPrice: number,
      holdSnapshot: string
    ) => {
      if (event.pointerType === 'mouse' && event.button !== 0) {
        return;
      }

      event.stopPropagation();
      cancelLinePriceHold();
      holdPointerIdRef.current = event.pointerId;
      try {
        event.currentTarget.setPointerCapture(event.pointerId);
      } catch {}
      setHoldingLineItemId(itemId);
      holdStartAtRef.current = Date.now();
      holdItemSnapshotRef.current = holdSnapshot;
      setLinePriceHoldProgress(0);

      holdProgressIntervalRef.current = setInterval(() => {
        if (holdStartAtRef.current === null) {
          return;
        }
        const elapsed = Date.now() - holdStartAtRef.current;
        const progress = Math.min(99, (elapsed / LINE_PRICE_HOLD_DURATION_MS) * 100);
        setLinePriceHoldProgress(progress);
      }, LINE_PRICE_HOLD_TICK_MS);

      holdTimeoutRef.current = setTimeout(() => {
        setLinePriceHoldProgress(100);
        openLinePriceModal(itemId, unitPrice);
        cancelLinePriceHold();
      }, LINE_PRICE_HOLD_DURATION_MS);
    },
    [cancelLinePriceHold, openLinePriceModal]
  );

  const handleLinePricePointerEnd = React.useCallback(
    (event: React.PointerEvent<HTMLButtonElement>) => {
      event.stopPropagation();
      if (holdPointerIdRef.current !== null && event.pointerId !== holdPointerIdRef.current) {
        return;
      }
      cancelLinePriceHold();
    },
    [cancelLinePriceHold]
  );

  React.useEffect(() => {
    if (editingLineItemId === null) {
      return;
    }

    const handleEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        closeLinePriceModal();
      }
    };

    window.addEventListener('keydown', handleEscape);
    return () => {
      window.removeEventListener('keydown', handleEscape);
    };
  }, [editingLineItemId, closeLinePriceModal]);

  React.useEffect(() => {
    if (holdingLineItemId === null) {
      return;
    }

    const cancelFromWindow = () => cancelLinePriceHold();
    window.addEventListener('blur', cancelFromWindow);
    window.addEventListener('scroll', cancelFromWindow, true);

    return () => {
      window.removeEventListener('blur', cancelFromWindow);
      window.removeEventListener('scroll', cancelFromWindow, true);
    };
  }, [holdingLineItemId, cancelLinePriceHold]);

  React.useEffect(() => {
    if (holdingLineItemId !== null && !cartItems.some((item) => item.id === holdingLineItemId)) {
      cancelLinePriceHold();
    }
  }, [holdingLineItemId, cartItems, cancelLinePriceHold]);

  React.useEffect(() => {
    setSelectedCartItemIds((prev) => {
      if (prev.size === 0) {
        return prev;
      }

      const validIds = new Set(
        cartItems
          .filter((item) => item.is_offer_reward !== true)
          .map((item) => item.id)
      );
      const next = new Set([...prev].filter((id) => validIds.has(id)));
      return next.size === prev.size ? prev : next;
    });
  }, [cartItems]);

  React.useEffect(() => {
    if (isSelectionMode && selectedCartItemIds.size === 0) {
      setIsSelectionMode(false);
      setIsLineDiscountModalOpen(false);
    }
  }, [isSelectionMode, selectedCartItemIds]);

  React.useEffect(() => {
    if (holdingLineItemId === null || holdItemSnapshotRef.current === null) {
      return;
    }

    const heldItem = cartItems.find((item) => item.id === holdingLineItemId);
    if (!heldItem) {
      cancelLinePriceHold();
      return;
    }

    const heldItemUnitPrice =
      heldItem.unitPrice ||
      heldItem.price ||
      ((heldItem.totalPrice || 0) / Math.max(heldItem.quantity || 1, 1));
    const currentSnapshot = `${heldItem.quantity}:${heldItemUnitPrice}:${heldItem.totalPrice || 0}`;

    if (currentSnapshot !== holdItemSnapshotRef.current) {
      cancelLinePriceHold();
    }
  }, [cartItems, holdingLineItemId, cancelLinePriceHold]);

  React.useEffect(() => {
    if (editingLineItemId !== null && !cartItems.some((item) => item.id === editingLineItemId)) {
      closeLinePriceModal();
    }
  }, [editingLineItemId, cartItems, closeLinePriceModal]);

  React.useEffect(() => {
    return () => {
      clearHoldTimers();
      clearSelectionHoldTimer();
    };
  }, [clearHoldTimers, clearSelectionHoldTimer]);

  const parseDiscountInput = (value: string, mode: 'percentage' | 'fixed'): number => {
    if (mode === 'fixed') {
      return parseMoneyInputValue(value);
    }
    const normalized = value.replace(',', '.').trim();
    const parsed = Number.parseFloat(normalized);
    if (!Number.isFinite(parsed)) {
      return 0;
    }
    if (mode === 'percentage') {
      return Math.max(0, Math.min(parsed, 100));
    }
    return Math.max(0, parsed);
  };

  const parseManualPriceValue = React.useCallback((value: string) => {
    return parseMoneyInputValue(value);
  }, []);

  const openDiscountModal = () => {
    const mode = onManualDiscountChange ? manualDiscountMode : 'percentage';
    const current = onManualDiscountChange ? manualDiscountValue : discountPercentage || 0;
    setDiscountModeDraft(mode);
    setDiscountDraft(current);
    setDiscountManualInput(current > 0 ? String(current) : '');
    setIsDiscountModalOpen(true);
  };

  const applyCouponFromModal = React.useCallback(() => {
    if (!onApplyCoupon) {
      return;
    }
    const normalizedCode = couponInput.trim().toUpperCase();
    if (!normalizedCode) {
      return;
    }
    setCouponInput(normalizedCode);
    onApplyCoupon(normalizedCode);
  }, [couponInput, onApplyCoupon]);

  const applyDraftDiscount = () => {
    if (!onDiscountChange && !onManualDiscountChange) {
      return;
    }
    if (onManualDiscountChange) {
      if (discountModeDraft === 'percentage') {
        const nextValue = Math.max(0, Math.min(discountDraft, maxDiscountPercentage));
        onManualDiscountChange('percentage', nextValue);
      } else {
        const nextValue = Math.max(0, Math.min(discountDraft, getSubtotal()));
        onManualDiscountChange('fixed', nextValue);
      }
    } else {
      const nextValue = Math.max(0, Math.min(discountDraft, maxDiscountPercentage));
      onDiscountChange?.(nextValue);
    }
    setIsDiscountModalOpen(false);
  };

  const clearDiscount = () => {
    setDiscountDraft(0);
    setDiscountManualInput('');
    if (onManualDiscountChange) {
      onManualDiscountChange(discountModeDraft, 0);
    } else {
      onDiscountChange?.(0);
    }
    setIsDiscountModalOpen(false);
  };

  const isDraftOverMax = discountModeDraft === 'percentage' && discountDraft > maxDiscountPercentage;
  const parsedManualPrice = parseManualPriceValue(manualPrice);
  const canAddManualItem = parsedManualPrice > 0;

  const commitManualItem = React.useCallback(() => {
    if (!onAddManualItem || parsedManualPrice <= 0) {
      return;
    }

    onAddManualItem(parsedManualPrice, manualName.trim() || undefined);
    setManualPrice('');
    setManualName('');
    setShowManualInput(false);
  }, [manualName, onAddManualItem, parsedManualPrice]);

  // Helper function to get localized ingredient name
  const getIngredientName = (ingredient: {
    id: string;
    name: string;
    name_en?: string;
    name_el?: string;
    price?: number;
    pickup_price?: number;
    delivery_price?: number;
  }): string => {
    if (language === 'el' && ingredient.name_el) {
      return ingredient.name_el;
    }
    if (language === 'en' && ingredient.name_en) {
      return ingredient.name_en;
    }
    // Fallback to name_en, then name_el, then name
    return ingredient.name_en || ingredient.name_el || ingredient.name || 'Unknown';
  };

  const getSubtotal = () => {
    return uniqueCartItems.reduce((sum, item) => sum + (item.totalPrice || 0), 0);
  };

  const subtotal = getSubtotal();
  const effectiveDiscountMode = onManualDiscountChange ? manualDiscountMode : 'percentage';
  const effectiveDiscountValue = onManualDiscountChange ? manualDiscountValue : discountPercentage;
  const effectiveDiscountPercentage = effectiveDiscountMode === 'percentage'
    ? Math.max(0, Math.min(effectiveDiscountValue || 0, 100))
    : 0;
  const discountAmount = effectiveDiscountMode === 'percentage'
    ? subtotal * (effectiveDiscountPercentage / 100)
    : Math.min(Math.max(effectiveDiscountValue || 0, 0), subtotal);
  const discountControlEnabled = Boolean(onDiscountChange || onManualDiscountChange);
  const isAppliedDiscountOverMax =
    effectiveDiscountMode === 'percentage' && effectiveDiscountPercentage > maxDiscountPercentage;
  const loyaltyDiscountAmount = Math.max(0, loyaltyDiscount ?? loyaltyRedemption?.discountAmount ?? 0);
  const totalAfterDiscount = Math.max(
    subtotal - offerDiscountAmount - discountAmount - couponDiscount - loyaltyDiscountAmount,
    0,
  );
  const loyaltyControlEnabled = loyaltyFeatureEnabled;
  const cartActionCount = [
    Boolean(onApplyCoupon),
    discountControlEnabled,
    loyaltyControlEnabled,
  ].filter(Boolean).length;
  const cartActionGridClass =
    cartActionCount >= 3
      ? 'grid-cols-3'
      : cartActionCount === 2
        ? 'grid-cols-2'
        : 'grid-cols-1';
  const cartActionIconButtonBaseClass = 'font-semibold antialiased transition-colors flex items-center justify-center rounded-lg bg-transparent border-0 p-0 shadow-none focus:outline-hidden focus:ring-2';
  const safeLoyaltyRedeemablePoints = Math.max(0, Math.trunc(loyaltyRedeemablePoints || 0));
  const safeLoyaltyRedeemableAmount = Math.max(0, loyaltyRedeemableAmount || 0);
  const loyaltyActionTitle = loyaltyRedeemDisabledReason || (
    safeLoyaltyRedeemableAmount > 0
      ? t('menu.cart.loyaltyAvailableTitle', {
          amount: formatCurrency(safeLoyaltyRedeemableAmount),
          points: safeLoyaltyRedeemablePoints,
          defaultValue: '{{points}} pts / {{amount}} available',
        })
      : t('loyalty.redeemTitle', 'Redeem Loyalty Points')
  );
  const discountActionTitle = effectiveDiscountMode === 'percentage'
    ? t('menu.cart.discount', { percent: effectiveDiscountPercentage })
    : t('menu.cart.discountAmount', 'Discount');
  const editingLineItem = editingLineItemId === null
    ? null
    : cartItems.find(item => item.id === editingLineItemId) ?? null;
  const parsedLinePriceDraft = linePriceDraft.trim() ? parseMoneyInputValue(linePriceDraft) : Number.NaN;
  const isLinePriceDraftValid = Number.isFinite(parsedLinePriceDraft) && parsedLinePriceDraft >= 0;
  const selectedCartItemIdsArray = React.useMemo(
    () => Array.from(selectedCartItemIds),
    [selectedCartItemIds]
  );
  const selectableCartItemIds = React.useMemo(
    () => uniqueCartItems
      .filter((item) => item.is_offer_reward !== true)
      .map((item) => item.id),
    [uniqueCartItems]
  );
  const selectedLineSubtotal = uniqueCartItems.reduce(
    (sum, item) => selectedCartItemIds.has(item.id) ? sum + getCartLineTotal(item) : sum,
    0
  );
  const allSelectableSelected =
    selectableCartItemIds.length > 0 &&
    selectableCartItemIds.every((id) => selectedCartItemIds.has(id));
  const isLineDiscountDraftOverMax =
    lineDiscountModeDraft === 'percentage' && lineDiscountDraft > maxDiscountPercentage;
  const canApplyLineDiscount =
    selectedCartItemIdsArray.length > 0 &&
    lineDiscountDraft > 0 &&
    !isLineDiscountDraftOverMax &&
    selectedLineSubtotal > 0;

  const toggleSelectAllCartItems = () => {
    if (allSelectableSelected) {
      setSelectedCartItemIds(new Set());
      return;
    }
    setIsSelectionMode(true);
    setSelectedCartItemIds(new Set(selectableCartItemIds));
  };

  const openLineDiscountModal = () => {
    if (selectedCartItemIdsArray.length === 0) {
      return;
    }
    setLineDiscountModeDraft('percentage');
    setLineDiscountDraft(0);
    setLineDiscountManualInput('');
    setIsLineDiscountModalOpen(true);
  };

  const applySelectedLineDiscount = () => {
    if (!canApplyLineDiscount) {
      return;
    }

    const discountValue =
      lineDiscountModeDraft === 'percentage'
        ? Math.max(0, Math.min(lineDiscountDraft, maxDiscountPercentage))
        : Math.max(0, Math.min(lineDiscountDraft, selectedLineSubtotal));

    onUpdateCart(
      applyDiscountToCartLines(
        cartItems,
        selectedCartItemIdsArray,
        lineDiscountModeDraft,
        discountValue
      )
    );
    toast.success(t('menu.cart.lineDiscountApplied', 'Discount applied to selected items'));
    exitSelectionMode();
  };

  const clearSelectedLineDiscount = () => {
    if (selectedCartItemIdsArray.length === 0) {
      return;
    }

    onUpdateCart(clearDiscountFromCartLines(cartItems, selectedCartItemIdsArray));
    toast.success(t('menu.cart.lineDiscountCleared', 'Selected item discounts cleared'));
    exitSelectionMode();
  };

  // Minimum order validation for delivery orders
  const isDeliveryOrder = orderType === 'delivery';
  const appliedDeliveryFee = isDeliveryOrder
    ? (allowManualDeliveryFee
        ? Math.max(0, manualDeliveryFeeValue || 0)
        : deliveryFeeStatus === 'resolved'
          ? deliveryFee
          : 0)
    : 0;
  const totalWithDeliveryFee = totalAfterDiscount + appliedDeliveryFee;
  const isBelowMinimum = isDeliveryOrder && minimumOrderAmount > 0 && totalAfterDiscount < minimumOrderAmount;
  const shortfall = isBelowMinimum ? minimumOrderAmount - totalAfterDiscount : 0;
  const deliveryFeeDisplay =
    deliveryFeeStatus === 'resolved'
      ? formatCurrency(appliedDeliveryFee)
      : editMode
        ? '—'
        : deliveryFeeStatus === 'not_checked'
          ? t('menu.cart.deliveryFeeZoneNotChecked')
        : deliveryFeeStatus === 'requires_zone_choice'
          ? t('menu.cart.deliveryFeeChooseZone')
        : deliveryFeeStatus === 'requires_selection'
          ? t('menu.cart.deliveryFeeNeedsExactAddress')
          : deliveryFeeStatus === 'out_of_zone'
            ? t('menu.cart.deliveryFeeOutOfZone')
            : deliveryFeeStatus === 'unavailable'
              ? t('menu.cart.deliveryFeeUnavailable')
              : t('menu.cart.calculatingDeliveryFee');
  const isCheckoutBlocked =
    uniqueCartItems.length === 0 ||
    isAppliedDiscountOverMax ||
    isSaving ||
    submissionBlocked ||
    (isBelowMinimum && !editMode) ||
    // A zone that was not checked never blocks the order (founder rule,
    // 2026-09-29): the notice below says so and offers the re-pick.
    (isDeliveryOrder && !allowManualDeliveryFee && !canCheckoutWithDeliveryFeeStatus(deliveryFeeStatus) && !editMode);
  const showOfflineZoneChoice =
    isDeliveryOrder && !allowManualDeliveryFee && !editMode && Boolean(deliveryZoneChoice);
  const showZoneNotCheckedNotice =
    isDeliveryOrder && !allowManualDeliveryFee && !editMode && !showOfflineZoneChoice && deliveryFeeStatus === 'not_checked';

  // Presentation only: reveal conditional blocks without animating cart-line updates (founder 11/11/2026).
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  return (
    // The shadow stays inside the 8 px the menu's clipped column leaves around the cart: a wider
    // one was cut square and read as a frame behind the rounded card (founder 11/11/2026).
    <div
      className="pos-glass-form-card p-0! flex h-full w-full flex-col overflow-hidden rounded-[28px]! text-(--pos-s-fg) shadow-[0_2px_6px_rgba(0,0,0,0.10)]"
    >
      {/* Header - shrink-0 keeps it fixed size */}
      <div className="shrink-0">
        <div className="flex items-center justify-between px-4 py-3">
          <h3 className="text-lg font-semibold liquid-glass-modal-title text-base!">
            {t('menu.cart.header', { count: uniqueCartItems.length })}
          </h3>
          <div className="flex items-center gap-2">
            {isSelectionMode && (
              <>
                <span className="rounded-full px-2.5 py-1 text-xs font-semibold text-amber-800 dark:text-amber-300">
                  {t('menu.cart.selectedCount', '{{count}} selected', {
                    count: selectedCartItemIdsArray.length,
                  })}
                </span>
                <button
                  type="button"
                  onClick={exitSelectionMode}
                  className="pos-glass-field min-h-touch min-w-touch flex items-center justify-center p-1.5 rounded-lg transition-colors liquid-glass-modal-text-muted"
                  aria-label={t('menu.cart.exitSelection', 'Exit selection')}
                >
                  <X className="w-4 h-4" />
                </button>
              </>
            )}
            {onAddManualItem && !isSelectionMode && (
              <button
                onClick={() => setShowManualInput((prev) => !prev)}
                className={`min-h-touch min-w-touch flex items-center justify-center p-1.5 rounded-lg transition-colors ${
                  showManualInput
                    ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                    : 'pos-glass-field liquid-glass-modal-text-muted'
                }`}
                aria-label={t('menu.cart.addManualItem', 'Manual Item')}
              >
                <Plus className="w-4 h-4" />
              </button>
            )}
          </div>
        </div>
        <AnimatePresence initial={false}>
          {isSelectionMode && (
            <motion.div {...revealMotion} className="px-4 pb-3">
              <div className="grid grid-cols-[2.75rem_1fr_1fr] gap-2">
                <button
                  type="button"
                  onClick={toggleSelectAllCartItems}
                  disabled={selectableCartItemIds.length === 0}
                  className="min-h-touch rounded-lg border pos-glass-field liquid-glass-modal-text disabled:cursor-not-allowed disabled:opacity-40 flex items-center justify-center"
                  aria-label={
                    allSelectableSelected
                      ? t('menu.cart.clearSelection', 'Clear selection')
                      : t('menu.cart.selectAll', 'Select all')
                  }
                >
                  {allSelectableSelected ? (
                    <CheckSquare className="w-4 h-4" />
                  ) : (
                    <Square className="w-4 h-4" />
                  )}
                </button>
                <button
                  type="button"
                  onClick={openLineDiscountModal}
                  disabled={selectedCartItemIdsArray.length === 0}
                  className="min-h-touch px-3 rounded-lg border text-sm font-semibold pos-glass-field liquid-glass-modal-text disabled:cursor-not-allowed disabled:opacity-40 flex items-center justify-center gap-2"
                >
                  <Percent className="w-4 h-4" />
                  <span>{t('menu.cart.discountSelectedShort', 'Discount')}</span>
                </button>
                <button
                  type="button"
                  onClick={clearSelectedLineDiscount}
                  disabled={selectedCartItemIdsArray.length === 0}
                  className="min-h-touch px-3 rounded-lg border text-sm font-semibold pos-glass-field liquid-glass-modal-text disabled:cursor-not-allowed disabled:opacity-40 flex items-center justify-center gap-2"
                >
                  <RotateCcw className="w-4 h-4" />
                  <span>{t('menu.cart.clearLineDiscountShort', 'Clear')}</span>
                </button>
              </div>
            </motion.div>
          )}
        </AnimatePresence>
        <AnimatePresence initial={false}>
          {ghostModeArmed && (
            <motion.div {...revealMotion} className="px-4 pb-3">
              <div className="pos-glass-form-card p-3! text-xs font-medium text-amber-800 dark:text-amber-200">
                {t(
                  'menu.cart.ghostModeBanner',
                  'Ghost order armed. This cart will print only, stay hidden in POS, and be saved as a ghost reference order.'
                )}
              </div>
            </motion.div>
          )}
        </AnimatePresence>
        {/* Manual item inline form */}
        <AnimatePresence initial={false}>
          {showManualInput && onAddManualItem && !isSelectionMode && (
            <motion.div {...revealMotion} className="pos-glass-form-card mx-4 mb-3 p-3! space-y-2">
              <AnimatePresence initial={false}>
                {ghostModeFeatureEnabled && !ghostModeArmed && (
                  <motion.p {...revealMotion} className="text-[11px] liquid-glass-modal-text-muted">
                    {t(
                      'menu.cart.ghostModeHint',
                      'Enter name X and price 1 to arm ghost mode for the current cart only.'
                    )}
                  </motion.p>
                )}
              </AnimatePresence>
              <div className="flex gap-2">
                <input
                  type="text"
                  value={manualName}
                  onChange={(e) => setManualName(e.target.value)}
                  placeholder={t('menu.cart.manualNamePlaceholder', 'Item name (optional)')}
                  className="flex-1 px-2.5 py-1.5 text-sm border rounded-lg antialiased liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:border-yellow-400 focus:ring-2 focus:ring-yellow-400"
                />
              </div>
              <div className="flex gap-2">
                <CentsMoneyInput
                  aria-label={t('menu.cart.manualPricePlaceholder', 'Price')}
                  value={manualPrice}
                  onValueChange={setManualPrice}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') {
                      e.preventDefault();
                      commitManualItem();
                    }
                  }}
                  placeholder={`${t('menu.cart.manualPricePlaceholder', 'Price')} (0,00)`}
                  className="flex-1 min-w-0 px-2.5 py-1.5 text-sm border rounded-lg antialiased liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:border-yellow-400 focus:ring-2 focus:ring-yellow-400"
                  autoFocus
                />
                <button
                  onClick={commitManualItem}
                  disabled={!canAddManualItem}
                  className={`min-h-touch shrink-0 whitespace-nowrap px-3 py-1.5 text-sm font-medium rounded-lg transition-colors ${
                    !canAddManualItem
                      ? 'bg-black/10 dark:bg-white/10 text-black/30 dark:text-white/30 cursor-not-allowed'
                      : 'bg-yellow-400 text-black active:bg-yellow-300'
                  }`}
                >
                  {t('menu.cart.manualItemSubmit', 'Add')}
                </button>
              </div>
            </motion.div>
          )}
        </AnimatePresence>
      </div>

      {/* Scrollable Cart Items - flex-1 + min-h-0 allows proper scrolling */}
      <div className="flex-1 min-h-0 overflow-y-auto p-3 touch-scroll scrollbar-hide">
        <AnimatePresence initial={false}>
          {uniqueCartItems.length === 0 ? (
            // Founder 01/11/2026: a better picture than the plain cart glyph (EmptyCartIllustration), in the middle of the
            // cart's empty space.
            <motion.div key="cart-empty" {...revealMotion} data-cart-empty className="flex min-h-full flex-col items-center justify-center py-6 text-center sm:py-8">
              <EmptyCartIllustration className="mx-auto mb-3 w-28 text-(--pos-s-muted) opacity-80 sm:mb-4 sm:w-36" />
              <p className="text-sm sm:text-base antialiased liquid-glass-modal-text-muted">
                {t('menu.cart.empty')}
              </p>
            </motion.div>
          ) : (
            <div className="space-y-3">
              {uniqueCartItems.map((item) => {
                const itemUnitPrice =
                  item.unitPrice ||
                  item.price ||
                  ((item.totalPrice || 0) / Math.max(item.quantity || 1, 1));
                const isHoldingLinePrice = holdingLineItemId === item.id;
                const isPriceOverridden =
                  item.isPriceOverridden || ((item.originalUnitPrice ?? itemUnitPrice) !== itemUnitPrice);
                const isRewardLine = item.is_offer_reward === true;
                const canSelectLine = !isRewardLine;
                const isSelectedLine = selectedCartItemIds.has(item.id);
                const lineDiscountAmount = Math.max(
                  0,
                  Number(item.discountAmount ?? item.discount_amount ?? item.discount ?? 0)
                );

                return (
                <div
                  key={item.id}
                  aria-selected={isSelectionMode ? isSelectedLine : undefined}
                  // Cart lines stay still while quantities change; only conditional notices reveal.
                  className={`p-3 rounded-xl border transition-colors duration-200 ${
                    isSelectionMode && isSelectedLine
                      ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg) shadow-(--pos-s-depth-card)'
                      : 'pos-glass-tap-card border-(--pos-s-border)!'
                  } ${isSelectionMode && canSelectLine ? 'cursor-pointer' : onEditItem && !isRewardLine ? 'cursor-pointer' : ''}`}
                  onPointerDown={(event) => {
                    if (!isSelectionMode && canSelectLine) {
                      startSelectionHold(event, item.id);
                    }
                  }}
                  onPointerUp={handleSelectionPointerEnd}
                  onPointerCancel={handleSelectionPointerEnd}
                  onLostPointerCapture={handleSelectionPointerEnd}
                  onContextMenu={(event) => {
                    if (canSelectLine) {
                      event.preventDefault();
                    }
                  }}
                  onClick={() => {
                    if (selectionHoldTriggeredRef.current) {
                      selectionHoldTriggeredRef.current = false;
                      return;
                    }
                    if (isSelectionMode) {
                      if (canSelectLine) {
                        toggleSelectedCartItem(item.id);
                      }
                      return;
                    }
                    if (!isRewardLine) {
                      onEditItem?.(item);
                    }
                  }}
                >
                  <div className="flex justify-between items-start mb-2">
                    <div className="flex min-w-0 flex-1 items-start gap-2">
                      {isSelectionMode && canSelectLine && (
                        <span
                          className={`mt-0.5 flex h-7 w-7 shrink-0 items-center justify-center rounded-lg border ${
                            isSelectedLine
                              ? 'border-(--pos-s-sel-bg) bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                              : 'border-(--pos-s-border) liquid-glass-modal-text-muted'
                          }`}
                        >
                          {isSelectedLine ? (
                            <CheckSquare className="h-4 w-4" />
                          ) : (
                            <Square className="h-4 w-4" />
                          )}
                        </span>
                      )}
                      <div className="min-w-0 flex-1">
                      {/* Category label */}
                      {item.categoryName && (
                        <div className="text-[11px] uppercase tracking-wider font-semibold mb-0.5 antialiased liquid-glass-modal-text-muted">
                          {item.categoryName}
                        </div>
                      )}
                      {/* Item name (subcategory) */}
                      <h4 className="font-semibold antialiased liquid-glass-modal-text">
                        {item.name}
                      </h4>
                      {isRewardLine && (
                        <div className="mt-1 flex flex-wrap items-center gap-1.5">
                          <span className="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[11px] font-semibold text-emerald-700 dark:text-emerald-300">
                            <Gift className="h-3 w-3" />
                            {t('menu.cart.autoOfferReward', 'Auto reward')}
                          </span>
                          {item.offer_name && (
                            <span className="text-[11px] antialiased liquid-glass-modal-text-muted">
                              {item.offer_name}
                            </span>
                          )}
                        </div>
                      )}
                      </div>
                    </div>
                    <div className="flex items-center gap-2">
                      <div className="text-right">
                        <span className="font-semibold antialiased text-emerald-800 dark:text-emerald-400">
                          {formatCurrency(item.totalPrice || 0)}
                        </span>
                        {lineDiscountAmount > 0 && (
                          <div className="text-[11px] font-semibold text-green-800 dark:text-green-400">
                            -{formatCurrency(lineDiscountAmount)}
                          </div>
                        )}
                      </div>
                      {/* Delete button - positioned away from main click area */}
                      {onRemoveItem && !isRewardLine && (
                        <button
                          onPointerDown={(e) => e.stopPropagation()}
                          onClick={(e) => {
                            e.stopPropagation();
                            onRemoveItem(item.id);
                          }}
                          className="min-h-touch min-w-touch flex items-center justify-center p-1.5 rounded-full active:bg-(--pos-s-surface-2) transition-colors ml-2 text-red-600 dark:text-red-400"
                          aria-label={t('common.actions.delete')}
                        >
                          <Trash2 className="w-4 h-4" />
                        </button>
                      )}
                    </div>
                  </div>
                  {/* Quantity controls */}
                  <div
                    className="flex items-center justify-between mt-2 antialiased liquid-glass-modal-text-muted"
                    onPointerDown={(e) => e.stopPropagation()}
                    onClick={(e) => e.stopPropagation()}
                  >
                    <div className="flex items-center gap-2">
                      <button
                        onClick={(e) => {
                          e.stopPropagation();
                          if (isRewardLine) {
                            return;
                          }
                          if (item.quantity <= 1) {
                            onRemoveItem?.(item.id);
                          } else {
                            const updatedItems = cartItems.map(ci =>
                              ci.id === item.id
                                ? (() => {
                                    const nextQuantity = ci.quantity - 1;
                                    const unitPrice =
                                      ci.unitPrice || ci.price || (ci.totalPrice / ci.quantity);
                                    const nextTotal = roundMoney(unitPrice * nextQuantity);
                                    const discountBaseUnitPrice = ci.discountBaseUnitPrice;
                                    const nextDiscountAmount =
                                      discountBaseUnitPrice !== undefined
                                        ? roundMoney(Math.max(0, (discountBaseUnitPrice - unitPrice) * nextQuantity))
                                        : ci.discountAmount;

                                    return {
                                      ...ci,
                                      quantity: nextQuantity,
                                      totalPrice: nextTotal,
                                      total_price: nextTotal,
                                      discount:
                                        nextDiscountAmount !== undefined ? nextDiscountAmount : ci.discount,
                                      discountAmount: nextDiscountAmount,
                                      discount_amount: nextDiscountAmount,
                                      discountBaseTotalPrice:
                                        discountBaseUnitPrice !== undefined
                                          ? roundMoney(discountBaseUnitPrice * nextQuantity)
                                          : ci.discountBaseTotalPrice,
                                    };
                                  })()
                                : ci
                            );
                            onUpdateCart(updatedItems);
                          }
                        }}
                        disabled={isRewardLine}
                        className="pos-glass-field h-11 w-11 shrink-0 rounded-full flex items-center justify-center font-bold transition-colors liquid-glass-modal-text disabled:cursor-not-allowed disabled:opacity-40"
                      >
                        −
                      </button>
                      <span className="min-w-[24px] text-center font-semibold antialiased liquid-glass-modal-text">{item.quantity}</span>
                      <button
                        onClick={(e) => {
                          e.stopPropagation();
                          if (isRewardLine) {
                            return;
                          }
                          const increase = (source: CartItem[]) => source.map(ci =>
                            ci.id === item.id
                              ? (() => {
                                  const nextQuantity = ci.quantity + 1;
                                  const unitPrice =
                                    ci.unitPrice || ci.price || (ci.totalPrice / ci.quantity);
                                  const nextTotal = roundMoney(unitPrice * nextQuantity);
                                  const discountBaseUnitPrice = ci.discountBaseUnitPrice;
                                  const nextDiscountAmount =
                                    discountBaseUnitPrice !== undefined
                                      ? roundMoney(Math.max(0, (discountBaseUnitPrice - unitPrice) * nextQuantity))
                                      : ci.discountAmount;

                                  return {
                                    ...ci,
                                    quantity: nextQuantity,
                                    totalPrice: nextTotal,
                                    total_price: nextTotal,
                                    discount:
                                      nextDiscountAmount !== undefined ? nextDiscountAmount : ci.discount,
                                    discountAmount: nextDiscountAmount,
                                    discount_amount: nextDiscountAmount,
                                    discountBaseTotalPrice:
                                      discountBaseUnitPrice !== undefined
                                        ? roundMoney(discountBaseUnitPrice * nextQuantity)
                                        : ci.discountBaseTotalPrice,
                                  };
                                })()
                              : ci
                          );
                          // A retail line's + goes through the shared stock rule
                          // (retail.block_overselling); other lines step at once.
                          if (orderLineStockLine(item)) {
                            void retailStockRefused([item.id], true).then(refused => {
                              if (!refused) {
                                const updated = increase(cartItemsRef.current);
                                cartItemsRef.current = updated;
                                onUpdateCart(updated);
                              }
                            });
                            return;
                          }
                          onUpdateCart(increase(cartItems));
                        }}
                        disabled={isRewardLine}
                        className="pos-glass-field h-11 w-11 shrink-0 rounded-full flex items-center justify-center font-bold transition-colors liquid-glass-modal-text disabled:cursor-not-allowed disabled:opacity-40"
                      >
                        +
                      </button>
                    </div>
                    {isRewardLine ? (
                      <span className="rounded-md px-2.5 py-1 text-sm font-medium text-emerald-700 dark:text-emerald-300">
                        {t('menu.cart.freeLabel', 'Free')}
                      </span>
                    ) : (
                      <button
                        type="button"
                        onPointerDown={(event) =>
                          startLinePriceHold(
                            event,
                            item.id,
                            itemUnitPrice || 0,
                            `${item.quantity}:${itemUnitPrice || 0}:${item.totalPrice || 0}`
                          )
                        }
                        onPointerUp={handleLinePricePointerEnd}
                        onPointerCancel={handleLinePricePointerEnd}
                        onLostPointerCapture={handleLinePricePointerEnd}
                        onContextMenu={(event) => event.preventDefault()}
                        onClick={(event) => event.stopPropagation()}
                        className={`min-h-touch relative overflow-hidden px-2.5 py-1 rounded-md text-sm font-medium antialiased transition-colors ${
                          isHoldingLinePrice
                            ? 'text-amber-800 dark:text-amber-300'
                            : 'pos-glass-field liquid-glass-modal-text'
                        }`}
                      >
                        <span className="relative z-1">× {formatCurrency(itemUnitPrice || 0)}</span>
                        {isHoldingLinePrice && (
                          <span
                            className="absolute left-0 bottom-0 h-[2px] bg-(--pos-s-yellow) rounded-full"
                            style={{ width: `${linePriceHoldProgress}%` }}
                          />
                        )}
                      </button>
                    )}
                  </div>
                  {(lineDiscountAmount > 0 || isPriceOverridden) && (
                    <div className="mt-2 flex items-center justify-end gap-1.5" onClick={(e) => e.stopPropagation()}>
                      {lineDiscountAmount > 0 && (
                        <span className="text-[11px] px-2 py-0.5 rounded-full text-green-800 dark:text-green-300">
                          {t('menu.cart.lineDiscountBadge', 'Line discount')}
                        </span>
                      )}
                      {isPriceOverridden && (
                        <span className="text-[11px] px-2 py-0.5 rounded-full text-amber-800 dark:text-amber-300">
                          {t('menu.cart.priceOverridden', 'Overridden')}
                        </span>
                      )}
                    </div>
                  )}
                  {item.customizations && item.customizations.length > 0 && (
                    <div className="mt-3 pt-1">
                      {/* Separate "with" and "without" ingredients */}
                      {(() => {
                        const withIngredients = item.customizations.filter(c => !c.isWithout);
                        const withoutIngredients = item.customizations.filter(c => c.isWithout);

                        return (
                          <>
                            {/* Added ingredients */}
                            {withIngredients.length > 0 && (
                              <>
                                <div className="text-xs font-semibold mb-1 antialiased liquid-glass-modal-text-muted">
                                  {t('menu.cart.ingredients')}:
                                </div>
                                <div className="flex flex-wrap gap-1">
                                  {withIngredients.map((c, idx) => {
                                    const ingredientName = getIngredientName(c.ingredient);
                                    const quantityText = c.quantity > 1 ? ` ×${c.quantity}` : '';
                                    const littleText = c.isLittle ? ` (${t('menu.itemModal.little')})` : '';

                                    return (
                                      <span
                                        key={`${item.id}-customization-${c.ingredient.id}-${idx}`}
                                        className="inline-flex items-center px-2 py-0.5 rounded-full text-xs font-medium antialiased liquid-glass-modal-text"
                                      >
                                        + {ingredientName}
                                        {quantityText && (
                                          <span className="ml-1 font-bold liquid-glass-modal-text">
                                            {quantityText}
                                          </span>
                                        )}
                                        {littleText && (
                                          <span className="ml-1 opacity-80">{littleText}</span>
                                        )}
                                      </span>
                                    );
                                  })}
                                </div>
                              </>
                            )}

                            {/* Without ingredients */}
                            {withoutIngredients.length > 0 && (
                              <>
                                <div className={`text-xs font-semibold mb-1 antialiased text-red-700 dark:text-red-400 ${withIngredients.length > 0 ? 'mt-2' : ''}`}>
                                  <span className="inline-flex items-center gap-1">
                                    <Ban className="w-3 h-3" aria-hidden="true" />
                                    {t('menu.cart.without', { defaultValue: 'Without' })}:
                                  </span>
                                </div>
                                <div className="flex flex-wrap gap-1">
                                  {withoutIngredients.map((c, idx) => {
                                    const ingredientName = getIngredientName(c.ingredient);

                                    return (
                                      <span
                                        key={`${item.id}-without-${c.ingredient.id}-${idx}`}
                                        className="inline-flex items-center px-2 py-0.5 rounded-full text-xs font-medium antialiased text-red-700 dark:text-red-200 line-through"
                                      >
                                        {ingredientName}
                                      </span>
                                    );
                                  })}
                                </div>
                              </>
                            )}
                          </>
                        );
                      })()}
                    </div>
                  )}
                  {/* Special Notes */}
                  {item.notes && item.notes.trim() && (
                    <div className="mt-3 pt-1">
                      <div className="text-xs font-semibold mb-1 antialiased text-amber-800 dark:text-amber-400">
                        📝 {t('menu.cart.specialNotes') || t('menu.itemModal.specialInstructions')}:
                      </div>
                      <p className="text-xs italic antialiased liquid-glass-modal-text-muted">
                        {item.notes}
                      </p>
                    </div>
                  )}
                </div>
              )})}
            </div>
          )}
        </AnimatePresence>
      </div>

      {/* Cart Footer - shrink-0 keeps it fixed at bottom */}
      <div className="shrink-0 p-3 bg-(--pos-s-surface) space-y-3">
        {/* Coupon + Discount Controls */}
        {!editMode && (onApplyCoupon || discountControlEnabled || loyaltyControlEnabled) && (
          <div className="space-y-2">
            <div className={`grid gap-2 ${cartActionGridClass}`}>
              {onApplyCoupon && (
                <button
                  type="button"
                  onClick={() => setIsCouponModalOpen(true)}
                  aria-label={appliedCoupon
                    ? t('menu.cart.couponApplied', 'Coupon applied')
                    : t('menu.cart.couponButton', 'Coupon')}
                  // Founder 01/11/2026: the three cart actions each in their own colour (coupon emerald, as its applied
                  // line; points amber, as theirs; discount rose).
                  className={`${cartActionIconButtonBaseClass} text-emerald-700 focus:ring-emerald-400 dark:text-emerald-400`}
                >
                  {isValidatingCoupon ? (
                    <Loader2 className="h-8 w-8 animate-spin shrink-0" />
                  ) : (
                    <Ticket className="h-8 w-8 shrink-0" aria-hidden="true" />
                  )}
                  <span className="sr-only">{t('menu.cart.couponButton', 'Coupon')}</span>
                </button>
              )}

              {loyaltyControlEnabled && (
                <button
                  type="button"
                  onClick={onOpenLoyaltyRedeem}
                  disabled={!loyaltyRedeemAvailable || loyaltyRedeemLoading}
                  aria-label={loyaltyActionTitle}
                  className={`${cartActionIconButtonBaseClass} ${
                    loyaltyRedeemAvailable
                      ? 'text-amber-800 focus:ring-amber-400 dark:text-amber-400'
                      : 'cursor-not-allowed text-amber-800 opacity-40 dark:text-amber-400'
                  }`}
                >
                  {loyaltyRedeemLoading ? (
                    <Loader2 className="h-8 w-8 animate-spin shrink-0" />
                  ) : (
                    <Award className="h-8 w-8 shrink-0" aria-hidden="true" />
                  )}
                  <span className="sr-only">{t('menu.cart.loyaltyButton', 'Loyalty')}</span>
                </button>
              )}

              {discountControlEnabled && (
                <button
                  type="button"
                  onClick={openDiscountModal}
                  aria-label={discountActionTitle}
                  className={`${cartActionIconButtonBaseClass} text-rose-600 focus:ring-rose-400 dark:text-rose-400`}
                >
                  <Percent className="h-8 w-8 shrink-0" aria-hidden="true" />
                  <span className="sr-only">{t('menu.cart.discountAmount', 'Discount')}</span>
                </button>
              )}
            </div>

            <AnimatePresence initial={false}>
              {couponError && !appliedCoupon && (
                <motion.p {...revealMotion} className="text-xs text-red-500 font-medium antialiased">{couponError}</motion.p>
              )}
            </AnimatePresence>

            <AnimatePresence initial={false}>
              {isAppliedDiscountOverMax && (
                <motion.p {...revealMotion} className="text-xs text-red-500 text-right font-medium antialiased">
                  {t('menu.cart.discountExceeded', { max: maxDiscountPercentage })}
                </motion.p>
              )}
            </AnimatePresence>

            <AnimatePresence initial={false}>
              {onApplyCoupon && appliedCoupon && (
                <motion.div {...revealMotion} className="pos-glass-form-card p-3! flex items-center justify-between">
                  <div className="flex items-center gap-2">
                    <Ticket className="w-4 h-4 text-emerald-800 dark:text-emerald-400" />
                    <div>
                      <span className="text-sm font-semibold antialiased text-emerald-700 dark:text-emerald-400">
                        {appliedCoupon.code}
                      </span>
                      <span className="text-xs ml-2 antialiased text-emerald-600 dark:text-emerald-300">
                        {appliedCoupon.discount_type === 'percentage'
                          ? `${appliedCoupon.discount_value}%`
                          : formatCurrency(appliedCoupon.discount_value)
                        } {t('menu.cart.couponOff', 'off')}
                      </span>
                    </div>
                  </div>
                  {onRemoveCoupon && (
                    <button
                      onClick={onRemoveCoupon}
                      className="min-h-touch min-w-touch flex items-center justify-center p-1 rounded-full transition-colors text-emerald-800 dark:text-emerald-400 active:bg-(--pos-s-surface-2)"
                    >
                      <X className="w-3.5 h-3.5" />
                    </button>
                  )}
                </motion.div>
              )}
            </AnimatePresence>

            <AnimatePresence initial={false}>
              {loyaltyRedemption && (
                <motion.div {...revealMotion} className="pos-glass-form-card p-3! flex items-center justify-between">
                  <div className="flex items-center gap-2">
                    <Award className="w-4 h-4 text-amber-800 dark:text-amber-400" />
                    <div>
                      <span className="text-sm font-semibold antialiased text-amber-800 dark:text-amber-300">
                        {t('menu.cart.loyaltyRedemption', '{{points}} pts', {
                          points: loyaltyRedemption.pointsRedeemed,
                        })}
                      </span>
                      <span className="text-xs ml-2 antialiased text-amber-800 dark:text-amber-300">
                        {formatCurrency(loyaltyDiscountAmount)} {t('menu.cart.loyaltyOff', 'off')}
                      </span>
                    </div>
                  </div>
                  {onRemoveLoyaltyRedemption && (
                    <button
                      onClick={onRemoveLoyaltyRedemption}
                      className="min-h-touch min-w-touch flex items-center justify-center p-1 rounded-full transition-colors text-amber-800 dark:text-amber-300 active:bg-(--pos-s-surface-2)"
                      aria-label={t('menu.cart.removeLoyaltyRedemption', 'Remove loyalty redemption')}
                    >
                      <X className="w-3.5 h-3.5" />
                    </button>
                  )}
                </motion.div>
              )}
            </AnimatePresence>
          </div>
        )}

        {/* Subtotal */}
        <div className="flex justify-between items-center text-sm font-medium antialiased">
          <span className="liquid-glass-modal-text-muted">
            {t('menu.cart.subtotal')}
          </span>
          <ChangingValue className="liquid-glass-modal-text" value={formatCurrency(subtotal)} />
        </div>

        <AnimatePresence initial={false}>
          {offerDiscountAmount > 0 && (
            <motion.div {...revealMotion} className="flex justify-between items-center text-sm font-medium antialiased">
              <span className="flex items-center gap-1 text-emerald-800 dark:text-emerald-400">
                <Gift className="w-3.5 h-3.5" />
                {matchedOfferNames.length > 0
                  ? t('menu.cart.offerDiscountWithNames', 'Offers ({{names}})', {
                      names: matchedOfferNames.join(', '),
                    })
                  : t('menu.cart.offerDiscount', 'Offers')}
                :
              </span>
              <span className="text-emerald-800 dark:text-emerald-400">
                -{formatCurrency(offerDiscountAmount)}
              </span>
            </motion.div>
          )}
        </AnimatePresence>

        {/* Discount Display */}
        <AnimatePresence initial={false}>
          {discountAmount > 0 && (
            <motion.div {...revealMotion} className="flex justify-between items-center text-sm font-medium antialiased">
              <span className="text-green-800 dark:text-green-400">
                {effectiveDiscountMode === 'percentage'
                  ? t('menu.cart.discount', { percent: effectiveDiscountPercentage })
                  : t('menu.cart.discountAmount', 'Discount')}:
              </span>
              <span className="text-green-800 dark:text-green-400">
                -{formatCurrency(discountAmount)}
              </span>
            </motion.div>
          )}
        </AnimatePresence>

        {/* Coupon Discount Display */}
        <AnimatePresence initial={false}>
          {couponDiscount > 0 && appliedCoupon && (
            <motion.div {...revealMotion} className="flex justify-between items-center text-sm font-medium antialiased">
              <span className="flex items-center gap-1 text-emerald-800 dark:text-emerald-400">
                <Ticket className="w-3.5 h-3.5" />
                {t('menu.cart.couponDiscount', 'Coupon')} ({appliedCoupon.code}):
              </span>
              <span className="text-emerald-800 dark:text-emerald-400">
                -{formatCurrency(couponDiscount)}
              </span>
            </motion.div>
          )}
        </AnimatePresence>

        <AnimatePresence initial={false}>
          {loyaltyDiscountAmount > 0 && loyaltyRedemption && (
            <motion.div {...revealMotion} className="flex justify-between items-center text-sm font-medium antialiased">
              <span className="flex items-center gap-1 text-amber-800 dark:text-amber-400">
                <Award className="w-3.5 h-3.5" />
                {t('menu.cart.loyaltyDiscount', 'Loyalty')}:
              </span>
              <span className="text-amber-800 dark:text-amber-400">
                -{formatCurrency(loyaltyDiscountAmount)}
              </span>
            </motion.div>
          )}
        </AnimatePresence>

        <AnimatePresence initial={false}>
          {isDeliveryOrder && (
            <motion.div {...revealMotion} className="flex justify-between items-center text-sm font-medium antialiased">
              <span className="liquid-glass-modal-text-muted">
                {t('menu.cart.deliveryFee')}
              </span>
              {allowManualDeliveryFee ? (
                <CentsMoneyInput
                  aria-label={t('menu.cart.deliveryFee')}
                  value={manualDeliveryFeeInput}
                  onValueChange={(value, amount) => {
                    setManualDeliveryFeeInput(value);
                    onManualDeliveryFeeChange?.(amount);
                  }}
                  placeholder={t('menu.cart.manualDeliveryFeePlaceholder', '0,00')}
                  className="w-24 rounded-lg border px-2.5 py-1.5 text-right text-sm antialiased liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:ring-2 focus:ring-amber-400"
                />
              ) : (
                <span className="liquid-glass-modal-text">
                  {deliveryFeeDisplay}
                </span>
              )}
            </motion.div>
          )}
        </AnimatePresence>

        {/* Total */}
        <div className="flex justify-between items-center pt-2 antialiased">
          <span className="text-lg font-semibold liquid-glass-modal-text">
            {t('menu.cart.total')}
          </span>
          <ChangingValue
            className="text-xl font-bold text-emerald-800 dark:text-emerald-400"
            value={formatCurrency(totalWithDeliveryFee)}
          />
        </div>

        {/* Offline: the cashier chooses the zone of an address that cannot be located */}
        <AnimatePresence initial={false}>
          {showOfflineZoneChoice && deliveryZoneChoice && (
            <motion.div {...revealMotion}>
              <OfflineDeliveryZonePicker
                options={deliveryZoneChoice.options}
                loading={deliveryZoneChoice.loading}
                selectedZoneId={deliveryZoneChoice.selectedZoneId}
                onChoose={deliveryZoneChoice.onChoose}
              />
            </motion.div>
          )}
        </AnimatePresence>

        {/* Delivery zone not checked (address without a usable point) */}
        <AnimatePresence initial={false}>
          {showZoneNotCheckedNotice && (
            <motion.div {...revealMotion}
              role="status"
              data-testid="menu-cart-zone-not-checked"
              className="pos-glass-form-card p-3! flex items-start gap-2 mb-3 text-amber-800 dark:text-amber-200"
            >
              <MapPin className="w-5 h-5 shrink-0 text-amber-800 dark:text-amber-300" aria-hidden="true" />
              <div className="flex-1 min-w-0">
                <p className="text-sm font-medium antialiased text-amber-800 dark:text-amber-200">
                  {t('menu.cart.deliveryZoneNotCheckedNotice')}
                </p>
                {onRepickDeliveryAddress && (
                  <button
                    type="button"
                    onClick={onRepickDeliveryAddress}
                    data-testid="menu-cart-zone-repick"
                    className="pos-glass-field mt-2 min-h-touch rounded-lg px-3 py-1.5 text-sm font-semibold antialiased liquid-glass-modal-text"
                  >
                    {t('menu.cart.repickDeliveryAddress')}
                  </button>
                )}
              </div>
            </motion.div>
          )}
        </AnimatePresence>

        {/* Minimum Order Warning for Delivery */}
        <AnimatePresence initial={false}>
          {isBelowMinimum && !editMode && (
            <motion.div {...revealMotion} className="pos-glass-form-card p-3! flex items-center gap-2 mb-3">
              <AlertTriangle className="w-5 h-5 shrink-0 text-orange-500 dark:text-orange-400" />
              <div className="flex-1">
                <p className="text-sm font-medium antialiased text-orange-600 dark:text-orange-400">
                  {t('menu.cart.minimumNotMet', 'Minimum order not met')}
                </p>
                <p className="text-xs antialiased text-orange-500 dark:text-orange-300">
                  {t('menu.cart.addMoreToOrder', 'Add {{amount}} more to complete order', { amount: formatCurrency(shortfall) })}
                </p>
              </div>
            </motion.div>
          )}
        </AnimatePresence>

        <button
          onClick={handleCheckoutClick}
          disabled={isCheckoutBlocked}
          className={`w-full py-3 rounded-xl font-semibold antialiased transition-all duration-150 ${
            isCheckoutBlocked
              ? 'bg-black/10 dark:bg-white/10 text-black/30 dark:text-white/30 cursor-not-allowed'
              : editMode
                ? 'bg-(--pos-s-yellow) text-black active:bg-yellow-500 active:scale-[0.97]'
                : 'bg-yellow-400 text-black active:bg-yellow-300 active:scale-[0.97]'
          }`}
        >
          {isSaving ? (
            <span className="flex items-center justify-center gap-2">
              <svg className="animate-spin h-5 w-5" fill="none" viewBox="0 0 24 24">
                <circle className="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="4"></circle>
                <path className="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z"></path>
              </svg>
              {t('common.actions.saving', { defaultValue: 'Saving...' })}
            </span>
          ) : submissionBlocked ? (
            t('modals.menu.draftAwaitingReview', { defaultValue: 'Awaiting verification' })
          ) : editMode ? (
            t('modals.menu.saveChanges') || t('common.saveChanges')
          ) : (
            completeLabel ?? t('menu.cart.completeOrder')
          )}
        </button>
      </div>

      {isLineDiscountModalOpen && (
        <div className="fixed inset-0 z-1198 flex items-center justify-center p-4" role="dialog" aria-modal="true">
          <button
            type="button"
            aria-label={t('common.close', 'Close')}
            onClick={() => setIsLineDiscountModalOpen(false)}
            className="absolute inset-0 bg-black/50 backdrop-blur-md"
          />
          <div className="relative w-full max-w-xl liquid-glass-modal-shell fixed! top-1/2! left-1/2! -translate-x-1/2! -translate-y-1/2! max-w-xl! max-h-fit! animate-none!">
            <div className="liquid-glass-modal-header pos-glass-header--plain">
              <div>
                <h4 className="liquid-glass-modal-title text-xl!">
                  {t('menu.cart.lineDiscountTitle', 'Selected Item Discount')}
                </h4>
                <p className="text-sm antialiased liquid-glass-modal-text-muted">
                  {t('menu.cart.lineDiscountSelectionSummary', '{{count}} items - {{amount}}', {
                    count: selectedCartItemIdsArray.length,
                    amount: formatCurrency(selectedLineSubtotal),
                  })}
                </p>
              </div>
              <button
                type="button"
                onClick={() => setIsLineDiscountModalOpen(false)}
                aria-label={t('common.actions.close', 'Close')}
                className="liquid-glass-modal-close"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            <div className="px-6 py-5 space-y-3">
              <div className="pos-glass-form-card grid grid-cols-2 gap-2">
                <button
                  type="button"
                  onClick={() => {
                    setLineDiscountModeDraft('percentage');
                    setLineDiscountDraft(parseDiscountInput(lineDiscountManualInput, 'percentage'));
                  }}
                  className={`min-h-touch py-2 rounded-lg text-sm font-semibold border transition-colors ${
                    lineDiscountModeDraft === 'percentage'
                      ? 'bg-(--pos-s-sel-bg) border-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                      : 'pos-glass-field liquid-glass-modal-text'
                  }`}
                >
                  {t('menu.cart.percentMode', '% Mode')}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setLineDiscountModeDraft('fixed');
                    setLineDiscountDraft(parseDiscountInput(lineDiscountManualInput, 'fixed'));
                  }}
                  className={`min-h-touch py-2 rounded-lg text-sm font-semibold border transition-colors ${
                    lineDiscountModeDraft === 'fixed'
                      ? 'bg-(--pos-s-sel-bg) border-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                      : 'pos-glass-field liquid-glass-modal-text'
                  }`}
                >
                  {t('menu.cart.fixedMode', 'Fixed')}
                </button>
              </div>

              <div className="pos-glass-form-card">
                <p className="text-xs font-semibold mb-3 antialiased liquid-glass-modal-text-muted">
                  {t('menu.cart.quickDiscounts', 'Quick discounts')}
                </p>
                <div className="grid grid-cols-5 gap-2">
                  {discountPresetValues.map((value) => {
                    const disabled =
                      lineDiscountModeDraft === 'percentage'
                        ? value > maxDiscountPercentage
                        : selectedLineSubtotal <= 0;
                    const selected = Math.abs(lineDiscountDraft - value) < 0.001;

                    return (
                      <button
                        key={`line-${value}`}
                        type="button"
                        disabled={disabled}
                        onClick={() => {
                          if (disabled) {
                            return;
                          }
                          const nextValue =
                            lineDiscountModeDraft === 'fixed'
                              ? Math.min(value, selectedLineSubtotal)
                              : value;
                          setLineDiscountDraft(nextValue);
                          setLineDiscountManualInput(String(nextValue));
                        }}
                        className={`min-h-touch py-2 rounded-lg text-sm font-semibold border transition-colors ${
                          disabled
                            ? 'pos-glass-field opacity-45 cursor-not-allowed'
                            : selected
                              ? 'bg-(--pos-s-sel-bg) border-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                              : 'pos-glass-field liquid-glass-modal-text'
                        }`}
                      >
                        {lineDiscountModeDraft === 'percentage' ? `${value}%` : formatCurrency(value)}
                      </button>
                    );
                  })}
                </div>
              </div>

              <div className="pos-glass-form-card">
                <label className="text-xs font-semibold mb-2 block antialiased liquid-glass-modal-text-muted">
                  {t('menu.cart.manualDiscount', 'Manual discount')}
                </label>
                <div className="flex items-center gap-2">
                  {lineDiscountModeDraft === 'fixed' ? (
                    <CentsMoneyInput
                      aria-label={t('menu.cart.discountAmount', 'Discount amount')}
                      value={lineDiscountManualInput}
                      onValueChange={(value, amount) => {
                        setLineDiscountManualInput(value);
                        setLineDiscountDraft(amount);
                      }}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && canApplyLineDiscount) {
                          applySelectedLineDiscount();
                        }
                      }}
                      placeholder={t('menu.cart.discountAmount', 'Discount amount')}
                      className="w-full px-4 py-3 rounded-lg text-base border liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:ring-2 focus:ring-amber-400"
                      autoFocus
                    />
                  ) : (
                    <input
                      type="text"
                      inputMode="decimal"
                      value={lineDiscountManualInput}
                      onChange={(e) => {
                        const rawValue = e.target.value;
                        setLineDiscountManualInput(rawValue);
                        setLineDiscountDraft(parseDiscountInput(rawValue, lineDiscountModeDraft));
                      }}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && canApplyLineDiscount) {
                          applySelectedLineDiscount();
                        }
                      }}
                      placeholder={
                        lineDiscountModeDraft === 'percentage'
                          ? t('menu.cart.discountLabel')
                          : t('menu.cart.discountAmount', 'Discount amount')
                      }
                      className="w-full px-4 py-3 rounded-lg text-base border liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:ring-2 focus:ring-amber-400"
                      autoFocus
                    />
                  )}
                  <span className="text-base font-semibold liquid-glass-modal-text">
                    {lineDiscountModeDraft === 'percentage' ? '%' : (getStoreCurrency() ?? '—')}
                  </span>
                </div>
                <AnimatePresence initial={false}>
                  {isLineDiscountDraftOverMax && (
                    <motion.p {...revealMotion} className="text-xs text-red-500 mt-2 font-medium antialiased">
                      {t('menu.cart.discountExceeded', { max: maxDiscountPercentage })}
                    </motion.p>
                  )}
                </AnimatePresence>
              </div>
            </div>

            <div className="flex items-center justify-between gap-3 px-6 pb-5 pt-2">
              <button
                type="button"
                onClick={clearSelectedLineDiscount}
                className="liquid-glass-modal-button min-h-touch px-4 py-2 text-sm font-semibold"
              >
                {t('menu.cart.clearLineDiscountShort', 'Clear')}
              </button>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => setIsLineDiscountModalOpen(false)}
                  className="liquid-glass-modal-button min-h-touch px-4 py-2 text-sm font-semibold"
                >
                  {t('common.cancel', 'Cancel')}
                </button>
                <button
                  type="button"
                  onClick={applySelectedLineDiscount}
                  disabled={!canApplyLineDiscount}
                  className={`min-h-touch px-5 py-2 rounded-lg text-sm font-semibold ${
                    canApplyLineDiscount
                      ? 'bg-(--pos-s-yellow) text-black active:bg-yellow-500'
                      : 'bg-black/10 dark:bg-white/10 text-black/30 dark:text-white/30 cursor-not-allowed'
                  }`}
                >
                  {t('menu.cart.applyDiscount', 'Apply discount')}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}

      {editingLineItem && (
        <div className="fixed inset-0 z-1190 flex items-center justify-center p-4" role="dialog" aria-modal="true">
          <button
            type="button"
            aria-label={t('common.close', 'Close')}
            onClick={closeLinePriceModal}
            className="absolute inset-0 bg-black/45 backdrop-blur-sm"
          />
          <div
            className="relative w-full max-w-xs liquid-glass-modal-shell max-w-xs! max-h-fit! p-0! space-y-3"
            onClick={(event) => event.stopPropagation()}
          >
            <div className="liquid-glass-modal-header pos-glass-header--plain flex-col! items-start!">
              <h4 className="text-base font-semibold liquid-glass-modal-text">
                {t('menu.cart.changePrice', 'Change Price')}
              </h4>
              <p className="text-xs mt-1 liquid-glass-modal-text-muted">
                {editingLineItem.name}
              </p>
            </div>

            <div className="pos-glass-form-card mx-6 space-y-2">
              <label className="text-xs font-semibold antialiased liquid-glass-modal-text-muted">
                {t('menu.cart.unitPrice', 'Unit price')}
              </label>
              <CentsMoneyInput
                aria-label={t('menu.cart.unitPrice', 'Unit price')}
                autoFocus
                value={linePriceDraft}
                onValueChange={setLinePriceDraft}
                onKeyDown={(event) => {
                  if (event.key === 'Enter' && isLinePriceDraftValid) {
                    event.preventDefault();
                    applyLinePriceDraft();
                  }
                }}
                placeholder="0,00"
                className="w-full px-3 py-2 text-sm border rounded-lg antialiased liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:ring-2 focus:ring-amber-400"
              />
              <AnimatePresence initial={false}>
                {!isLinePriceDraftValid && linePriceDraft.trim().length > 0 && (
                  <motion.p {...revealMotion} className="text-xs text-red-500 font-medium antialiased">
                    {t('menu.cart.invalidPrice', 'Enter a valid non-negative price')}
                  </motion.p>
                )}
              </AnimatePresence>
            </div>

            <div className="flex items-center justify-end gap-2 px-6 pb-5 pt-2">
              <button
                type="button"
                onClick={closeLinePriceModal}
                className="liquid-glass-modal-button min-h-touch px-3 py-1.5 text-xs font-semibold rounded-md"
              >
                {t('common.cancel', 'Cancel')}
              </button>
              <button
                type="button"
                onClick={applyLinePriceDraft}
                disabled={!isLinePriceDraftValid}
                className={`min-h-touch px-3 py-1.5 text-xs font-semibold rounded-md ${
                  isLinePriceDraftValid
                    ? 'bg-(--pos-s-yellow) text-black active:bg-yellow-500'
                    : 'bg-black/10 dark:bg-white/10 text-black/30 dark:text-white/30 cursor-not-allowed'
                }`}
              >
                {t('common.apply', 'Apply')}
              </button>
            </div>
          </div>
        </div>
      )}

      {isCouponModalOpen && onApplyCoupon && !editMode && (
        <div className="fixed inset-0 z-1195 flex items-center justify-center p-4" role="dialog" aria-modal="true">
          <button
            type="button"
            aria-label={t('common.close', 'Close')}
            onClick={() => setIsCouponModalOpen(false)}
            className="absolute inset-0 bg-black/45 backdrop-blur-sm"
          />
          <div
            className="relative w-full max-w-xs liquid-glass-modal-shell max-w-xs! max-h-fit! p-0! space-y-3"
            onClick={(event) => event.stopPropagation()}
          >
            <div className="liquid-glass-modal-header pos-glass-header--plain">
              <h4 className="text-base font-semibold liquid-glass-modal-text">
                {t('menu.cart.couponButton', 'Coupon')}
              </h4>
              <button
                type="button"
                onClick={() => setIsCouponModalOpen(false)}
                aria-label={t('common.actions.close', 'Close')}
                className="liquid-glass-modal-close"
              >
                <X className="h-5 w-5" aria-hidden="true" />
              </button>
            </div>

            <div className="pos-glass-form-card mx-6 space-y-2">
              <label className="text-xs font-semibold antialiased liquid-glass-modal-text-muted">
                {t('menu.cart.couponPlaceholder', 'Coupon code')}
              </label>
              <input
                ref={couponInputRef}
                type="text"
                value={couponInput}
                onChange={(e) => setCouponInput(e.target.value.toUpperCase())}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && couponInput.trim()) {
                    e.preventDefault();
                    applyCouponFromModal();
                  }
                }}
                placeholder={t('menu.cart.couponPlaceholder', 'Coupon code')}
                className="w-full px-3 py-2 text-sm border rounded-lg antialiased liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:ring-2 focus:ring-amber-400"
              />
              <AnimatePresence initial={false}>
                {couponError && (
                  <motion.p {...revealMotion} className="text-xs text-red-500 font-medium antialiased">{couponError}</motion.p>
                )}
              </AnimatePresence>
            </div>

            <div className="flex items-center justify-end gap-2 px-6 pb-5 pt-2">
              <button
                type="button"
                onClick={() => {
                  startLoyaltyReader().catch(() => undefined);
                  couponInputRef.current?.focus();
                }}
                className="liquid-glass-modal-button min-h-touch px-3 py-1.5 text-xs font-semibold rounded-md inline-flex items-center gap-1.5"
              >
                <ScanLine className="w-3.5 h-3.5" />
                {t('menu.cart.scanCoupon', 'Scan')}
              </button>
              <button
                type="button"
                onClick={() => setIsCouponModalOpen(false)}
                className="liquid-glass-modal-button min-h-touch px-3 py-1.5 text-xs font-semibold rounded-md"
              >
                {t('common.cancel', 'Cancel')}
              </button>
              <button
                type="button"
                onClick={applyCouponFromModal}
                disabled={!couponInput.trim() || isValidatingCoupon}
                className={`min-h-touch px-3 py-1.5 text-xs font-semibold rounded-md ${
                  !couponInput.trim() || isValidatingCoupon
                    ? 'bg-black/10 dark:bg-white/10 text-black/30 dark:text-white/30 cursor-not-allowed'
                    : 'bg-(--pos-s-yellow) text-black active:bg-yellow-500'
                }`}
              >
                {isValidatingCoupon ? (
                  <Loader2 className="w-4 h-4 animate-spin" />
                ) : (
                  t('menu.cart.applyCoupon', 'Apply')
                )}
              </button>
            </div>
          </div>
        </div>
      )}

      {discountControlEnabled && isDiscountModalOpen && (
        <div className="fixed inset-0 z-1200 flex items-center justify-center p-4" role="dialog" aria-modal="true">
          <button
            type="button"
            aria-label={t('common.close', 'Close')}
            onClick={() => setIsDiscountModalOpen(false)}
            className="absolute inset-0 bg-black/50 backdrop-blur-md"
          />
          <div className="relative w-full max-w-xl liquid-glass-modal-shell fixed! top-1/2! left-1/2! -translate-x-1/2! -translate-y-1/2! max-w-xl! max-h-fit! animate-none!">
            <div className="liquid-glass-modal-header pos-glass-header--plain">
              <div>
                <h4 className="liquid-glass-modal-title text-xl!">
                  {t('menu.cart.discountPickerTitle', 'Apply Discount')}
                </h4>
                <p className="text-sm antialiased liquid-glass-modal-text-muted">
                  {discountModeDraft === 'percentage'
                    ? t('menu.cart.discountMax', { max: maxDiscountPercentage })
                    : t('menu.cart.fixedDiscountHint', 'Fixed discount is clamped to subtotal')}
                </p>
              </div>
              <button
                type="button"
                onClick={() => setIsDiscountModalOpen(false)}
                aria-label={t('common.actions.close', 'Close')}
                className="liquid-glass-modal-close"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            <div className="px-6 py-5 space-y-3">
              <div className="pos-glass-form-card grid grid-cols-2 gap-2">
                <button
                  type="button"
                  onClick={() => {
                    setDiscountModeDraft('percentage');
                    setDiscountDraft(parseDiscountInput(discountManualInput, 'percentage'));
                  }}
                  className={`min-h-touch py-2 rounded-lg text-sm font-semibold border transition-colors ${
                    discountModeDraft === 'percentage'
                      ? 'bg-(--pos-s-sel-bg) border-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                      : 'pos-glass-field liquid-glass-modal-text'
                  }`}
                >
                  {t('menu.cart.percentMode', '% Mode')}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setDiscountModeDraft('fixed');
                    setDiscountDraft(parseDiscountInput(discountManualInput, 'fixed'));
                  }}
                  className={`min-h-touch py-2 rounded-lg text-sm font-semibold border transition-colors ${
                    discountModeDraft === 'fixed'
                      ? 'bg-(--pos-s-sel-bg) border-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                      : 'pos-glass-field liquid-glass-modal-text'
                  }`}
                >
                  {t('menu.cart.fixedMode', 'Fixed')}
                </button>
              </div>

              <div className="pos-glass-form-card">
                <p className="text-xs font-semibold mb-3 antialiased liquid-glass-modal-text-muted">
                  {t('menu.cart.quickDiscounts', 'Quick discounts')}
                </p>
                <div className="grid grid-cols-5 gap-2">
                  {discountPresetValues.map((value) => {
                    const disabled = discountModeDraft === 'percentage' && value > maxDiscountPercentage;
                    const selected = Math.abs(discountDraft - value) < 0.001;

                    return (
                      <button
                        key={value}
                        type="button"
                        disabled={disabled}
                        onClick={() => {
                          if (disabled) {
                            return;
                          }
                          const nextValue =
                            discountModeDraft === 'fixed' ? Math.min(value, getSubtotal()) : value;
                          setDiscountDraft(nextValue);
                          setDiscountManualInput(String(nextValue));
                        }}
                        className={`min-h-touch py-2 rounded-lg text-sm font-semibold border transition-colors ${
                          disabled
                            ? 'pos-glass-field opacity-45 cursor-not-allowed'
                            : selected
                              ? 'bg-(--pos-s-sel-bg) border-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                              : 'pos-glass-field liquid-glass-modal-text'
                        }`}
                      >
                        {discountModeDraft === 'percentage' ? `${value}%` : formatCurrency(value)}
                      </button>
                    );
                  })}
                </div>
              </div>

              <div className="pos-glass-form-card">
                <label className="text-xs font-semibold mb-2 block antialiased liquid-glass-modal-text-muted">
                  {t('menu.cart.manualDiscount', 'Manual discount')}
                </label>
                <div className="flex items-center gap-2">
                  {discountModeDraft === 'fixed' ? (
                    <CentsMoneyInput
                      aria-label={t('menu.cart.discountAmount', 'Discount amount')}
                      value={discountManualInput}
                      onValueChange={(value, amount) => {
                        setDiscountManualInput(value);
                        setDiscountDraft(amount);
                      }}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && !isDraftOverMax) {
                          applyDraftDiscount();
                        }
                      }}
                      placeholder={t('menu.cart.discountAmount', 'Discount amount')}
                      className="w-full px-4 py-3 rounded-lg text-base border liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:ring-2 focus:ring-amber-400"
                      autoFocus
                    />
                  ) : (
                    <input
                      type="text"
                      inputMode="decimal"
                      value={discountManualInput}
                      onChange={(e) => {
                        const rawValue = e.target.value;
                        setDiscountManualInput(rawValue);
                        setDiscountDraft(parseDiscountInput(rawValue, discountModeDraft));
                      }}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' && !isDraftOverMax) {
                          applyDraftDiscount();
                        }
                      }}
                      placeholder={
                        discountModeDraft === 'percentage'
                          ? t('menu.cart.discountLabel')
                          : t('menu.cart.discountAmount', 'Discount amount')
                      }
                      className="w-full px-4 py-3 rounded-lg text-base border liquid-glass-modal-input pos-glass-field min-h-touch focus:outline-hidden focus:ring-2 focus:ring-amber-400"
                    />
                  )}
                  <span className="text-base font-semibold liquid-glass-modal-text">
                    {discountModeDraft === 'percentage' ? '%' : (getStoreCurrency() ?? '—')}
                  </span>
                </div>
                <AnimatePresence initial={false}>
                  {isDraftOverMax && (
                    <motion.p {...revealMotion} className="text-xs text-red-500 mt-2 font-medium antialiased">
                      {t('menu.cart.discountExceeded', { max: maxDiscountPercentage })}
                    </motion.p>
                  )}
                </AnimatePresence>
              </div>
            </div>

            <div className="flex items-center justify-between gap-3 px-6 pb-5 pt-2">
              <button
                type="button"
                onClick={clearDiscount}
                className="liquid-glass-modal-button min-h-touch px-4 py-2 text-sm font-semibold"
              >
                {t('menu.cart.removeDiscount', 'Remove discount')}
              </button>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => setIsDiscountModalOpen(false)}
                  className="liquid-glass-modal-button min-h-touch px-4 py-2 text-sm font-semibold"
                >
                  {t('common.cancel', 'Cancel')}
                </button>
                <button
                  type="button"
                  onClick={applyDraftDiscount}
                  disabled={isDraftOverMax}
                  className={`min-h-touch px-5 py-2 rounded-lg text-sm font-semibold ${
                    isDraftOverMax
                      ? 'bg-black/10 dark:bg-white/10 text-black/30 dark:text-white/30 cursor-not-allowed'
                      : 'bg-(--pos-s-yellow) text-black active:bg-yellow-500'
                  }`}
                >
                  {t('menu.cart.applyDiscount', 'Apply discount')}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
