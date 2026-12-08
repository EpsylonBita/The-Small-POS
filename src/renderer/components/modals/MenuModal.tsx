import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import {
  secureLoyaltyCheckout,
  LoyaltyCheckoutRefused,
  LoyaltyRedemptionUnconfirmed,
  loyaltyCheckoutMessageKey,
} from '../../services/LoyaltyCheckout';
import { SalonCatalogPicker } from '../../pages/verticals/salon/SalonCatalogPicker';
import React, { useState, useEffect, useCallback, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { MenuCategoryTabs } from '../menu/MenuCategoryTabs';
import { MenuItemGrid } from '../menu/MenuItemGrid';
import { MenuCart } from '../menu/MenuCart';
import type { AppliedCoupon, AppliedLoyaltyRedemption } from '../menu/MenuCart';
import { MenuItemModal } from '../menu/MenuItemModal';
import { ComboChoiceModal } from '../menu/ComboChoiceModal';
import { OrderContextChip } from '../menu/OrderContextChip';
import type { ChosenComboItem } from '../menu/ComboChoiceModal';
import {
  PaymentModal,
  type RoomChargeContext,
} from './PaymentModal';
import { tipPaymentFields, tipStaffOptionsFromItems, type TipSelection } from './TipModal';
import { LoyaltyRedeemModal } from './LoyaltyRedeemModal';
// SplitPaymentModal is rendered in OrderDashboard (survives MenuModal close)
import { useCheckoutDraftPersistence } from '../../hooks/useCheckoutDraftPersistence';
import { usePrivilegedActionConfirmation } from '../../hooks/usePrivilegedActionConfirmation';
import { deriveMenuEditChanges, MENU_EDIT_MAX_LINES, RendererEditRefusal, type MenuEditHeaders, type MenuOrderEditData, type MenuEditPreflight } from '../../services/MenuOrderEdit';
import { DiscardEditConfirmation } from './DiscardEditConfirmation';
import { extractPrivilegedActionError, isPrivilegedConfirmationCancelled, privilegedActionFeedback } from '../../utils/privileged-actions';
import { editRefusalMessageKey } from '../../utils/editRefusalMessage';
import { LegacyShiftCurrencyConfirmationRequired } from '../../services/CheckoutDraftStore';
import { useDiscountSettings } from '../../hooks/useDiscountSettings';
import { notifyMoneySettingsUnavailable } from '../../utils/checkoutMoneySettings';
import { useFeaturedItems } from '../../hooks/useFeaturedItems';
import { useDeliveryValidation } from '../../hooks/useDeliveryValidation';
import { useOfflineDeliveryZoneChoice } from '../../hooks/useOfflineDeliveryZoneChoice';
import { useAcquiredModules, MODULE_IDS } from '../../hooks/useAcquiredModules';
import { useKdsLiveDraftSync } from '../../hooks/useKdsLiveDraftSync';
import { useShift } from '../../contexts/shift-context';
import { useTheme } from '../../contexts/theme-context';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { renderModalPortal } from '../../utils/render-modal-portal';
import toast from 'react-hot-toast';
import { menuService, type Ingredient, type MenuCategory, type MenuItem } from '../../services/MenuService';
import { resolveCartLineUnitPrice, reconcileHydratedUnitPrice } from '../../utils/edit-order-pricing';
import { formatCompactOrderNumberForDisplay } from '../../utils/orderNumberUtils';
import type { DeliveryBoundaryValidationResponse } from '../../../shared/types/delivery-validation';
import type { MenuCombo } from '@shared/types/combo';
import { getComboPrice } from '@shared/types/combo';
import { discountCents, fromCents, toCents } from '@shared/utils/money';
import { Pencil, Search, X, User, UserPlus } from 'lucide-react';
import { formatCurrency } from '../../utils/format';
import {
  canCheckoutWithDeliveryFeeStatus,
  createUncheckedDeliveryZoneResult,
  getDeliveryFeeStatus,
  isDeliveryZoneUnchecked,
  resolveDeliveryFee,
  type DeliveryFeeStatus,
} from '../../utils/delivery-fee';
import {
  isOfferRewardLine,
  mapRewardActionsWithSignatures,
  validateCatalogOffers,
  type OfferRewardLineMetadata,
} from '../../utils/catalog-offers';
import {
  buildSavedAddressQuery,
  extractSavedAddressCoordinates,
  isUnlocatedZoneAddress,
  persistGeocodedSavedAddressCoordinates,
  resolveSavedAddressCoordinates,
  savedAddressIdentityKey,
} from '../../utils/saved-address-geolocation';
import { isLegacyFallbackAddress } from '../../utils/customer-addresses';
import { resolvePersistedCustomerId } from '../../utils/persisted-customer-id';
import { buildPickupOrderDetails, pickupCustomerIdentity, readPickupCustomerDraft } from '../../utils/pickup-customer';
import { couponEligibilityError, resolveCouponErrorKey, COUPON_ERROR_FALLBACKS } from '../../utils/couponErrors';
import { shouldBypassPaymentForTableOrder } from '../../utils/tableOrderFlow';
import { posApiPost } from '../../utils/api-helpers';
import { getBridge, isBrowser, offEvent, onEvent } from '../../../lib';
import { getCachedTerminalCredentials, refreshTerminalCredentialCache } from '../../services/terminal-credentials';
import { confirmAppointmentClaimsBeforePayment } from '../../services/appointment-checkout-claims';
import { appointmentClaimRefusalMessage } from '../../pages/verticals/salon/appointment-claim-message';
import type { CatalogOfferEvaluationResult, MatchedCatalogOffer, OfferEvaluationCartItem } from '../../../../../shared/types/catalog-offer';
import type { CartItem as MenuCartItem } from '../menu/MenuCart';
import { normalizePosOrderItem, normalizePosOrderItems } from '../../../shared/utils/pos-order-items';

type MenuModalCartItem = MenuCartItem & {
  menuItemId?: string;
  basePrice?: number;
  is_manual?: boolean;
  is_combo?: boolean;
  combo_id?: string;
  combo_type?: string;
  combo_items?: unknown[];
  category_id?: string | null;
  category_name?: string | null;
  categoryId?: string | null;
  category?: { id?: string | null } | string | null;
} & Partial<OfferRewardLineMetadata>;

/**
 * Fix 7 (06/10/2026): a retained line keeps its recorded fiscal class. The
 * edit used to drop `vat_category_code` / `price_includes_vat` (and their
 * siblings), so the server re-priced the retained line with the branch
 * default. Android copies the original values (`PaidOrderEditService`).
 */
const RETAINED_LINE_FISCAL_FIELDS = [
  ['service_id', 'serviceId'],
  ['appointment_id', 'appointmentId'],
  ['staff_id', 'staffId'],
  ['retail_product_id', 'retailProductId'],
  ['retail_variant_id', 'retailVariantId'],
  ['line_role', 'lineRole'],
  ['metadata', 'metadata'],
  ['vat_class', 'vatClass'],
  ['vat_category_code', 'vatCategoryCode'],
  ['price_includes_vat', 'priceIncludesVat'],
  ['vat_rate_percent', 'vatRatePercent'],
  ['tax_exemption_reason', 'taxExemptionReason'],
  ['fiscal_document_profile', 'fiscalDocumentProfile'],
] as const;

export const retainedLineFiscalFields = (item: Record<string, any>): Record<string, unknown> => {
  const fields: Record<string, unknown> = {};
  for (const [snake, camel] of RETAINED_LINE_FISCAL_FIELDS) {
    const value = item?.[snake] !== undefined ? item[snake] : item?.[camel];
    if (value !== undefined && value !== null) {
      fields[snake] = value;
      fields[camel] = value;
    }
  }
  return fields;
};

type IngredientLookup = Map<string, Ingredient>;
type MenuItemLookup = Map<string, {
  name: string;
  categoryId: string;
  categoryName: string;
}>;

const readCustomizationString = (...values: unknown[]): string => {
  for (const value of values) {
    if (typeof value === 'string' && value.trim()) {
      return value.trim();
    }

    if (value && typeof value === 'object' && !Array.isArray(value)) {
      const record = value as Record<string, unknown>;
      const nested = readCustomizationString(
        record.name,
        record.name_en,
        record.name_el,
        record.base,
        record.en,
        record.el,
        record.label,
      );
      if (nested) {
        return nested;
      }
    }
  }

  return '';
};

const readCustomizationNumber = (...values: unknown[]): number | undefined => {
  for (const value of values) {
    const numeric = Number(value);
    if (Number.isFinite(numeric)) {
      return numeric;
    }
  }
  return undefined;
};

const flattenCustomizationEntry = (entry: any, isWithout = false): any[] => {
  if (!entry) return [];

  if (typeof entry === 'string') {
    return [{ name: entry, isWithout }];
  }

  if (Array.isArray(entry)) {
    return entry.flatMap((value) => flattenCustomizationEntry(value, isWithout));
  }

  if (typeof entry !== 'object') {
    return [];
  }

  if (Array.isArray(entry.ingredients) && !entry.ingredient && !entry.ingredient_id && !entry.ingredientId) {
    return entry.ingredients.flatMap((ingredient: any) =>
      flattenCustomizationEntry(
        {
          ...ingredient,
          group_id: ingredient?.group_id ?? entry.id,
          group_name: ingredient?.group_name ?? entry.name,
        },
        isWithout || entry.isWithout === true || entry.is_without === true,
      ),
    );
  }

  return [
    {
      ...entry,
      isWithout: isWithout || entry.isWithout === true || entry.is_without === true,
    },
  ];
};

const parseCustomizationInputValue = (customizations: any): any => {
  if (typeof customizations !== 'string') {
    return customizations;
  }

  const trimmed = customizations.trim();
  if (!trimmed) {
    return null;
  }

  try {
    return JSON.parse(trimmed);
  } catch {
    return null;
  }
};

const flattenCustomizationInput = (customizations: any): any[] => {
  const parsed = parseCustomizationInputValue(customizations);
  if (!parsed) return [];
  if (Array.isArray(parsed)) {
    return parsed.flatMap((entry) => flattenCustomizationEntry(entry));
  }
  if (typeof parsed !== 'object') return [];

  const groupedEntries = [
    parsed.added,
    parsed.selected,
    parsed.ingredients,
    parsed.items,
    parsed.groups,
    // Platform orders mirror server rows where customizations is an object
    // wrapping the actual list ({modifiers:[...], external_sku,
    // platform_source}) — only the modifiers are materials.
    parsed.modifiers,
  ]
    .filter(Array.isArray)
    .flatMap((entries) => flattenCustomizationEntry(entries));

  const removedEntries = Array.isArray(parsed.removed)
    ? flattenCustomizationEntry(parsed.removed, true)
    : [];

  if (groupedEntries.length > 0 || removedEntries.length > 0) {
    return [...groupedEntries, ...removedEntries];
  }

  // A platform item without materials still carries the metadata-only wrapper
  // ({platform_source, external_sku}) — the legacy catch-all below would
  // render (and on save, bake in) those values as materials, so bail out.
  if ('platform_source' in parsed || 'external_sku' in parsed) {
    return [];
  }

  return Object.entries(parsed)
    .filter(([key]) => key !== '_meta')
    .flatMap(([, entry]) => flattenCustomizationEntry(entry));
};

const buildIngredientLookup = (ingredients: Ingredient[]): IngredientLookup =>
  new Map(ingredients.map((ingredient) => [String(ingredient.id), ingredient]));

const buildMenuItemLookup = (
  menuItems: MenuItem[],
  menuCategories: MenuCategory[],
): MenuItemLookup => {
  const categoriesById = new Map(
    menuCategories.map((category) => [
      String(category.id),
      readCustomizationString(category.name, category.name_en, category.name_el),
    ]),
  );

  return new Map(
    menuItems.map((item) => {
      const categoryId = readCustomizationString(item.category_id, item.category);
      return [
        String(item.id),
        {
          name: readCustomizationString(item.name, item.name_en, item.name_el),
          categoryId,
          categoryName:
            categoriesById.get(categoryId) ||
            readCustomizationString((item as any).category_name, (item as any).categoryName),
        },
      ];
    }),
  );
};

const resolveCustomizationIngredient = (customization: any, ingredientLookup?: IngredientLookup) => {
  const existingIngredient = customization?.ingredient || {};
  const ingredientId = readCustomizationString(
    existingIngredient.id,
    customization?.ingredient_id,
    customization?.ingredientId,
    customization?.id,
    customization?.customizationId,
    customization?.optionId,
  );
  const catalogIngredient = ingredientId ? ingredientLookup?.get(ingredientId) : undefined;
  const name =
    readCustomizationString(
      existingIngredient.name,
      existingIngredient.name_en,
      customization?.ingredient_name,
      customization?.ingredientName,
      customization?.name,
      customization?.name_en,
      customization?.optionName,
      customization?.label,
      catalogIngredient?.name,
      catalogIngredient?.name_en,
      catalogIngredient?.name_el,
    ) || 'Unknown';

  return {
    ...catalogIngredient,
    ...existingIngredient,
    id: ingredientId || readCustomizationString(existingIngredient.id) || name,
    name,
    name_en:
      readCustomizationString(
        existingIngredient.name_en,
        customization?.name_en,
        catalogIngredient?.name_en,
        catalogIngredient?.name,
      ) || name,
    name_el:
      readCustomizationString(
        existingIngredient.name_el,
        customization?.name_el,
        catalogIngredient?.name_el,
      ) || '',
    price: readCustomizationNumber(customization?.price, existingIngredient.price, catalogIngredient?.price) ?? 0,
    pickup_price: readCustomizationNumber(
      customization?.pickup_price,
      existingIngredient.pickup_price,
      catalogIngredient?.pickup_price,
      customization?.price,
      existingIngredient.price,
      catalogIngredient?.price,
    ),
    delivery_price: readCustomizationNumber(
      customization?.delivery_price,
      existingIngredient.delivery_price,
      catalogIngredient?.delivery_price,
      customization?.price,
      existingIngredient.price,
      catalogIngredient?.price,
    ),
    dine_in_price: readCustomizationNumber(
      customization?.dine_in_price,
      existingIngredient.dine_in_price,
      catalogIngredient?.dine_in_price,
      customization?.price,
      existingIngredient.price,
      catalogIngredient?.price,
    ),
    category_name:
      readCustomizationString(
        existingIngredient.category_name,
        customization?.category_name,
        customization?.categoryName,
        customization?.group_name,
        customization?.groupName,
        catalogIngredient?.category_name,
      ) || undefined,
  };
};

interface LoyaltySettingsState {
  is_active: boolean;
  redemption_rate: number;
  min_redemption_points: number;
}

interface LoyaltyCustomerState {
  customer_id?: string | null;
  points_balance: number;
  tier?: string | null;
  customer_name?: string | null;
}

type CheckoutPhase = 'editing' | 'payment' | 'finishing';

/**
 * True when the menu's own dialog is the top-most `[role="dialog"]` and the
 * keystroke is not aimed at another dialog. The "type to search" redirect
 * runs only then: with the address re-pick (or any other modal) stacked over
 * the menu, printable keys must stay in that modal, not jump into the hidden
 * menu search behind it.
 */
export function isMenuTopMostDialog(
  menuElement: Element,
  keyTargets: ReadonlyArray<EventTarget | Element | null | undefined> = [],
): boolean {
  if (typeof document === 'undefined') {
    return true;
  }
  const menuDialog = menuElement.closest('[role="dialog"]');
  const dialogs = document.querySelectorAll('[role="dialog"]');
  const topMost = dialogs.length > 0 ? dialogs[dialogs.length - 1] : null;
  if (topMost && topMost !== menuDialog) {
    return false;
  }
  return !keyTargets.some((target) => {
    if (!target || typeof (target as Element).closest !== 'function') {
      return false;
    }
    const dialog = (target as Element).closest('[role="dialog"]');
    return Boolean(dialog && dialog !== menuDialog);
  });
}

/**
 * Founder 01/11/2026 («Τίποτα»): Split hands the admitted cart to the split window instead of saving the order.
 * `commit` saves the order together with its first payment (the checkout's own confirmation and create);
 * `backOut` ends the admission and shows the payment window again, the cart unchanged.
 */
export interface MenuSplitCheckoutSession {
  submission: Record<string, any>;
  commit: (firstPayment: Record<string, unknown>) => Promise<boolean>;
  backOut: () => Promise<void>;
}

interface MenuModalProps {
  salonMode?: boolean;
  isOpen: boolean;
  onClose: () => void;
  draftContext?: Record<string, any>;
  onDraftRestore?: (context: Record<string, any>, renewal?: { previousCheckoutRequestId: string }) => void;
  onRecoveredOrder?: (order: any) => Promise<void>;
  /** A manager parked the frozen checkout: the host's checkout id ends with it. */
  onCheckoutParked?: () => void;
  selectedCustomer?: any;
  selectedAddress?: any;
  orderType?: 'pickup' | 'delivery' | 'dine-in';
  isProcessingOrder?: boolean;
  deliveryZoneInfo?: DeliveryBoundaryValidationResponse | null;
  /**
   * Re-opens the delivery address so the cashier can pick it again from the
   * suggestions. Offered with the "delivery zone not checked" notice.
   */
  onRepickDeliveryAddress?: () => void;
  roomChargeContext?: RoomChargeContext | null;
  onOrderComplete?: (orderData: {
    clientRequestId?: string;
    items: any[];
    total: number;
    customer?: any;
    address?: any;
    orderType?: string;
    notes?: string;
    paymentData?: any;
    discountPercentage?: number;
    discountAmount?: number;
    manualDiscountMode?: 'percentage' | 'fixed';
    manualDiscountValue?: number;
    coupon_id?: string | null;
    coupon_code?: string | null;
    coupon_discount_amount?: number;
    loyalty_redemption?: {
      customer_id: string;
      points_redeemed: number;
      discount_amount: number;
    } | null;
    loyalty_discount_amount?: number;
    loyalty_points_redeemed?: number;
    loyalty_checkout_secured?: boolean;
    total_discount_amount?: number;
    is_ghost?: boolean;
    ghost_source?: string | null;
    ghost_metadata?: Record<string, unknown> | null;
    deliveryFee?: number;
    deliveryZoneInfo?: DeliveryBoundaryValidationResponse | null;
  }) => Promise<boolean> | boolean;
  /**
   * Split for an order paid now: nothing is saved until the first portion is paid (see MenuSplitCheckoutSession).
   * The host passes it for counter orders only; a table order is saved to its table and paid later.
   */
  onSplitCheckout?: (session: MenuSplitCheckoutSession) => void;
  /** Service sale (salon #76): find or create a saved customer, so the sale earns and redeems points. */
  onPickSavedCustomer?: () => void;
  // Edit mode props
  editMode?: boolean;
  editOrderId?: string;
  editSupabaseId?: string;
  editOrderNumber?: string;
  /**
   * The order type the items were LAST PRICED under. Callers that convert
   * the order before opening the edit session (pickup -> delivery stamps
   * order_type ahead of the reopen) must pass the PRE-conversion type here
   * so hydration knows the lines still need retiering; when omitted, the
   * stored order row's type is used.
   */
  editSourceOrderType?: string;
  editHeaders?: MenuEditHeaders;
  initialCartItems?: any[];
  onEditPreflight?: (orderData: MenuOrderEditData) => Promise<MenuEditPreflight>;
  onEditComplete?: (orderData: MenuOrderEditData, lifecycle?: { beforeCommit: (submission: Record<string, unknown>) => Promise<void> }) => Promise<void> | void;
}

export const MenuModal: React.FC<MenuModalProps> = ({
  isOpen,
  onClose,
  salonMode: requestedSalonMode = false,
  draftContext,
  onDraftRestore,
  onRecoveredOrder,
  onCheckoutParked,
  selectedCustomer,
  selectedAddress,
  orderType = 'delivery',
  isProcessingOrder = false,
  deliveryZoneInfo,
  onRepickDeliveryAddress,
  roomChargeContext = null,
  onOrderComplete,
  onSplitCheckout,
  onPickSavedCustomer,
  // Edit mode props
  editMode = false,
  editOrderId,
  editSupabaseId,
  editOrderNumber,
  editSourceOrderType,
  editHeaders,
  initialCartItems = [],
  onEditPreflight,
  onEditComplete
}) => {


  const { t } = useTranslation();
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  const {
    maxDiscountPercentage: storeMaxDiscountPercentage,
    unavailable: discountCapUnavailable,
    refreshSettings: retryDiscountSettings,
  } = useDiscountSettings();
  // No discount on an assumed cap while the store's cap cannot be read.
  const maxDiscountPercentage = discountCapUnavailable ? 0 : storeMaxDiscountPercentage;
  const {
    validateAddress: validateDeliveryAddress,
    isValidating: isValidatingDeliveryFee,
  } = useDeliveryValidation({ debounceMs: 0 });
  const { staff } = useShift();
  const { resolvedTheme } = useTheme();
  // The weekly window already counts today's live orders, so with the short
  // refresh cadence the ranking follows the day's waves without letting one
  // early-morning sale displace the week's true bestsellers.
  const {
    topSellerIds,
    rankedTopSellerIds,
    topSellers,
    lastUpdated: featuredLastUpdated,
    refresh: refreshFeaturedItems,
  } = useFeaturedItems(staff?.branchId || null, {
    strategy: 'weekly',
    limit: 20,
  });
  const { hasModule } = useAcquiredModules();
  const hasDeliveryModule = hasModule(MODULE_IDS.DELIVERY);
  const hasDeliveryZonesModule = hasModule(MODULE_IDS.DELIVERY_ZONES);
  const hasDeliveryPro = hasDeliveryModule && hasDeliveryZonesModule;
  const hasLoyaltyModule = hasModule(MODULE_IDS.LOYALTY);
  const bridge = getBridge();
  const [selectedCategory, setSelectedCategory] = useState<string>("featured");
  const [selectedSubcategory, setSelectedSubcategory] = useState<string>("");
  const [selectedMenuItem, setSelectedMenuItem] = useState<any>(null);
  const [cartItems, setCartItems] = useState<MenuModalCartItem[]>([]);
  const draftPersistence = useCheckoutDraftPersistence(isOpen, draft => {
    if (checkoutPhase !== 'editing' || editSubmissionInFlight.current || closingDraft.current) return false;
    // A different editor's slot cannot be installed through this modal. Its
    // normal opening flow owns that transition and may write during hydration.
    return !draft || (Boolean(draft.context.editMode) === editMode &&
      (!editMode || draft.context.editOrderId === editOrderId));
  });
  const admittedCheckoutRef = useRef<{ submission: Record<string, any>; confirmed: boolean; fallbackOrderId?: string } | null>(null);
  useEffect(() => { if (!isOpen) admittedCheckoutRef.current = null; }, [isOpen]);
  const salonMode = requestedSalonMode || draftPersistence.restored?.context.salonMode === true;
  const { runWithPrivilegedConfirmation, confirmationModal } = usePrivilegedActionConfirmation();
  const restoredDraftRef = useRef<string | null>(null);
  const contextRestoreRequestedRef = useRef<string | null>(null);
  const [contextRestoreTick, setContextRestoreTick] = useState(0);
  const editOriginalOrderRef = useRef<Record<string, any> | null>(null);
  const editExpectedVersionRef = useRef<number | undefined>(undefined);
  const [draftRecoveryBusy, setDraftRecoveryBusy] = useState(false);
  const [discardEditTarget, setDiscardEditTarget] = useState<'refused' | 'order' | null>(null);
  const draftRecoveryInFlight = useRef(false);
  // Fix 4 (06/10/2026): a confirmed correction the till proved was never
  // applied (its journal is refused and nothing carries its event) can be
  // prepared again under a new event that replaces it, or closed by a manager
  // without recording money. Neither collects or returns anything again.
  const [refusedEdit, setRefusedEdit] = useState<{ event: string; orderId: string } | null>(null);
  const [heldEditOrderId, setHeldEditOrderId] = useState<string | null>(null);
  // Tomikro 25-26/10/2026: "Refresh the order" never re-read the server. A
  // refused correction now offers a real refresh of the order from the
  // server; the cashier then opens it again. Nothing was charged.
  const [staleEdit, setStaleEdit] = useState(false);
  const [staleRefreshBusy, setStaleRefreshBusy] = useState(false);
  const staleRefreshGeneration = useRef(0);
  useEffect(() => {
    staleRefreshGeneration.current += 1;
    setStaleRefreshBusy(false);
  }, [isOpen, editOrderId]);
  // Tomikro 21/10/2026: a card admitted before the till closed, with no order,
  // terminal row or held payment anywhere, used to end in "needs
  // reconciliation" for good. The cashier now answers what the bank POS shows
  // (`chargeConfirmable` is false where the till's own cash register charges
  // cards and has no record of it). Whatever a check still cannot settle, a
  // manager can park, so one frozen checkout never blocks the till.
  const [cardRecovery, setCardRecovery] = useState<{ chargeConfirmable: boolean; confirmed: boolean } | null>(null);
  const [parkOffered, setParkOffered] = useState(false);
  const supersedesEditEventRef = useRef<string | undefined>(undefined);
  const [legacyCurrency, setLegacyCurrency] = useState<{ shiftId: string; currency: string; orderId?: string } | null>(null);
  const [legacyCurrencyPin, setLegacyCurrencyPin] = useState('');
  const [legacyCurrencyBusy, setLegacyCurrencyBusy] = useState(false);
  const [legacyCurrencyError, setLegacyCurrencyError] = useState('');
  const [offerEvaluation, setOfferEvaluation] = useState<CatalogOfferEvaluationResult | null>(null);
  const [showPaymentModal, setShowPaymentModal] = useState(false);
  const [checkoutPhase, setCheckoutPhase] = useState<CheckoutPhase>('editing');
  // Split payment state managed by OrderDashboard (SplitPaymentModal renders there)
  const [manualDiscountMode, setManualDiscountMode] = useState<'percentage' | 'fixed'>('percentage');
  const [manualDiscountValue, setManualDiscountValue] = useState<number>(0);
    const [manualDeliveryFee, setManualDeliveryFee] = useState<number>(0);
    const manualDeliveryFeeEditedRef = useRef(false);
  const [ghostModeFeatureEnabled, setGhostModeFeatureEnabled] = useState(false);
  const [ghostModeArmed, setGhostModeArmed] = useState(false);
  const [ghostModeArmedAt, setGhostModeArmedAt] = useState<string | null>(null);
  const [categories, setCategories] = useState<Array<{id: string, name: string, icon?: string}>>([]);
  const categoryNamesById = React.useMemo(
    () => new Map(categories.map((category) => [category.id, category.name])),
    [categories],
  );
  const [menuItemsForCategoryTabs, setMenuItemsForCategoryTabs] = useState<MenuItem[]>([]);
  const [isMenuCatalogLoading, setIsMenuCatalogLoading] = useState(false);
  const [menuCatalogError, setMenuCatalogError] = useState<string | null>(null);
  const [isSavingEdit, setIsSavingEdit] = useState(false);
  const editSubmissionInFlight = useRef(false);
  const [isSavingCheckout, setIsSavingCheckout] = useState(false);
  const checkoutSaveInFlight = useRef(false);
  const [isLoadingItems, setIsLoadingItems] = useState(false);
  const [isLocalProcessing, setIsLocalProcessing] = useState(false);
  const effectiveProcessing = isProcessingOrder || isLocalProcessing;
  const [menuSearchQuery, setMenuSearchQuery] = useState('');
  const menuSearchRef = useRef<HTMLInputElement>(null);
  const offerValidationRequestIdRef = useRef(0);
  const [combos, setCombos] = useState<MenuCombo[]>([]);
  const [selectedCombo, setSelectedCombo] = useState<MenuCombo | null>(null);
  const refocusMenuSearch = useCallback(() => {
    if (typeof window === 'undefined') return;
    window.setTimeout(() => menuSearchRef.current?.focus(), 50);
  }, []);
  const handleFeaturedShortcutNavigate = useCallback((
    categoryId: string,
    subcategoryId = '',
  ) => {
    setSelectedCategory(categoryId);
    setSelectedSubcategory(subcategoryId);
    setMenuSearchQuery('');
  }, []);

  useEffect(() => {
    if (!isOpen) {
      setShowPaymentModal(false);
      setHeldEditOrderId(null);
      setCheckoutPhase('editing');
      setLegacyCurrency(null);
      setLegacyCurrencyPin('');
      setLegacyCurrencyError('');
    }
  }, [isOpen]);

  // Every menu open re-checks the Featured ranking so the tab keeps replacing
  // items with what is actually selling right now. The 2-minute staleness
  // guard keeps back-to-back orders from recomputing for nothing.
  const featuredLastUpdatedRef = useRef(featuredLastUpdated);
  featuredLastUpdatedRef.current = featuredLastUpdated;
  useEffect(() => {
    if (!isOpen) return;
    const last = featuredLastUpdatedRef.current;
    if (!last || Date.now() - last.getTime() > 2 * 60 * 1000) {
      void refreshFeaturedItems();
    }
  }, [isOpen, refreshFeaturedItems]);

  // Capture keyboard input and redirect to search bar when typing printable characters
  useEffect(() => {
    if (!isOpen) return;
    if (selectedMenuItem || selectedCombo || showPaymentModal) return;
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.altKey || e.metaKey) return;
      if (e.key.length !== 1) return; // only printable characters
      const active = document.activeElement;
      if (active?.tagName === 'INPUT' || active?.tagName === 'TEXTAREA') return;
      const searchInput = menuSearchRef.current;
      if (!searchInput) return;
      // Another dialog stacked over the menu (the address re-pick, a customer
      // form) owns the keyboard: its keystrokes must never land in the hidden
      // menu search behind it.
      if (!isMenuTopMostDialog(searchInput, [e.target, active])) return;
      searchInput.focus();
    };
    document.addEventListener('keydown', handleKeyDown);
    return () => document.removeEventListener('keydown', handleKeyDown);
  }, [isOpen, selectedCombo, selectedMenuItem, showPaymentModal]);

  // Customer popover state (for pickup orders)
  const [showCustomerPopover, setShowCustomerPopover] = useState(false);
  const closingDraft = useRef(false);
  // A close asked for while the saved draft is still loading waits for it.
  const [closeRequested, setCloseRequested] = useState(false);
  const pickupCustomerEditedRef = useRef(false);
  const [pickupCustomerDraft, setPickupCustomerDraft] = useState(() => readPickupCustomerDraft(selectedCustomer));
  const { name: pickupCustomerName, phone: pickupCustomerPhone, notes: pickupCustomerNotes } = pickupCustomerDraft;
  const pickupFormSessionRef = useRef<string | null>(null);
  const pickupFormSession = JSON.stringify([
    editMode ? ['edit', editOrderId, editSupabaseId] : ['new'],
    orderType,
    pickupCustomerIdentity(selectedCustomer),
  ]);
  useEffect(() => {
    if (!isOpen) {
      pickupFormSessionRef.current = null;
      setShowCustomerPopover(false);
      return;
    }
    if (pickupFormSessionRef.current === pickupFormSession) return;
    pickupFormSessionRef.current = pickupFormSession;
    pickupCustomerEditedRef.current = false;
    setPickupCustomerDraft(readPickupCustomerDraft(selectedCustomer));
  }, [isOpen, pickupFormSession, selectedCustomer]);

  // Payment hides only the menu surface; isOpen stays true and the draft
  // survives that transition. Both checkout paths use this immutable snapshot.
  const checkoutCustomerDetails = React.useMemo(() => orderType === 'pickup'
    ? buildPickupOrderDetails(selectedCustomer, pickupCustomerDraft)
    : { customer: selectedCustomer, notes: '' },
  [orderType, selectedCustomer, pickupCustomerDraft]);

  // Escape closes ONLY the customer details popover. The popover renders with
  // role="dialog" above the MenuModal, so MenuModal's own Escape handler already
  // self-suppresses (isTopMostDialog). This just supplies the missing close so the
  // topmost overlay collapses while the parent order-entry modal stays open.
  useEffect(() => {
    if (!showCustomerPopover) {
      return;
    }
    const onEscape = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setShowCustomerPopover(false);
      }
    };
    window.addEventListener('keydown', onEscape);
    return () => {
      window.removeEventListener('keydown', onEscape);
    };
  }, [showCustomerPopover]);

  // Editing corrections leave the new-order slot; pending money keeps recovery.
  // A close during loading waits until the saved draft has been classified.
  const requestClose = useCallback(async () => {
    if (!isOpen || closingDraft.current || editSubmissionInFlight.current || checkoutPhase !== 'editing') return;
    if (draftRecoveryInFlight.current && draftPersistence.status === 'loading') return;
    if (draftPersistence.isPending() && draftPersistence.error === 'draftSaveFailed') return;
    if (draftPersistence.isPending() || (!editMode && draftPersistence.hasSubmission())) { onClose(); return; }
    if (draftPersistence.status === 'loading' || (draftPersistence.status === 'loaded' && !draftPersistence.error)) {
      setCloseRequested(true);
      return;
    }
    if (draftPersistence.status !== 'ready') { onClose(); return; }
    closingDraft.current = true;
    try {
      if (editMode) await draftPersistence.setAsideEdit();
      else await draftPersistence.clear(false);
      setCartItems([]);
      onClose();
    } catch {
      toast.error(t('modals.menu.draftDiscardFailed', { defaultValue: 'The saved cart could not be discarded. It has been retained.' }));
    } finally { closingDraft.current = false; }
  }, [isOpen, editMode, checkoutPhase, draftPersistence.status, draftPersistence.error, draftPersistence.clear, draftPersistence.setAsideEdit, onClose, t]);

  // Hiding the menu for PaymentModal is not a request to abandon the cart.
  const handleMenuSurfaceClose = useCallback(() => {
    if (checkoutPhase === 'editing') void requestClose();
  }, [checkoutPhase, requestClose]);

  // Finish a close that waited for the saved draft: once hydration is ready
  // (or the draft is unreadable, invalidated or cannot be hydrated), run the
  // same guarded close.
  useEffect(() => {
    if (!closeRequested) return;
    if (!isOpen) { setCloseRequested(false); return; }
    if (draftPersistence.status === 'loading' || (draftPersistence.status === 'loaded' && !draftPersistence.error)) return;
    setCloseRequested(false);
    void requestClose();
  }, [closeRequested, isOpen, draftPersistence.status, draftPersistence.error, requestClose]);

  const customerChipName = orderType === 'pickup'
    ? pickupCustomerName.trim() : selectedCustomer?.name || '';
  const customerChipPhone = orderType === 'pickup'
    ? pickupCustomerPhone.trim() : selectedCustomer?.phone_number || selectedCustomer?.phone || '';
  const hasCustomerInfo = !!(customerChipName || customerChipPhone);

  useKdsLiveDraftSync({
    enabled: !editMode && !salonMode,
    isOpen,
    cartItems,
    orderType,
  });

  // Coupon state
  const [appliedCoupon, setAppliedCoupon] = useState<AppliedCoupon | null>(null);
  const [isValidatingCoupon, setIsValidatingCoupon] = useState(false);
  const [couponError, setCouponError] = useState<string | null>(null);

  // Loyalty redemption state. This is a pending cart discount until the order
  // has been created; points are deducted only after a real order_id exists.
  const [loyaltySettings, setLoyaltySettings] = useState<LoyaltySettingsState | null>(null);
  const [loyaltyCustomer, setLoyaltyCustomer] = useState<LoyaltyCustomerState | null>(null);
  const [isLoadingLoyalty, setIsLoadingLoyalty] = useState(false);
  const [isLoyaltyRedeemModalOpen, setIsLoyaltyRedeemModalOpen] = useState(false);
  const [appliedLoyaltyRedemption, setAppliedLoyaltyRedemption] =
    useState<AppliedLoyaltyRedemption | null>(null);

  // State for editing a cart item
  const [editingCartItem, setEditingCartItem] = useState<any>(null);

  // State for locally fetched delivery zone info (when not provided via props)
  const [localDeliveryZoneInfo, setLocalDeliveryZoneInfo] = useState<DeliveryBoundaryValidationResponse | null>(null);
  const [resolvedSelectedAddressCoordinates, setResolvedSelectedAddressCoordinates] =
    useState<{ lat: number; lng: number } | null>(null);
  const [isResolvingSelectedAddressCoordinates, setIsResolvingSelectedAddressCoordinates] =
    useState(false);

  // State for default minimum order amount (from delivery zones)
  const [defaultMinimumOrderAmount, setDefaultMinimumOrderAmount] = useState<number>(0);

  // Track if we've loaded items for this edit session to prevent infinite loops
  const hasLoadedItemsRef = React.useRef(false);
  const lastEditOrderIdRef = React.useRef<string | undefined>(undefined);
  // Tracks the order type we most recently repriced the cart for. Used by
  // the reprice effect below to avoid re-entering on its own setCartItems
  // update while still allowing repricing when cart items arrive AFTER an
  // orderType change (common in the edit-open flow).
  const repricedForOrderTypeRef = React.useRef<string | null>(null);
  // The order type the order was STORED under, captured while hydrating the
  // edit session (from the local order row). Used to seed the ref above so a
  // plain edit (type unchanged) never reprices hydrated lines, while a
  // genuine "Change Order Type" edit still does.
  const editSourceOrderTypeRef = React.useRef<string | null>(null);
  const shouldApplyGhostMode = ghostModeFeatureEnabled && ghostModeArmed;
  const shouldBypassPaymentWithGhostMode = shouldApplyGhostMode;

  const parseBooleanSetting = (value: unknown): boolean => {
    if (value === true || value === 1) return true;
    if (typeof value === 'string') {
      const trimmed = value.trim();
      if (!trimmed) return false;
      if ((trimmed.startsWith('"') && trimmed.endsWith('"')) || (trimmed.startsWith("'") && trimmed.endsWith("'"))) {
        const unwrapped = trimmed.slice(1, -1).trim().toLowerCase();
        return unwrapped === 'true' || unwrapped === '1' || unwrapped === 'yes' || unwrapped === 'on';
      }
      const normalized = trimmed.toLowerCase();
      return normalized === 'true' || normalized === '1' || normalized === 'yes' || normalized === 'on';
    }
    return false;
  };

  // Parents rebuild the address object on every render. The zone check keys
  // on the address's content, so an identical address is never searched or
  // checked again just because the parent re-rendered.
  const zoneAddressKey = savedAddressIdentityKey(selectedAddress);
  const zoneAddressRef = useRef<{ key: string; address: any }>({ key: zoneAddressKey, address: selectedAddress });
  if (zoneAddressRef.current.key !== zoneAddressKey) {
    zoneAddressRef.current = { key: zoneAddressKey, address: selectedAddress };
  }
  const zoneSelectedAddress = zoneAddressRef.current.address;

  // Effective delivery zone info - use the caller's verdict when it actually
  // checked the zone; a "not checked" verdict (no usable point) lets the menu
  // try the address's automatic geolocation and check the zone itself.
  const isProvidedZoneInfoUsable = Boolean(deliveryZoneInfo) && !isDeliveryZoneUnchecked(deliveryZoneInfo);
  // The store's zones, local-first: offline this is the till's cached list.
  const loadStoreDeliveryZones = useCallback(async (preferredBranchId: string | null) => {
    const refreshed = await refreshTerminalCredentialCache();
    const branchId = preferredBranchId || refreshed.branchId || getCachedTerminalCredentials().branchId;
    if (!branchId) {
      return [];
    }
    return isBrowser()
      ? await import('../../utils/api-helpers').then(({ posApiGet }) =>
          posApiGet<any[]>(`pos/delivery-zones?branch_id=${branchId}`),
        )
      : await bridge.branchData.getDeliveryZones({ branch_id: branchId });
  }, [bridge.branchData]);
  // Offline week Ω6β: offline, an address that cannot be located (its Google
  // point expired after 28 days, or it has none) gets its zone from the
  // cashier, chosen from the store's cached zones. Never fee 0 without that
  // choice; never the expired point.
  const offlineZoneChoice = useOfflineDeliveryZoneChoice({
    enabled: isOpen && orderType === 'delivery' && hasDeliveryPro && !editMode,
    address: zoneSelectedAddress,
    addressKey: zoneAddressKey,
    located: Boolean(resolvedSelectedAddressCoordinates ?? extractSavedAddressCoordinates(zoneSelectedAddress)),
    resolving: isResolvingSelectedAddressCoordinates,
    providedZoneUsable: isProvidedZoneInfoUsable,
    branchId: staff?.branchId ?? null,
    loadZones: loadStoreDeliveryZones,
  });
  const effectiveDeliveryZoneInfo = offlineZoneChoice.active
    ? offlineZoneChoice.zoneInfo
    : isProvidedZoneInfoUsable
      ? deliveryZoneInfo
      : localDeliveryZoneInfo || deliveryZoneInfo || null;

  // Effective minimum order amount - prefer zone-specific, fallback to default
  const effectiveMinimumOrderAmount = hasDeliveryPro
    ? (effectiveDeliveryZoneInfo?.zone?.minimumOrderAmount ?? defaultMinimumOrderAmount)
    : 0;

  const loyaltyCustomerId = resolvePersistedCustomerId(
    selectedCustomer?.id,
    selectedCustomer?.customer_id,
    selectedCustomer?.customerId,
  );
  const selectedCustomerName =
    selectedCustomer?.name ||
    selectedCustomer?.customer_name ||
    selectedCustomer?.full_name ||
    null;

  useEffect(() => {
    let cancelled = false;

    setAppliedLoyaltyRedemption(null);
    setIsLoyaltyRedeemModalOpen(false);

    if (!isOpen || editMode || !hasLoyaltyModule || !loyaltyCustomerId) {
      setLoyaltySettings(null);
      setLoyaltyCustomer(null);
      setIsLoadingLoyalty(false);
      return;
    }

    setIsLoadingLoyalty(true);
    Promise.all([
      bridge.loyalty.getSettings().catch((error: unknown) => {
        console.warn('[MenuModal] Failed to load loyalty settings:', error);
        return null;
      }),
      bridge.loyalty.getCustomerBalance(loyaltyCustomerId).catch((error: unknown) => {
        console.warn('[MenuModal] Failed to load loyalty balance:', error);
        return null;
      }),
    ])
      .then(([settingsResult, balanceResult]: [any, any]) => {
        if (cancelled) return;

        const settings = settingsResult?.settings;
        setLoyaltySettings(settings ? {
          is_active: settings.is_active === true,
          redemption_rate: Number(settings.redemption_rate ?? 0.01) || 0.01,
          min_redemption_points: Number(settings.min_redemption_points ?? 100) || 100,
        } : null);

        const customer = balanceResult?.customer;
        setLoyaltyCustomer(customer ? {
          customer_id: customer.customer_id ?? loyaltyCustomerId,
          points_balance: Number(customer.points_balance ?? 0) || 0,
          tier: customer.tier ?? null,
          customer_name: customer.customer_name ?? selectedCustomerName,
        } : null);
      })
      .finally(() => {
        if (!cancelled) {
          setIsLoadingLoyalty(false);
        }
      });

    return () => {
      cancelled = true;
    };
  }, [
    bridge.loyalty,
    editMode,
    hasLoyaltyModule,
    isOpen,
    loyaltyCustomerId,
    selectedCustomerName,
  ]);

  const buildSelectedAddressString = useCallback(() => {
    return buildSavedAddressQuery(zoneSelectedAddress);
  }, [zoneSelectedAddress]);

  const getSelectedAddressCoordinates = useCallback(() => {
    return extractSavedAddressCoordinates(zoneSelectedAddress) ?? undefined;
  }, [zoneSelectedAddress]);

  const getSelectedAddressValidationTarget = useCallback(() => {
    return (resolvedSelectedAddressCoordinates ?? getSelectedAddressCoordinates()) ?? buildSelectedAddressString();
  }, [buildSelectedAddressString, getSelectedAddressCoordinates, resolvedSelectedAddressCoordinates]);

  // Re-runs when the connection changes (offlineZoneChoice.offline): offline
  // the address is never searched, so once the connection returns it is
  // located online again, as before.
  useEffect(() => {
    let cancelled = false;

    const resolveCoordinates = async () => {
      // Geolocation only serves the zone check: never search (a billable
      // lookup) when this store has no delivery zones or an order is edited.
      if (!isOpen || orderType !== 'delivery' || !zoneSelectedAddress || !hasDeliveryPro || editMode) {
        setResolvedSelectedAddressCoordinates(null);
        setIsResolvingSelectedAddressCoordinates(false);
        return;
      }

      const existingCoordinates = getSelectedAddressCoordinates();
      if (existingCoordinates) {
        setResolvedSelectedAddressCoordinates(existingCoordinates);
        setIsResolvingSelectedAddressCoordinates(false);
        return;
      }

      setResolvedSelectedAddressCoordinates(null);
      setIsResolvingSelectedAddressCoordinates(true);

      try {
        const refreshed = await refreshTerminalCredentialCache();
        const resolved = await resolveSavedAddressCoordinates(
          zoneSelectedAddress,
          staff?.branchId || refreshed.branchId || getCachedTerminalCredentials().branchId || undefined
        );

        if (cancelled) {
          return;
        }

        if (!resolved?.coordinates) {
          setResolvedSelectedAddressCoordinates(null);
          return;
        }

        setResolvedSelectedAddressCoordinates(resolved.coordinates);

        // Only a point accepted by the area rule (municipality or postal code
        // matches the saved address) is written back.
        try {
          await persistGeocodedSavedAddressCoordinates({
            address: zoneSelectedAddress,
            customerId: resolvePersistedCustomerId(
              selectedCustomer?.id,
              (zoneSelectedAddress as any)?.customer_id,
            ),
            resolved,
            isLegacyFallback: isLegacyFallbackAddress(zoneSelectedAddress),
            updateAddress: (addressId, updates, expectedVersion) =>
              bridge.customers.updateAddress(addressId, updates, expectedVersion),
          });
        } catch (error) {
          console.warn('[MenuModal] Failed to persist resolved address coordinates:', error);
        }
      } catch (error) {
        if (!cancelled) {
          console.warn('[MenuModal] Failed to resolve saved address coordinates:', error);
          setResolvedSelectedAddressCoordinates(null);
        }
      } finally {
        if (!cancelled) {
          setIsResolvingSelectedAddressCoordinates(false);
        }
      }
    };

    void resolveCoordinates();

    return () => {
      cancelled = true;
    };
  }, [bridge.customers, editMode, getSelectedAddressCoordinates, hasDeliveryPro, isOpen, offlineZoneChoice.offline, orderType, selectedCustomer?.id, staff?.branchId, zoneSelectedAddress]);

  // Fetch order items from backend
  const fetchOrderItems = useCallback(async (orderId: string, supabaseId?: string): Promise<any[]> => {
    try {
      console.log('[MenuModal] fetchOrderItems - orderId:', orderId, 'supabaseId:', supabaseId);
      
      // First try to get order from local DB using local ID
      const localOrderResponse: any = await bridge.orders.getById(orderId);
      const localOrder = localOrderResponse?.data ?? localOrderResponse;
      console.log('[MenuModal] Local order result:', localOrder?.id, 'items:', localOrder?.items?.length);
      // Capture the type the order was stored under (even when items end up
      // coming from the Supabase fallback) so hydration can tell a plain edit
      // apart from a genuine order-type change.
      const version = Number(localOrder?.remote_version ?? localOrder?.remoteVersion ?? localOrder?.version);
      editExpectedVersionRef.current = Number.isSafeInteger(version) && version > 0 ? version : undefined;
      editOriginalOrderRef.current = localOrder;
      if (localOrder && !pickupCustomerEditedRef.current) setPickupCustomerDraft({
        name: localOrder.customer_name ?? localOrder.customerName ?? '', phone: localOrder.customer_phone ?? localOrder.customerPhone ?? '', notes: localOrder.notes ?? '',
      });
      const storedOrderType = localOrder?.orderType ?? localOrder?.order_type;
      editSourceOrderTypeRef.current = typeof storedOrderType === 'string' && storedOrderType ? storedOrderType : null;
      if (localOrder?.items && Array.isArray(localOrder.items) && localOrder.items.length > 0) {
        console.log('[MenuModal] Loaded items from local DB:', localOrder.items.length);
        return localOrder.items;
      }

      // Fallback: fetch from Supabase using supabaseId if available, otherwise use orderId
      const supabaseOrderId = supabaseId || orderId;
      console.log('[MenuModal] Fetching from Supabase with ID:', supabaseOrderId);
      const supabaseResult: any = await bridge.orders.fetchItemsFromSupabase(supabaseOrderId);
      console.log('[MenuModal] Supabase result:', supabaseResult);
      
      // Handle both direct array response and {success, data} response format
      const supabaseItems = Array.isArray(supabaseResult) ? supabaseResult : supabaseResult?.data;
      console.log('[MenuModal] Supabase items:', supabaseItems?.length, supabaseItems);
      
      if (supabaseItems && Array.isArray(supabaseItems) && supabaseItems.length > 0) {
        console.log('[MenuModal] Loaded items from Supabase:', supabaseItems.length);
        return supabaseItems;
      }

      return [];
    } catch (error) {
      console.error('[MenuModal] Failed to fetch items:', error);
      return [];
    }
  }, [bridge.orders]);

  // Reset refs and cart when modal closes
  useEffect(() => {
      if (!isOpen || editMode || orderType !== 'delivery' || hasDeliveryPro) {return}
      manualDeliveryFeeEditedRef.current = false;
    let cancelled = false;
    void bridge.settings.get('delivery', 'delivery_fee').then((value: unknown) => {
      const raw = value && typeof value === 'object' ? (value as { value?: unknown }).value : value;
      if (!cancelled && !manualDeliveryFeeEditedRef.current) {setManualDeliveryFee(Math.max(0, Number(raw) || 0))}
    }).catch(() => {});
    return () => {cancelled = true};
  }, [isOpen, editMode, orderType, hasDeliveryPro]);

  useEffect(() => {
    if (!isOpen) {
      restoredDraftRef.current = null;
      contextRestoreRequestedRef.current = null;
      hasLoadedItemsRef.current = false;
      lastEditOrderIdRef.current = undefined;
      repricedForOrderTypeRef.current = null;
      supersedesEditEventRef.current = undefined;
      setRefusedEdit(null);
      setStaleEdit(false);
      // Reset cart when modal closes to ensure clean state for next open
      setCartItems([]);
      // Clear locally fetched delivery zone info and default minimum
      setLocalDeliveryZoneInfo(null);
      setDefaultMinimumOrderAmount(0);
      setManualDeliveryFee(0);
      // Clear combos/coupon state
      setAppliedCoupon(null);
      setCouponError(null);
      setOfferEvaluation(null);
      setSelectedCombo(null);
      setManualDiscountMode('percentage');
      setManualDiscountValue(0);
      setGhostModeArmed(false);
      setGhostModeArmedAt(null);
      setGhostModeFeatureEnabled(false);
      // Falling-edge cleanup: release the loaded menu catalog while closed.
      // menuItemsForCategoryTabs is cleared by its own loader effect below;
      // categories reload on the next open (loadCategories fires on every
      // isOpen rising edge) and combos reload whenever the combos category
      // is selected, so nothing relies on these arrays surviving a close.
      setCategories([]);
      setCombos([]);
    }
  }, [isOpen, cartItems.length]);

  useEffect(() => {
    if (!isOpen) {
      return;
    }
    const loadGhostSettings = async () => {
      try {
        const featureFlag = await bridge.settings.get('terminal', 'ghost_mode_feature_enabled');
        setGhostModeFeatureEnabled(parseBooleanSetting(featureFlag));
      } catch (error) {
        console.warn('[MenuModal] Failed to load ghost mode settings:', error);
        setGhostModeFeatureEnabled(false);
        setGhostModeArmed(false);
        setGhostModeArmedAt(null);
      }
    };
    void loadGhostSettings();
  }, [bridge.settings, isOpen]);

  const buildGhostMetadata = useCallback(() => {
    if (!shouldApplyGhostMode) {
      return null;
    }

    return {
      trigger_code: 'X/1',
      scope: 'cart_session',
      armed_at: ghostModeArmedAt,
      checkout_item_count: cartItems.length,
    };
  }, [cartItems.length, ghostModeArmedAt, shouldApplyGhostMode]);

  // Fetch delivery zone info when modal opens for delivery orders (if not provided via props)
  const zoneValidationRequestRef = useRef(0);
  useEffect(() => {
    // Only the latest check may set the verdict: an earlier answer (for the
    // address text, or another address) must not overwrite a newer one.
    const requestId = zoneValidationRequestRef.current + 1;
    zoneValidationRequestRef.current = requestId;
    const fetchDeliveryZoneInfo = async () => {
      // Skip delivery zone validation if the delivery_zones module is not acquired.
      // Orders can still be placed with fee = 0.
      if (!hasDeliveryPro) {
        setLocalDeliveryZoneInfo(null);
        return;
      }
      // Only fetch if: modal is open, order type is delivery, no zone info provided, has address, not in edit mode
      if (!isOpen || orderType !== 'delivery' || editMode) {
        setLocalDeliveryZoneInfo(null);
        return;
      }

      if (isProvidedZoneInfoUsable) {
        setLocalDeliveryZoneInfo(null);
        return;
      }

      if (!zoneSelectedAddress) {
        setLocalDeliveryZoneInfo(null);
        return;
      }

      // The address is being geolocated: check the zone with its point once
      // that settles, instead of checking the bare text first.
      if (isResolvingSelectedAddressCoordinates) {
        setLocalDeliveryZoneInfo(null);
        return;
      }

      const point = resolvedSelectedAddressCoordinates ?? getSelectedAddressCoordinates();
      if (!point && isUnlocatedZoneAddress(zoneSelectedAddress)) {
        // The geolocation effect above runs first in the same commit and marks
        // the address as resolving, so reaching here means it settled without
        // a point: the zone was not checked. A text-only request could only
        // answer requires_selection, so it is answered here without a network
        // call (same as Android's needs_selection).
        setLocalDeliveryZoneInfo(createUncheckedDeliveryZoneResult());
        return;
      }

      const validationTarget = point ?? buildSelectedAddressString();
      if (!validationTarget) {
        setLocalDeliveryZoneInfo(null);
        return;
      }

      try {
        const result = await validateDeliveryAddress(validationTarget, 0);
        if (result && zoneValidationRequestRef.current === requestId) {
          setLocalDeliveryZoneInfo(result);
        }
      } catch (error) {
        console.error('[MenuModal] Error validating delivery zone:', error);
      }
    };

    fetchDeliveryZoneInfo();
  }, [buildSelectedAddressString, editMode, getSelectedAddressCoordinates, hasDeliveryPro, isOpen, isProvidedZoneInfoUsable, isResolvingSelectedAddressCoordinates, orderType, resolvedSelectedAddressCoordinates, validateDeliveryAddress, zoneSelectedAddress]);

  // Fetch delivery zones to get default minimum order amount (fallback when validation doesn't work)
  useEffect(() => {
    const fetchDeliveryZones = async () => {
      if (!hasDeliveryPro) {
        setDefaultMinimumOrderAmount(0);
        return;
      }
      // Only fetch if: modal is open, order type is delivery, no zone info yet, not in edit mode
      if (!isOpen || orderType !== 'delivery' || editMode) {
        return;
      }

      // If we already have effective zone info with minimum amount, skip
      if (effectiveDeliveryZoneInfo?.zone?.minimumOrderAmount !== undefined) {
        return;
      }

      const refreshed = await refreshTerminalCredentialCache();
      const branchId = staff?.branchId || refreshed.branchId || getCachedTerminalCredentials().branchId;
      if (!branchId) {
        return;
      }

      try {
        const result = isBrowser()
          ? await import('../../utils/api-helpers').then(({ posApiGet }) =>
              posApiGet<any[]>(`pos/delivery-zones?branch_id=${branchId}`),
            )
          : await bridge.branchData.getDeliveryZones({ branch_id: branchId });

        if (result.success && result.data) {
          const zones = Array.isArray(result.data) ? result.data : (result.data as any).zones || [];
          // Find the first active zone with a minimum order amount, or use the lowest minimum from all active zones
          const activeZones = zones.filter((z: any) => z.is_active);
          if (activeZones.length > 0) {
            const minAmount = activeZones[0].min_order_amount || activeZones[0].minimum_order_amount || 0;
            setDefaultMinimumOrderAmount(minAmount);
          }
        }
      } catch (error) {
        console.error('[MenuModal] Error fetching delivery zones:', error);
      }
    };

    fetchDeliveryZones();
  }, [hasDeliveryPro, isOpen, orderType, editMode, staff?.branchId, effectiveDeliveryZoneInfo?.zone?.minimumOrderAmount]);

  // Transform customizations from Supabase format to MenuCart format
  const transformCustomizations = (customizations: any, ingredientLookup?: IngredientLookup): any[] => {
    return flattenCustomizationInput(customizations).map((c) => ({
      ingredient: resolveCustomizationIngredient(c, ingredientLookup),
      quantity: Math.max(1, Math.round(readCustomizationNumber(c?.quantity, c?.qty, c?.count, 1) ?? 1)),
      isLittle: c?.isLittle === true || c?.is_little === true || c?.little === true,
      isWithout: c?.isWithout === true || c?.is_without === true || c?.without === true,
    }));
  };

  // Initialize cart items when in edit mode
  useEffect(() => {
    // Skip if not open
    if (!isOpen || draftPersistence.status !== 'ready') return;

    // Skip if already loaded for this exact order
    if (editMode && hasLoadedItemsRef.current && lastEditOrderIdRef.current === editOrderId) {
      console.log('[MenuModal] Skipping load - already loaded for order:', editOrderId);
      return;
    }

    const loadItems = async () => {
      if (editMode) {
        // Mark as loaded IMMEDIATELY to prevent race conditions where this effect runs multiple times
        // before the async operations complete
        hasLoadedItemsRef.current = true;
        lastEditOrderIdRef.current = editOrderId;

        // IMPORTANT: Clear cart items first to prevent duplicates when switching between orders
        // This handles the case where the modal is already open and we're loading a different order
        setCartItems([]);
        editSourceOrderTypeRef.current = null;
        editExpectedVersionRef.current = undefined;

        let ingredientLookup: IngredientLookup = new Map();
        let menuItemLookup: MenuItemLookup = new Map();
        const [ingredientsResult, menuItemsResult, categoriesResult] = await Promise.allSettled([
          menuService.getIngredients(),
          menuService.getMenuItems(),
          menuService.getMenuCategories(),
        ]);

        if (ingredientsResult.status === 'fulfilled') {
          ingredientLookup = buildIngredientLookup(ingredientsResult.value);
        }

        if (menuItemsResult.status === 'fulfilled' && categoriesResult.status === 'fulfilled') {
          menuItemLookup = buildMenuItemLookup(menuItemsResult.value, categoriesResult.value);
        }

        if (
          ingredientsResult.status === 'rejected' ||
          menuItemsResult.status === 'rejected' ||
          categoriesResult.status === 'rejected'
        ) {
          console.warn('[MenuModal] Failed to load full catalog for edit order hydration:', {
            ingredients: ingredientsResult.status,
            menuItems: menuItemsResult.status,
            categories: categoriesResult.status,
          });
        }

        // Stale-run guard: the operator may have switched to a different
        // order (or closed the modal) while the catalog was loading — a
        // newer loadItems run owns the session now and this run must not
        // seed refs or write its order's items into the cart.
        if (lastEditOrderIdRef.current !== editOrderId) return;

        // If we have initialCartItems, use them
        if (initialCartItems && initialCartItems.length > 0) {
          // Prefilled lines still belong to a versioned existing order. Read
          // its version without replacing the caller's unsaved line edits.
          const response: any = editOrderId ? await bridge.orders.getById(editOrderId) : null;
          if (lastEditOrderIdRef.current !== editOrderId) return;
          const original = response?.data ?? response;
          editOriginalOrderRef.current = original;
          if (original && !pickupCustomerEditedRef.current) setPickupCustomerDraft({ name: original.customer_name ?? original.customerName ?? '', phone: original.customer_phone ?? original.customerPhone ?? '', notes: original.notes ?? '' });
          const version = Number(original?.remote_version ?? original?.remoteVersion ?? original?.version);
          editExpectedVersionRef.current = Number.isSafeInteger(version) && version > 0 ? version : undefined;
          editSourceOrderTypeRef.current = original?.orderType ?? original?.order_type ?? null;
          const transformedItems = initialCartItems.map((item, index) => {
            const normalizedItem = normalizePosOrderItem(item);
            const menuItemId = normalizedItem.menuItemId ?? undefined;
            const catalogMenuItem = menuItemId ? menuItemLookup.get(menuItemId) : undefined;
            const rawCustomizations =
              normalizedItem.customizations ??
              item.customizations ??
              item.selectedIngredients ??
              item.modifiers ??
              item.ingredients;
            const sourceOrderItemId =
              item.order_item_id ??
              item.orderItemId ??
              item.source_order_item_id ??
              item.sourceOrderItemId ??
              item.original_order_item_id ??
              item.originalOrderItemId ??
              item.id ??
              normalizedItem.id;
            const storedUnitPrice = normalizedItem.unit_price || normalizedItem.price || 0;
            const itemQuantity = normalizedItem.quantity || 1;
            const storedTotalPrice = normalizedItem.total_price || normalizedItem.totalPrice || 0;
            // Kiosk-created rows store unit_price base-only with an
            // ingredient-inclusive total_price; reconcile so cart math never
            // under-prices the line when it recomputes from unitPrice.
            const unitPrice = reconcileHydratedUnitPrice(storedUnitPrice, storedTotalPrice, itemQuantity);
            // normalizePosOrderItem materializes original_unit_price as an
            // echo of unit_price when the row never carried one; treating
            // that echo as a genuine operator-recorded original would flag
            // every reconciled line as price-overridden at save time.
            const storedOriginalUnitPrice = Number(
              normalizedItem.original_unit_price || normalizedItem.originalUnitPrice || 0,
            );
            return {
              id: `edit-${item.id || index}-${Date.now()}-${Math.random().toString(36).slice(2, 11)}`,
              order_item_id: sourceOrderItemId,
              orderItemId: sourceOrderItemId,
              source_order_item_id: sourceOrderItemId,
              sourceOrderItemId: sourceOrderItemId,
              menuItemId,
              name: normalizedItem.name || catalogMenuItem?.name || 'Unknown Item',
              price: unitPrice,
              quantity: itemQuantity,
              customizations: transformCustomizations(rawCustomizations, ingredientLookup),
              notes: normalizedItem.notes || '',
              totalPrice: storedTotalPrice || unitPrice * itemQuantity,
              basePrice: unitPrice,
              unitPrice,
              originalUnitPrice:
                storedOriginalUnitPrice && Math.abs(storedOriginalUnitPrice - storedUnitPrice) > 0.0001
                  ? storedOriginalUnitPrice
                  : unitPrice,
              isPriceOverridden:
                normalizedItem.is_price_overridden === true ||
                normalizedItem.isPriceOverridden === true,
              is_manual: normalizedItem.is_manual === true,
              categoryName: normalizedItem.categoryName || normalizedItem.category_name || catalogMenuItem?.categoryName || undefined,
              category_id: normalizedItem.category_id || normalizedItem.categoryId || catalogMenuItem?.categoryId || null,
              ...retainedLineFiscalFields(item),
            };
          });
          // Items supplied by the caller are already priced for the current
          // order type — pre-arm the reprice guard so hydration never
          // flattens customized lines to the bare tier price.
          repricedForOrderTypeRef.current = orderType;
          setCartItems(transformedItems);
        }
        // Otherwise fetch from backend if we have an orderId
        else if (editOrderId) {
          setIsLoadingItems(true);
          try {
            const fetchedItems = await fetchOrderItems(editOrderId, editSupabaseId);
            // Stale-run guard (see above): bail before seeding refs or
            // rendering another order's items into this session's cart.
            if (lastEditOrderIdRef.current !== editOrderId) return;
            if (fetchedItems.length > 0) {
              const transformedItems = fetchedItems.map((item, index) => {
                const normalizedItem = normalizePosOrderItem(item);
                const menuItemId = normalizedItem.menuItemId ?? undefined;
                const catalogMenuItem = menuItemId ? menuItemLookup.get(menuItemId) : undefined;
                const rawCustomizations =
                  normalizedItem.customizations ??
                  item.customizations ??
                  item.selectedIngredients ??
                  item.modifiers ??
                  item.ingredients;
                const transformedCustomizations = transformCustomizations(rawCustomizations, ingredientLookup);
                const sourceOrderItemId =
                  item.order_item_id ??
                  item.orderItemId ??
                  item.source_order_item_id ??
                  item.sourceOrderItemId ??
                  item.original_order_item_id ??
                  item.originalOrderItemId ??
                  item.id ??
                  normalizedItem.id;
                const storedUnitPrice = normalizedItem.unit_price || normalizedItem.price || 0;
                const itemQuantity = normalizedItem.quantity || 1;
                const storedTotalPrice = normalizedItem.total_price || normalizedItem.totalPrice || 0;
                // Kiosk-created rows store unit_price base-only with an
                // ingredient-inclusive total_price; reconcile so cart math
                // never under-prices the line when it recomputes from
                // unitPrice.
                const unitPrice = reconcileHydratedUnitPrice(storedUnitPrice, storedTotalPrice, itemQuantity);
                // normalizePosOrderItem materializes original_unit_price as
                // an echo of unit_price when the row never carried one;
                // treating that echo as a genuine operator-recorded original
                // would flag every reconciled line as price-overridden at
                // save time.
                const storedOriginalUnitPrice = Number(
                  normalizedItem.original_unit_price || normalizedItem.originalUnitPrice || 0,
                );
                return {
                  id: `edit-${item.id || index}-${Date.now()}-${Math.random().toString(36).slice(2, 11)}`,
                  order_item_id: sourceOrderItemId,
                  orderItemId: sourceOrderItemId,
                  source_order_item_id: sourceOrderItemId,
                  sourceOrderItemId: sourceOrderItemId,
                  menuItemId,
                  name: normalizedItem.name || catalogMenuItem?.name || 'Unknown Item',
                  price: unitPrice,
                  quantity: itemQuantity,
                  customizations: transformedCustomizations,
                  notes: normalizedItem.notes || '',
                  totalPrice: storedTotalPrice || unitPrice * itemQuantity,
                  basePrice: unitPrice,
                  unitPrice,
                  originalUnitPrice:
                    storedOriginalUnitPrice && Math.abs(storedOriginalUnitPrice - storedUnitPrice) > 0.0001
                      ? storedOriginalUnitPrice
                      : unitPrice,
                  isPriceOverridden:
                    normalizedItem.is_price_overridden === true ||
                    normalizedItem.isPriceOverridden === true,
                  is_manual: normalizedItem.is_manual === true,
                  categoryName: normalizedItem.categoryName || normalizedItem.category_name || catalogMenuItem?.categoryName || undefined,
                  category_id: normalizedItem.category_id || normalizedItem.categoryId || catalogMenuItem?.categoryId || null,
                  ...retainedLineFiscalFields(item),
                };
              });
              // Pre-arm the reprice guard: a plain edit (source type equals
              // the session type, or the source type is unknown) must keep
              // the hydrated prices untouched. Only a genuine order-type
              // change leaves the ref cleared so the reprice effect runs.
              // The caller-supplied editSourceOrderType wins over the stored
              // row's type: the pickup->delivery conversion stamps the row
              // 'delivery' BEFORE reopening this modal, so only the caller
              // knows the tier the line prices actually reflect.
              const storedSourceType = editSourceOrderType ?? editSourceOrderTypeRef.current;
              // «Υπηρεσίες» (`service`) is priced as a pickup: editing one in a pickup cart is not a type change.
              const sourceOrderType = storedSourceType === 'service' ? 'pickup' : storedSourceType;
              repricedForOrderTypeRef.current = sourceOrderType && sourceOrderType !== orderType ? null : orderType;
              setCartItems(transformedItems);
            }
          } catch (error) {
            console.error('[MenuModal] Error loading items:', error);
            toast.error(t('modals.menu.loadItemsFailed') || 'Failed to load order items');
          } finally {
            setIsLoadingItems(false);
          }
        } else {
          console.log('[MenuModal] No editOrderId provided');
        }
      } else {
        // Reset cart when opening in non-edit mode (only on first open)
        if (!hasLoadedItemsRef.current) {
          hasLoadedItemsRef.current = true;
          if (salonMode && initialCartItems.length && !restoredDraftRef.current) setCartItems(initialCartItems);
        }
      }
    };

    loadItems();
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, editMode, editOrderId, editSupabaseId, draftPersistence.status]);

  // Reprice existing cart items when the order-type tier CHANGES.
  //
  // Fires only in edit mode, and only when the session's order type differs
  // from the type the cart lines were last priced for. Hydration seeds
  // repricedForOrderTypeRef with the order's STORED type, so a plain
  // "Edit Order" open (type unchanged) never reprices — the loaded prices,
  // including each line's ingredient/customization component, are kept
  // as-is. Only the EditOptionsModal "Change Order Type" flow (or an
  // in-session type switch) leaves the ref out of sync and triggers this.
  //
  // Line items whose price was explicitly overridden by the operator are
  // skipped so we don't overwrite their intent. Manual line items (no
  // underlying menuItemId) can't be repriced because they have no tier
  // data to look up — left as-is.
  //
  // The shared `resolveCartLineUnitPrice` util is the single source of
  // truth for the reprice math: menu-item tier base (matching what
  // MenuItemGrid displays) PLUS the line's ingredient tier prices. The old
  // bare `resolveMenuItemPrice` write here flattened every customized line
  // to the subcategory base price, zeroing ingredient prices on edit.
  useEffect(() => {
    if (!isOpen || !editMode) return;
    if (!orderType) return;
    if (cartItems.length === 0) return;
    // Re-entry guard: once we've repriced for this orderType in this edit
    // session, do not fire again — subsequent cart mutations (add/remove/
    // quantity change) must not trigger a reprice loop. The ref resets in
    // the isOpen-false cleanup above, so a fresh open starts clean.
    if (repricedForOrderTypeRef.current === orderType) return;

    let cancelled = false;
    const reprice = async () => {
      const updates: Array<{ id: string; unitPrice: number; basePrice: number }> = [];
      for (const item of cartItems) {
        if (item.isPriceOverridden) continue;
        if (item.is_manual) continue;
        // Free offer-reward lines stay free across a retier — repricing
        // them to catalog tiers would charge for the promised free item.
        if (isOfferRewardLine(item)) continue;
        const menuItemId = item.menuItemId;
        if (!menuItemId) continue;
        try {
          // menuItemId / item.id may be typed as string|number depending
          // on the source; coerce to the string the bridge and Map keys
          // expect.
          const menuItem = await menuService.getMenuItemById(String(menuItemId));
          if (!menuItem) continue;
          const { basePrice: newBasePrice, unitPrice: newUnitPrice } =
            resolveCartLineUnitPrice(menuItem, item.customizations, orderType);
          if (Math.abs(newUnitPrice - (item.unitPrice ?? item.price ?? 0)) > 0.005) {
            updates.push({ id: String(item.id), unitPrice: newUnitPrice, basePrice: newBasePrice });
          }
        } catch (err) {
          console.warn(
            '[MenuModal] reprice lookup failed for menu item',
            menuItemId,
            err,
          );
        }
      }
      if (cancelled) return;
      // Mark BEFORE setCartItems: the state update below re-triggers this
      // effect (cartItems is in deps now) and we rely on the ref to
      // short-circuit the re-entry on the next pass.
      repricedForOrderTypeRef.current = orderType;
      if (updates.length === 0) return;
      const priceById = new Map(updates.map((u) => [u.id, u]));
      setCartItems((prev) =>
        prev.map((item) => {
          const update = priceById.get(String(item.id));
          if (update === undefined) return item;
          // Fix 6 (06/10/2026): a conversion to another fulfillment tier
          // reprices the line automatically; that new tier price is its
          // original, as on Android (`CartContext`). Keeping the old tier as
          // `originalUnitPrice` sent `is_price_overridden: true` and made a
          // later reverse conversion skip the line as a manual override.
          return {
            ...item,
            price: update.unitPrice,
            basePrice: update.basePrice,
            unitPrice: update.unitPrice,
            totalPrice: update.unitPrice * (item.quantity || 1),
            originalUnitPrice: update.unitPrice,
            original_unit_price: update.unitPrice,
            isPriceOverridden: false,
            is_price_overridden: false,
          };
        }),
      );
    };

    void reprice();
    return () => {
      cancelled = true;
    };
  // cartItems IS in deps: the edit-open flow populates cart items
  // asynchronously AFTER orderType flips, so we need to see the populated
  // cart before we can reprice it. The ref guard above prevents the
  // setCartItems inside this effect from looping it.
  }, [orderType, editMode, isOpen, cartItems]);

  // Load categories on mount
  useEffect(() => {
    if (!isOpen) return;
    let cancelled = false;
    const loadCategories = async () => {
      try {
        const categoriesData = await menuService.getMenuCategories();
        if (cancelled) return;

        // Helper to get category icon
        const getCategoryIcon = (name: string): string => {
          const iconMap: Record<string, string> = {
            'crepes': '🥞',
            'waffles': '🧇',
            'toasts': '🍞',
            'beverages': '🥤',
            'desserts': '🧁',
            'salads': '🥗',
            'my crepe': '🎨',
            'my waffle': '🎨',
            'my toast': '🎨'
          };
          return iconMap[name.toLowerCase()] || '🍽️';
        };

        // Default categories
        const defaultCategories = [
          { id: "featured", name: t('modals.menu.featured'), icon: "⭐" },
        ];

        // Combine default categories with database categories
        const categoryObjects = [
          ...defaultCategories,
          ...categoriesData.map((cat: any) => ({
            id: cat.id,
            name: cat.name || cat.name_en || 'Unknown',
            icon: getCategoryIcon(cat.name || cat.name_en || 'unknown')
          }))
        ];

        // Deduplicate categories by ID to prevent React key warnings
        const uniqueCategories = categoryObjects.reduce((acc, cat) => {
          if (!acc.find(c => c.id === cat.id)) {
            acc.push(cat);
          }
          return acc;
        }, [] as Array<{ id: string; name: string; icon: string }>);

        setCategories(uniqueCategories);
      } catch (error) {
        if (cancelled) return;
        console.error('Error loading categories in MenuModal:', error);
        // Fallback to default categories
        setCategories([
          { id: "featured", name: t('modals.menu.featured'), icon: "⭐" },
        ]);
      }
    };

    void loadCategories();
    return () => { cancelled = true; };
  }, [isOpen]);

  // Category labels are display/receipt metadata, not a prerequisite for a
  // product tap. Enrich only rows still in the current cart when the existing
  // category loader finishes; never recreate a removed or edited row.
  useEffect(() => {
    if (!isOpen || categoryNamesById.size === 0) return;
    setCartItems((current) => {
      let changed = false;
      const next = current.map((item) => {
        if (item.categoryName || item.category_name) return item;
        const categoryId = readCustomizationString(item.category_id, item.categoryId, item.category);
        const categoryName = categoryNamesById.get(categoryId);
        if (!categoryName) return item;
        changed = true;
        return { ...item, categoryName };
      });
      return changed ? next : current;
    });
  }, [isOpen, categoryNamesById]);

  useEffect(() => {
    if (!isOpen) {
      setMenuItemsForCategoryTabs([]);
      setIsMenuCatalogLoading(false);
      setMenuCatalogError(null);
      return;
    }

    let cancelled = false;

    const loadMenuItemsForCategoryTabs = async (showInitialLoading = false) => {
      if (showInitialLoading) {
        setIsMenuCatalogLoading(true);
      }
      setMenuCatalogError(null);

      try {
        const items = await menuService.getMenuItems();
        if (!cancelled) {
          setMenuItemsForCategoryTabs(items);
          if (menuService.getLoadingStatus().menuItems === 'error' && items.length === 0) {
            setMenuCatalogError(t('menu.grid.error'));
          }
        }
      } catch (error) {
        console.warn('[MenuModal] Unable to load menu item flavor availability for category tabs:', error);
        if (!cancelled) {
          if (showInitialLoading) {
            setMenuItemsForCategoryTabs([]);
          }
          setMenuCatalogError(t('menu.grid.error'));
        }
      } finally {
        if (!cancelled && showInitialLoading) {
          setIsMenuCatalogLoading(false);
        }
      }
    };

    void loadMenuItemsForCategoryTabs(true);

    const handleMenuCatalogRefresh = () => {
      menuService.clearCacheEntry('menu_items');
      void loadMenuItemsForCategoryTabs(false);
    };

    onEvent('menu:sync', handleMenuCatalogRefresh);
    window.addEventListener('menu-sync:refreshed', handleMenuCatalogRefresh);

    return () => {
      cancelled = true;
      offEvent('menu:sync', handleMenuCatalogRefresh);
      window.removeEventListener('menu-sync:refreshed', handleMenuCatalogRefresh);
    };
  }, [isOpen, t]);

  // Legacy combos are no longer exposed as an order-taking category. Keep
  // their loader dormant unless a future internal navigation path explicitly
  // selects the legacy category, avoiding an unnecessary request on every
  // order-taking open.
  useEffect(() => {
    const loadCombos = async () => {
      try {
        const combosData = await menuService.getMenuCombos();
        setCombos(combosData);
      } catch (error) {
        console.error('Error loading combos:', error);
        setCombos([]);
      }
    };

    if (isOpen && selectedCategory === 'combos') {
      loadCombos();
    }
  }, [isOpen, selectedCategory]);

  // Handle combo selection
  const handleComboSelect = (combo: MenuCombo) => {
    if (combo.combo_type === 'choice') {
      // Open choice modal for selection
      setSelectedCombo(combo);
    } else if (combo.combo_type === 'bogo') {
      // BOGO - show info toast
      toast.success(
        t('menu.combos.bogo.infoToast', 'BOGO offer will be applied when qualifying items are in cart'),
        { duration: 3000 }
      );
    } else {
      // Fixed combo - add directly to cart
      handleAddFixedComboToCart(combo);
    }
  };

  // Add a fixed combo to cart
  const handleAddFixedComboToCart = (combo: MenuCombo) => {
    const comboPrice = getComboPrice(combo, orderType);
    const comboName = combo.name_en; // Will be localized in cart display

    const cartItem = {
      id: `combo-${Date.now()}-${Math.random().toString(36).slice(2, 11)}`,
      menuItemId: combo.id,
      name: comboName,
      price: comboPrice,
      quantity: 1,
      customizations: [],
      notes: '',
      totalPrice: comboPrice,
      basePrice: comboPrice,
      unitPrice: comboPrice,
      originalUnitPrice: comboPrice,
      isPriceOverridden: false,
      is_combo: true,
      combo_id: combo.id,
      combo_type: combo.combo_type,
      combo_items: combo.items?.map((item) => ({
        subcategory_id: item.subcategory_id || '',
        name: item.subcategory?.name || item.subcategory?.name_en || '',
        name_en: item.subcategory?.name_en,
        name_el: item.subcategory?.name_el,
        quantity: item.quantity,
        unit_price: item.subcategory?.base_price || 0,
      })) || [],
    };

    setCartItems((prev) => [...prev, cartItem]);
    toast.success(t('menu.combos.addedToCart', 'Combo added to cart'));
  };

  // Handle choice combo confirmation
  const handleComboChoiceConfirm = (combo: MenuCombo, chosenItems: ChosenComboItem[]) => {
    const comboPrice = getComboPrice(combo, orderType);
    const comboName = combo.name_en;

    const cartItem = {
      id: `combo-${Date.now()}-${Math.random().toString(36).slice(2, 11)}`,
      menuItemId: combo.id,
      name: comboName,
      price: comboPrice,
      quantity: 1,
      customizations: [],
      notes: '',
      totalPrice: comboPrice,
      basePrice: comboPrice,
      unitPrice: comboPrice,
      originalUnitPrice: comboPrice,
      isPriceOverridden: false,
      is_combo: true,
      combo_id: combo.id,
      combo_type: combo.combo_type,
      combo_items: chosenItems.map((item) => ({
        subcategory_id: item.subcategory_id,
        name: item.name,
        name_en: item.name_en,
        name_el: item.name_el,
        quantity: item.quantity,
        unit_price: item.unit_price,
      })),
    };

    setCartItems((prev) => [...prev, cartItem]);
    setSelectedCombo(null);
    toast.success(t('menu.combos.addedToCart', 'Combo added to cart'));
  };

  // Coupon handlers
  const handleApplyCoupon = async (code: string) => {
    setIsValidatingCoupon(true);
    setCouponError(null);
    try {
      const orderTotal = cartItems.reduce((sum, item) => sum + (item.totalPrice || 0), 0);
      const branchId = staff?.branchId || getCachedTerminalCredentials().branchId || undefined;
      const result = isBrowser()
        ? await posApiPost<{
            valid: boolean;
            coupon?: AppliedCoupon;
            error?: string;
          }>('pos/coupons/validate', { code, order_total: orderTotal })
        : await bridge.branchData.validateCoupon({
            code,
            order_total: orderTotal,
            ...(branchId ? { branch_id: branchId } : {}),
          });

      const couponPayload = (result.data ?? null) as {
        valid: boolean;
        coupon?: AppliedCoupon;
        error?: string;
      } | null;

      if (!result.success) {
        // Transport/system failure (coupon validation reasons come back as
        // success:true with valid:false). Keep the generic localized message and
        // log the raw server detail for diagnostics instead of leaking English.
        if (result.error) {
          console.warn('Coupon validation request failed:', result.error);
        }
        setCouponError(t('menu.cart.couponError', 'Failed to validate coupon'));
        return;
      }

      if (couponPayload?.valid && couponPayload?.coupon) {
        setAppliedCoupon(couponPayload.coupon);
        setCouponError(null);
        toast.success(t('menu.cart.couponApplied', 'Coupon applied!'));
      } else {
        // Localize the validation reason at the source: map the server's machine
        // code (browser) or English sentence (desktop bridge) to a locale key so
        // Greek UI shows Greek instead of "Coupon not found" / "COUPON_NOT_FOUND".
        const reasonKey = resolveCouponErrorKey(couponPayload?.error);
        setCouponError(t(reasonKey, COUPON_ERROR_FALLBACKS[reasonKey]));
      }
    } catch (error) {
      console.error('Error validating coupon:', error);
      setCouponError(t('menu.cart.couponError', 'Failed to validate coupon'));
    } finally {
      setIsValidatingCoupon(false);
    }
  };

  const handleRemoveCoupon = () => {
    setAppliedCoupon(null);
    setCouponError(null);
  };

  const handleOpenLoyaltyRedeem = () => {
    if (!hasLoyaltyModule) {
      toast.error(t('loyalty.moduleUnavailable', 'Loyalty module is not enabled for this terminal'));
      return;
    }
    if (!loyaltyRedeemAvailable) {
      if (loyaltyRedeemDisabledReason) {
        toast.error(loyaltyRedeemDisabledReason);
      }
      return;
    }
    setIsLoyaltyRedeemModalOpen(true);
  };

  const handleApplyLoyaltyRedemption = (discountValue: number, pointsRedeemed: number) => {
    if (!hasLoyaltyModule) {
      toast.error(t('loyalty.moduleUnavailable', 'Loyalty module is not enabled for this terminal'));
      return;
    }
    if (!loyaltyCustomerId) {
      toast.error(t('loyalty.noCustomerSelected', 'Select a saved customer to redeem points'));
      return;
    }

    const normalizedPoints = Math.max(0, Math.trunc(pointsRedeemed));
    if (normalizedPoints < loyaltyMinRedemptionPoints || normalizedPoints > maxLoyaltyRedeemablePoints) {
      toast.error(loyaltyRedeemDisabledReason || t('loyalty.insufficientPoints', { min: loyaltyMinRedemptionPoints }));
      return;
    }

    const normalizedDiscount = Math.min(
      Number(discountValue.toFixed(2)),
      subtotalBeforeLoyaltyDiscount,
    );

    setAppliedLoyaltyRedemption({
      customerId: loyaltyCustomerId,
      customerName: loyaltyCustomer?.customer_name || selectedCustomerName,
      pointsRedeemed: normalizedPoints,
      discountAmount: normalizedDiscount,
      pointsBalance: loyaltyPointsBalance,
      tier: loyaltyCustomer?.tier ?? null,
    });
    toast.success(t('loyalty.redeemPrepared', {
      points: normalizedPoints,
      discount: formatCurrency(normalizedDiscount),
      defaultValue: '{{points}} points ready for {{discount}} discount',
    }));
  };

  // Ω11 (22/10/2026): points secured live on the server go back through the
  // server (queued when offline); the local balance returns at once.
  const releaseLoyaltyRedemption = async (): Promise<boolean> => {
    if (draftPersistence.isPending()) return false;
    setIsLocalProcessing(true);
    try {
      const released = await bridge.loyalty.releaseRedemption({ orderId: draftPersistence.identity() });
      if (released?.success !== true) throw new Error('LOYALTY_RELEASE_NOT_CONFIRMED');
      setAppliedLoyaltyRedemption(null);
      return true;
    } catch {
      toast.error(t('loyalty.redeem.releaseFailed'));
      return false;
    } finally {
      setIsLocalProcessing(false);
    }
  };

  const handleRemoveLoyaltyRedemption = async () => {
    await releaseLoyaltyRedemption();
  };

  const buildMenuOfferCartItems = useCallback((items: MenuModalCartItem[]): OfferEvaluationCartItem[] => {
    return items.flatMap((item) => {
      if (
        item.is_offer_reward === true ||
        (item as any).is_manual === true ||
        (item as any).is_combo === true
      ) {
        return [];
      }

      const menuItemId = (item as any).menuItemId || (item as any).menu_item_id || (item as any).id;
      if (typeof menuItemId !== 'string' || !menuItemId.trim()) {
        return [];
      }

      const categoryId =
        (item as any).category_id ||
        (item as any).categoryId ||
        (item as any).category?.id ||
        null;
      const unitPrice = item.unitPrice ?? item.price ?? 0;

      return [{
        item_id: menuItemId,
        quantity: Math.max(1, item.quantity || 1),
        unit_price: Math.max(0, unitPrice),
        category_id: typeof categoryId === 'string' && categoryId.trim() ? categoryId : null,
      }];
    });
  }, []);

  const createMenuRewardLine = useCallback((
    action: CatalogOfferEvaluationResult['reward_actions'][number],
    signature: string,
  ): MenuModalCartItem & OfferRewardLineMetadata => {
    const rewardQuantity = Math.max(1, action.quantity || 1);

    return {
      id: `offer-reward-${signature}`,
      menuItemId: action.item_id,
      name: action.item_name_en || action.item_name || 'Reward item',
      price: 0,
      quantity: rewardQuantity,
      customizations: [],
      notes: '',
      totalPrice: 0,
      basePrice: action.unit_price,
      unitPrice: 0,
      originalUnitPrice: action.unit_price,
      isPriceOverridden: false,
      categoryName: undefined,
      is_offer_reward: true,
      auto_added_by_offer: true,
      offer_id: action.offer_id,
      offer_name: action.offer_name,
      reward_item_id: action.item_id,
      reward_item_category_id: action.category_id ?? null,
      reward_source_item_id: action.source_item_id ?? null,
      reward_source_category_id: action.source_category_id ?? null,
      reward_signature: signature,
    };
  }, []);

  const paidCartItems = React.useMemo(
    () => cartItems.filter((item) => !isOfferRewardLine(item)) as MenuModalCartItem[],
    [cartItems],
  );
  const menuOfferValidationItems = React.useMemo(
    () => buildMenuOfferCartItems(paidCartItems),
    [buildMenuOfferCartItems, paidCartItems],
  );
  const menuOfferValidationSignature = React.useMemo(
    () => JSON.stringify(menuOfferValidationItems),
    [menuOfferValidationItems],
  );

  useEffect(() => {
    if (!isOpen) {
      return;
    }

    const requestId = offerValidationRequestIdRef.current + 1;
    offerValidationRequestIdRef.current = requestId;

    if (menuOfferValidationItems.length === 0) {
      setOfferEvaluation(null);
      if (cartItems.some((item) => isOfferRewardLine(item))) {
        setCartItems(paidCartItems);
      }
      return;
    }

    let cancelled = false;

    const syncOffers = async () => {
      try {
        const evaluation = await validateCatalogOffers({
          catalogType: 'menu',
          cartItems: menuOfferValidationItems,
          isCancelled: () => cancelled || offerValidationRequestIdRef.current !== requestId,
        });

        if (cancelled || offerValidationRequestIdRef.current !== requestId) {
          return;
        }

        const rewardLines = mapRewardActionsWithSignatures(evaluation?.reward_actions ?? []).map(
          ({ action, signature }) => createMenuRewardLine(action, signature),
        );

        setOfferEvaluation(evaluation);
        setCartItems((prev) => {
          const currentPaidItems = prev.filter((item) => !isOfferRewardLine(item));
          return [...currentPaidItems, ...rewardLines];
        });
      } catch (error) {
        if (cancelled || offerValidationRequestIdRef.current !== requestId) {
          return;
        }
        console.error('[MenuModal] Failed to validate catalog offers:', error);
        setOfferEvaluation(null);
        setCartItems((prev) => prev.filter((item) => !isOfferRewardLine(item)));
      }
    };

    void syncOffers();

    return () => {
      cancelled = true;
    };
  }, [createMenuRewardLine, isOpen, menuOfferValidationSignature]);

  // Add manual item to cart (or toggle ghost mode via secret code)
  const handleAddManualItem = (price: number, name?: string) => {
    // Secret code: name "x" + price 1 toggles ghost mode
    if (ghostModeFeatureEnabled && name?.trim().toLowerCase() === 'x' && price === 1) {
      const newState = !ghostModeArmed;
      setGhostModeArmed(newState);
      setGhostModeArmedAt(newState ? new Date().toISOString() : null);
      toast.success(
        newState
          ? (t('menu.cart.ghostModeActivated', 'Ghost mode activated'))
          : (t('menu.cart.ghostModeDeactivated', 'Ghost mode deactivated')),
      );
      return; // Do NOT add item to cart
    }

    const cartItem = {
      id: `manual-${Date.now()}-${Math.random().toString(36).slice(2, 11)}`,
      menuItemId: 'manual',
      name: name || t('menu.cart.manualItem', 'Manual Item'),
      price,
      quantity: 1,
      customizations: [],
      notes: '',
      totalPrice: price,
      basePrice: price,
      unitPrice: price,
      originalUnitPrice: price,
      isPriceOverridden: false,
      is_manual: true,
    };
    setCartItems((prev) => [...prev, cartItem]);
    toast.success(t('menu.cart.manualItemAdded', 'Manual item added'));
  };

  // Order-level manual discount, in integer cents and on the same rule as the server and
  // the Android POS (`shared/types/money-fixtures.json`).
  const calculateManualDiscount = useCallback((subtotal: number) => {
    const discountAmount = fromCents(
      discountCents(
        manualDiscountMode === 'percentage' ? 'percentage' : 'fixed',
        manualDiscountValue,
        toCents(subtotal),
      ),
    );
    return {
      discountAmount,
      discountPercentage: manualDiscountMode === 'percentage'
        ? Math.max(0, Math.min(manualDiscountValue, 100))
        : 0,
    };
  }, [manualDiscountMode, manualDiscountValue]);

  // Coupon discount, in integer cents and on the same rule as the server
  // (`shared/types/money-fixtures.json`). The float version computed
  // `afterManualDiscount * (value / 100)` with no rounding at all: a 10% coupon on EUR 10.05
  // gave 1.0050000000000001 here and 1.01 on the server, and the two disagreed by a cent on
  // the receipt.
  const calculateCouponDiscount = (): number => {
    if (admittedCheckoutRef.current) return admittedCheckoutRef.current.submission.coupon_discount_amount ?? 0;
    if (!appliedCoupon || couponEligibilityError(appliedCoupon, cartItems.reduce((sum, item) => sum + (item.totalPrice || 0), 0))) return 0;
    const subtotal = Math.max(
      cartItems.reduce((sum, item) => sum + (item.totalPrice || 0), 0) - (offerEvaluation?.discount_total ?? 0),
      0,
    );
    const { discountAmount: manualDiscountAmount } = calculateManualDiscount(subtotal);
    const afterManualDiscountCents = Math.max(0, toCents(subtotal) - toCents(manualDiscountAmount));
    return fromCents(
      discountCents(
        appliedCoupon.discount_type,
        appliedCoupon.discount_value,
        afterManualDiscountCents,
      ),
    );
  };

  const selectedAddressCoordinates =
    resolvedSelectedAddressCoordinates ?? getSelectedAddressCoordinates();
  const selectedAddressValidationTarget = selectedAddressCoordinates ?? getSelectedAddressValidationTarget();
  const hasResolvedDeliveryValidation = Boolean(effectiveDeliveryZoneInfo);
  const resolvedDeliveryFee =
    orderType !== 'delivery'
      ? 0
      : hasDeliveryPro
        ? resolveDeliveryFee(effectiveDeliveryZoneInfo)
        : Math.max(0, manualDeliveryFee);
  const deliveryFeeStatus: DeliveryFeeStatus =
      orderType !== 'delivery'
        ? 'resolved'
        : !hasDeliveryPro
          ? 'resolved'
          : offlineZoneChoice.active
            ? (offlineZoneChoice.zoneInfo ? 'resolved' : 'requires_zone_choice')
          : !selectedAddressValidationTarget
            ? 'requires_selection'
            : (isResolvingSelectedAddressCoordinates && !isProvidedZoneInfoUsable)
              ? 'loading'
              : hasResolvedDeliveryValidation
                ? getDeliveryFeeStatus(orderType, effectiveDeliveryZoneInfo, false)
                : isValidatingDeliveryFee
                  ? 'loading'
                  : 'requires_selection';
  const cartSubtotal = cartItems.reduce((sum, item) => sum + (item.totalPrice || 0), 0);
  const checkAppliedCoupon = () => {
    if (admittedCheckoutRef.current || draftPersistence.isPending() || !appliedCoupon) return true;
    const reasonKey = couponEligibilityError(appliedCoupon, cartSubtotal);
    if (!reasonKey) return true;
    setAppliedCoupon(null);
    const message = t(reasonKey, COUPON_ERROR_FALLBACKS[reasonKey]);
    setCouponError(message);
    toast.error(message);
    return false;
  };

  useEffect(() => {
    checkAppliedCoupon();
  }, [appliedCoupon, cartSubtotal, t]);

  const offerDiscountAmount = offerEvaluation?.discount_total ?? 0;
  const matchedOfferNames: string[] = Array.from(
    new Set(
      (offerEvaluation?.matched_offers ?? [])
        .map((offer: MatchedCatalogOffer) => offer.offer_name)
        .filter((offerName): offerName is string => typeof offerName === 'string' && offerName.trim().length > 0),
    ),
  );
  const subtotalAfterOfferDiscounts = Math.max(cartSubtotal - offerDiscountAmount, 0);
  const {
    discountAmount: currentManualDiscountAmount,
    discountPercentage: currentDiscountPercentage,
  } = calculateManualDiscount(subtotalAfterOfferDiscounts);
  const currentCouponDiscountAmount = calculateCouponDiscount();
  const subtotalBeforeLoyaltyDiscount = Math.max(
    cartSubtotal - offerDiscountAmount - currentManualDiscountAmount - currentCouponDiscountAmount,
    0,
  );
  const loyaltyRedemptionRate = Math.max(0, Number(loyaltySettings?.redemption_rate ?? 0.01) || 0.01);
  const loyaltyMinRedemptionPoints = Math.max(
    1,
    Number(loyaltySettings?.min_redemption_points ?? 100) || 100,
  );
  const loyaltyPointsBalance = Math.max(0, Number(loyaltyCustomer?.points_balance ?? 0) || 0);
  const maxLoyaltyRedeemablePoints = loyaltyRedemptionRate > 0
    ? Math.max(0, Math.min(
        loyaltyPointsBalance,
        Math.floor((subtotalBeforeLoyaltyDiscount + 0.000001) / loyaltyRedemptionRate),
      ))
    : 0;
  const maxLoyaltyRedeemableAmount = Number((maxLoyaltyRedeemablePoints * loyaltyRedemptionRate).toFixed(2));
  const effectiveLoyaltyRedemption = hasLoyaltyModule ? appliedLoyaltyRedemption : null;
  const currentLoyaltyDiscountAmount = effectiveLoyaltyRedemption
    ? Math.min(effectiveLoyaltyRedemption.discountAmount, subtotalBeforeLoyaltyDiscount)
    : 0;
  const totalDiscountAmount =
    offerDiscountAmount +
    currentManualDiscountAmount +
    currentCouponDiscountAmount +
    currentLoyaltyDiscountAmount;
  const discountedSubtotal = Math.max(cartSubtotal - totalDiscountAmount, 0);
  const finalOrderTotal = discountedSubtotal + resolvedDeliveryFee;

  const loyaltyRedeemDisabledReason = (() => {
    if (!hasLoyaltyModule) {
      return t('loyalty.moduleUnavailable', 'Loyalty module is not enabled for this terminal');
    }
    if (!loyaltyCustomerId) {
      return t('loyalty.noCustomerSelected', 'Select a saved customer to redeem points');
    }
    if (!loyaltySettings) {
      return t('loyalty.settingsUnavailable', 'Loyalty settings are not available on this terminal');
    }
    if (!loyaltySettings.is_active) {
      return t('loyalty.programInactive', 'Loyalty Program Inactive');
    }
    if (!loyaltyCustomer) {
      return t('loyalty.noAccountForCustomer', 'This customer has no loyalty account');
    }
    if (maxLoyaltyRedeemablePoints < loyaltyMinRedemptionPoints) {
      return t('loyalty.notEnoughRedeemablePoints', {
        min: loyaltyMinRedemptionPoints,
        defaultValue: 'Minimum {{min}} points required',
      });
    }
    return null;
  })();
  const loyaltyRedeemAvailable =
    !isLoadingLoyalty &&
    !loyaltyRedeemDisabledReason &&
    maxLoyaltyRedeemablePoints >= loyaltyMinRedemptionPoints;

  useEffect(() => {
    if (!appliedLoyaltyRedemption) return;
    const stillValid =
      hasLoyaltyModule &&
      appliedLoyaltyRedemption.customerId === loyaltyCustomerId &&
      loyaltySettings?.is_active === true &&
      appliedLoyaltyRedemption.pointsRedeemed <= maxLoyaltyRedeemablePoints;

    if (!stillValid) {
      setAppliedLoyaltyRedemption(null);
    }
  }, [
    appliedLoyaltyRedemption,
    hasLoyaltyModule,
    loyaltyCustomerId,
    loyaltySettings?.is_active,
    maxLoyaltyRedeemablePoints,
  ]);

  const handleAddToCart = (item: any, quantity: number, customizations: any[], notes: string) => {
    const itemCategoryId = readCustomizationString(
      item.category_id, item.categoryId, item.category?.id, item.category,
      editingCartItem?.category_id,
    ) || (selectedCategory !== 'all' && selectedCategory !== 'featured' ? selectedCategory : '');
    const categoryName = categoryNamesById.get(itemCategoryId) || readCustomizationString(
      item.categoryName, item.category_name, item.category?.name, editingCartItem?.categoryName,
    ) || null;

    // Ensure item has required properties
    // Use order-type-specific price: three-tier pricing (pickup, delivery, dine-in)
    const getItemPrice = () => {
      if (orderType === 'pickup') return item.pickup_price ?? item.price ?? 0;
      if (orderType === 'delivery') return item.delivery_price ?? item.price ?? 0;
      if (orderType === 'dine-in') return item.dine_in_price ?? item.pickup_price ?? item.price ?? 0;
      return item.price ?? 0;
    };
    const basePrice = getItemPrice();
    const itemQuantity = quantity || 1;

    // Calculate customization price per item
    // customizations is an array of SelectedIngredient objects: { ingredient: Ingredient, quantity: number }
    // Only count ingredients that are NOT marked as "without"
    const customizationPrice = customizations.reduce((sum, c) => {
      // Skip "without" items - they don't add to price
      if (c.isWithout) return sum;

      // Get the ingredient price based on order type (three-tier pricing)
      const getIngredientPrice = () => {
        if (orderType === 'pickup') return c.ingredient?.pickup_price ?? c.ingredient?.price ?? 0;
        if (orderType === 'delivery') return c.ingredient?.delivery_price ?? c.ingredient?.price ?? 0;
        if (orderType === 'dine-in') return c.ingredient?.dine_in_price ?? c.ingredient?.pickup_price ?? c.ingredient?.price ?? 0;
        return c.ingredient?.price ?? 0;
      };
      const ingredientPrice = getIngredientPrice();

      return sum + (ingredientPrice * c.quantity);
    }, 0);
    const pricePerItem = basePrice + customizationPrice;

    // Generate truly unique ID using timestamp, random number, and counter
    const uniqueId = `${Date.now()}-${Math.random().toString(36).slice(2, 11)}-${Math.random().toString(36).slice(2, 11)}`;

    // totalPrice should be the TOTAL price for this cart item (including quantity)
    const totalPriceWithQuantity = pricePerItem * itemQuantity;

    const cartItem = {
      // Spread item properties first (but we'll override id)
      ...item,
      // Then override with cart-specific properties
      id: uniqueId, // Truly unique ID for cart item (overrides item.id)
      order_item_id:
        editingCartItem?.order_item_id ??
        editingCartItem?.orderItemId ??
        editingCartItem?.source_order_item_id ??
        editingCartItem?.sourceOrderItemId,
      orderItemId:
        editingCartItem?.orderItemId ??
        editingCartItem?.order_item_id ??
        editingCartItem?.sourceOrderItemId ??
        editingCartItem?.source_order_item_id,
      source_order_item_id:
        editingCartItem?.source_order_item_id ??
        editingCartItem?.order_item_id ??
        editingCartItem?.orderItemId,
      sourceOrderItemId:
        editingCartItem?.sourceOrderItemId ??
        editingCartItem?.orderItemId ??
        editingCartItem?.order_item_id,
      menuItemId: item.id, // Store original menu item ID for editing
      category_id: itemCategoryId || undefined,
      name: item.name || 'Unknown Item',
      price: pricePerItem, // Price per unit (base + customizations) - used for display
      quantity: itemQuantity,
      customizations,
      notes,
      totalPrice: totalPriceWithQuantity, // TOTAL price = (base + customizations) * quantity
      basePrice: basePrice, // Store base price separately (without customizations)
      unitPrice: pricePerItem, // Store unit price (base + customizations, without quantity)
      originalUnitPrice: pricePerItem,
      isPriceOverridden: false,
      flavorType: item.flavor_type || null, // Store flavor type (savory/sweet) for display
      categoryName: categoryName, // Store main category name (e.g., "Crepes", "Waffles")
    };

    // If we're editing an existing cart item, remove the old one first
    if (editingCartItem) {
      setCartItems(prev => [...prev.filter(ci => ci.id !== editingCartItem.id), cartItem]);
      setEditingCartItem(null);
    } else {
      setCartItems(prev => [...prev, cartItem]);
    }
  };

  // Quick add handler for non-customizable items (skips modal, adds directly to cart)
  const handleQuickAdd = (item: any, quantity: number) => {
    handleAddToCart(item, quantity, [], '');
    setMenuSearchQuery('');
    setTimeout(() => menuSearchRef.current?.focus(), 50);
  };

  const ensureDeliveryValidationForCheckout = useCallback(async () => {
    if (orderType !== 'delivery') {
      return effectiveDeliveryZoneInfo;
    }

    if (!hasDeliveryPro) {
      return null;
    }

    // Offline, an address that cannot be located: the cashier's zone is the
    // answer (null while none is chosen). Nothing to check again.
    if (offlineZoneChoice.active) {
      return offlineZoneChoice.zoneInfo;
    }

    // A known fee, or a zone that was not checked (non-blocking, with the
    // notice): nothing to re-check at checkout.
    if (canCheckoutWithDeliveryFeeStatus(deliveryFeeStatus)) {
      return effectiveDeliveryZoneInfo;
    }

    if (!selectedAddressValidationTarget) {
      return null;
    }

    try {
      const result = await validateDeliveryAddress(selectedAddressValidationTarget, discountedSubtotal);
      setLocalDeliveryZoneInfo(result);
      return result;
    } catch (error) {
      console.error('[MenuModal] Failed to refresh delivery validation before checkout:', error);
      return null;
    }
  }, [
    deliveryFeeStatus,
    discountedSubtotal,
    effectiveDeliveryZoneInfo,
    hasDeliveryPro,
    offlineZoneChoice.active,
    offlineZoneChoice.zoneInfo,
    orderType,
    selectedAddressValidationTarget,
    selectedAddressCoordinates,
    validateDeliveryAddress,
  ]);

  const draftSnapshot = {
    cartItems,
    context: { ...draftContext, orderType, selectedCustomer, selectedAddress, roomChargeContext,
      salonMode, editMode, editOrderId, editSupabaseId, editSourceOrderType, editHeaders,
      editExpectedVersion: editExpectedVersionRef.current, editOriginalOrder: editOriginalOrderRef.current,
      supersedesEditEvent: supersedesEditEventRef.current },
    state: { manualDiscountMode, manualDiscountValue, manualDeliveryFee, pickupCustomerDraft, pickupCustomerEdited: pickupCustomerEditedRef.current,
      appliedCoupon, appliedLoyaltyRedemption },
  };
  const draftSnapshotSignature = JSON.stringify(draftSnapshot);

  const appliedSupportRefresh = useRef<string | null>(null);
  const supportAutosaveBaseline = useRef<{ requestId: string; signature: string } | null>(null);
  const skipClosedEditRestoreSave = useRef(false);
  useEffect(() => {
    if (!isOpen || draftPersistence.status !== 'invalidated') return;
    toast.error(t('modals.menu.draftTargetCancelled'));
    onClose();
  }, [isOpen, draftPersistence.status, onClose, t]);

  useEffect(() => {
    if (draftPersistence.status !== 'loaded') return;
    const saved = draftPersistence.restored;
    const refreshId = draftPersistence.supportRefresh?.requestId;
    const supportReload = Boolean(refreshId && refreshId !== appliedSupportRefresh.current);
    if (supportReload && !saved) {
      setCartItems([]);
      setCheckoutPhase('editing');
      setManualDiscountMode('percentage');
      setManualDiscountValue(0);
      setManualDeliveryFee(0);
      pickupCustomerEditedRef.current = false;
      setPickupCustomerDraft({ name: '', phone: '', notes: '' });
      setAppliedCoupon(null);
      setAppliedLoyaltyRedemption(null);
      restoredDraftRef.current = null;
      contextRestoreRequestedRef.current = null;
      editExpectedVersionRef.current = undefined;
      editOriginalOrderRef.current = null;
      supersedesEditEventRef.current = undefined;
      appliedSupportRefresh.current = refreshId!;
      draftPersistence.markHydrated();
      return;
    }
    const restorationId = saved ? `${saved.draftId}:${saved.checkoutRequestId}` : null;
    if (!supportReload && !draftPersistence.restoringClosedEdit && saved && saved.context.editMode === true && (!editMode || editOrderId !== saved.context.editOrderId)) {
      if (contextRestoreRequestedRef.current !== restorationId) {
        contextRestoreRequestedRef.current = restorationId;
        setCartItems([]);
        void draftPersistence.setAsideEdit().then(() => draftPersistence.markHydrated()).catch(() => {
          toast.error(t('modals.menu.draftDiscardFailed'));
        });
      }
      return;
    }
    if (saved && (supportReload || draftPersistence.restoringClosedEdit || restoredDraftRef.current !== restorationId)) {
      // Restore controlled parent context in a separate commit. Its type/customer
      // effects must finish before applying the retained cart and form state.
      const requestedContext = supportReload ? refreshId! :
        draftPersistence.restoringClosedEdit ? `closed-edit:${restorationId}` : restorationId;
      const differentEditor = Boolean(saved.context.editMode) !== editMode ||
        (saved.context.editMode && saved.context.editOrderId !== editOrderId);
      if (draftPersistence.restoringClosedEdit && differentEditor && !onDraftRestore) {
        onClose();
        return;
      }
      if (onDraftRestore && contextRestoreRequestedRef.current !== requestedContext) {
        contextRestoreRequestedRef.current = requestedContext;
        onDraftRestore({ ...saved.context, checkoutRequestId: saved.checkoutRequestId, checkoutPhase: saved.phase });
        setContextRestoreTick(tick => tick + 1);
        return;
      }
      if ((saved.context.editMode && saved.context.editOrderId !== editOrderId) ||
        Boolean(saved.context.editMode) !== editMode || saved.context.orderType !== orderType) {
        // A controlled parent may apply the restored type/order in a later
        // render. No write was attempted: retain the loading gate until those
        // props agree instead of presenting a false storage-failure banner.
        if (!onDraftRestore) draftPersistence.failedSave();
        return;
      }
      restoredDraftRef.current = restorationId;
      setCartItems(saved.cartItems);
      setManualDiscountMode(saved.state.manualDiscountMode || 'percentage');
      setManualDiscountValue(Number(saved.state.manualDiscountValue || 0));
      manualDeliveryFeeEditedRef.current = true;
      setManualDeliveryFee(Number(saved.state.manualDeliveryFee || 0));
      pickupFormSessionRef.current = pickupFormSession;
      pickupCustomerEditedRef.current = saved.state.pickupCustomerEdited === true;
      if (saved.state.pickupCustomerDraft) setPickupCustomerDraft(saved.state.pickupCustomerDraft);
      setAppliedCoupon(saved.state.appliedCoupon || null);
      setAppliedLoyaltyRedemption(saved.state.appliedLoyaltyRedemption || null);
      editExpectedVersionRef.current = saved.context.editExpectedVersion;
      editOriginalOrderRef.current = saved.context.editOriginalOrder ?? null;
      supersedesEditEventRef.current = typeof saved.context.supersedesEditEvent === 'string' && saved.context.supersedesEditEvent
        ? saved.context.supersedesEditEvent : undefined;
      repricedForOrderTypeRef.current = saved.context.orderType;
      editSourceOrderTypeRef.current = saved.context.editSourceOrderType || saved.context.orderType;
      if (saved.context.editMode) {
        hasLoadedItemsRef.current = true;
        lastEditOrderIdRef.current = saved.context.editOrderId;
      }
    }
    if (supportReload) appliedSupportRefresh.current = refreshId!;
    if (draftPersistence.restoringClosedEdit) skipClosedEditRestoreSave.current = true;
    draftPersistence.markHydrated();
  }, [draftPersistence.status, draftPersistence.restored, draftPersistence.supportRefresh, draftPersistence.restoringClosedEdit, editMode, editOrderId, onDraftRestore, contextRestoreTick, orderType, onClose]);

  useEffect(() => {
    if (isOpen && editMode && draftPersistence.status === 'ready' &&
      draftPersistence.supportRefresh && !draftPersistence.restored) onClose();
  }, [isOpen, editMode, draftPersistence.status, draftPersistence.supportRefresh, draftPersistence.restored, onClose]);

  useEffect(() => {
    if (!isOpen || draftPersistence.status !== 'ready') return;
    if (skipClosedEditRestoreSave.current) {
      skipClosedEditRestoreSave.current = false;
      return;
    }
    if (draftPersistence.isPending() || (editMode && !hasLoadedItemsRef.current)) return;
    const refreshId = draftPersistence.supportRefresh?.requestId;
    if (refreshId && supportAutosaveBaseline.current?.requestId !== refreshId) {
      supportAutosaveBaseline.current = { requestId: refreshId, signature: draftSnapshotSignature };
    }
    if (refreshId && supportAutosaveBaseline.current?.signature === draftSnapshotSignature) return;
    void draftPersistence.persist(draftSnapshot).catch(draftPersistence.failedSave);
  }, [isOpen, draftPersistence.status, draftPersistence.supportRefresh, draftSnapshotSignature]);

  const draftPendingNow = draftPersistence.isPending();
  useEffect(() => {
    if (!draftPendingNow) { setCardRecovery(null); setParkOffered(false); }
  }, [draftPendingNow]);

  const recoverSavedCheckout = async (decision?: 'paid' | 'card_charged') => {
    if (draftRecoveryInFlight.current || isLocalProcessing) return;
    draftRecoveryInFlight.current = true;
    setDraftRecoveryBusy(true);
    setCardRecovery(null);
    try {
      // A freeze that never confirmed came before any collection: back to the
      // editable cart when native proves it never committed.
      if (draftPersistence.hasUncommittedFreeze() && await returnFailedFreezeToCart()) return;
      let proof = await draftPersistence.inspect();
      let original = draftPersistence.restored?.submission;
      const editJournal = (proof as { recovery?: { state?: string; request?: MenuOrderEditData['settlementRequest'] } }).recovery;
      // An approved refund's native journal may have reached disk before the
      // draft freeze replied. Resume the exact request owned by that journal.
      const preparedRefund = editJournal?.request;
      if (!original && editMode && preparedRefund?.action?.type === 'refund' &&
        preparedRefund.orderId === editOrderId && preparedRefund.client_event_id === draftPersistence.identity()) {
        original = { ...preparedRefund, action: 'edit_settlement',
          settlementRequest: preparedRefund, settlementAction: preparedRefund.action };
      }
      if (editMode && original?.action === 'edit_settlement' && editJournal?.state === 'reconciled') {
        // The close committed, but this renderer still has the frozen draft.
        await finishHeldEdit(async () => ({ success: true, state: 'reconciled' }), true);
        return;
      }
      if (['declined', 'not_sent', 'not_charged'].includes(proof.outcome) && original?.paymentData?.method === 'card') {
        // The command rechecks the stored refusal and draft CAS atomically.
        // Rehydration propagates the renewed identity to the parent before Pay.
        const previousCheckoutRequestId = draftPersistence.identity();
        const resumed = await draftPersistence.resumeDeclined();
        onDraftRestore?.({ ...resumed.context, checkoutRequestId: resumed.checkoutRequestId, checkoutPhase: resumed.phase },
          { previousCheckoutRequestId });
        setShowPaymentModal(false);
        setCheckoutPhase('editing');
        // Ω11 (22/10/2026): the points were debited live under the declined
        // identity and Pay secures them again under the renewed one, so the
        // old debit is released. Unconfirmed, the points come off this cart
        // rather than being spent twice.
        if (resumed.state?.appliedLoyaltyRedemption) {
          const released = await bridge.loyalty.releaseRedemption({ orderId: previousCheckoutRequestId }).catch(() => null);
          if (released?.success !== true) {
            setAppliedLoyaltyRedemption(null);
            toast.error(t('loyalty.redeem.releaseFailed'));
          }
        }
        const message = proof.outcome === 'declined' ? 'draftDeclinedResumed' : proof.outcome === 'not_sent' ? 'draftNotSentResumed' : 'draftNotChargedResumed';
        toast.success(t(`modals.menu.${message}`));
        return;
      }
      if (proof.outcome === 'held') {
        for (const payment of proof.payments || []) {
          if (!payment.idempotencyKey || payment.canSaveAgain !== true) continue;
          await bridge.payments.saveUnsavedPayments({ idempotencyKey: payment.idempotencyKey });
        }
        proof = await draftPersistence.inspect();
      }
      if (proof.outcome !== 'saved' && original && ['edit', 'edit_settlement'].includes(original.action) && onEditComplete) {
        const nativeItemState = (proof as { recovery?: { recoveryState?: string } }).recovery?.recoveryState;
        if (original.action === 'edit' && nativeItemState === 'processing') throw new Error('RECOVERY_ORIGINAL_PROCESSING');
        const recoverySnapshot = await bridge.recovery.createPreActionSnapshot();
        if (!recoverySnapshot?.id) throw new Error('Recovery snapshot was not confirmed');
        if (original.action === 'edit' && typeof nativeItemState === 'string') {
          if (!original.client_event_id || original.client_event_id !== draftPersistence.restored?.checkoutRequestId ||
            !Number.isInteger(original.expected_version) || original.expected_version < 1) {
            throw new Error('RECOVERY_ORIGINAL_REQUEST_REQUIRED');
          }
          // The native journal owns this frozen body and its captured version.
          // A fresh edit preflight would reject an already-applied original.
          const context = draftPersistence.restored?.context as Record<string, any> | undefined;
          const capturedOrder = context?.editOriginalOrder;
          const result = await bridge.orders.updateItems(original.orderId, original.items, {
            clientEventId: original.client_event_id, expectedVersion: original.expected_version,
            expectedLocalVersion: original.renderer_local_version,
            tableSessionId: capturedOrder?.table_session_id || capturedOrder?.tableSessionId,
            orderUpdates: original.orderUpdates, financials: original.financials, orderNotes: original.notes,
          });
          if (result?.success !== true || (await draftPersistence.inspect()).outcome !== 'saved') {
            throw new Error('CHECKOUT_DRAFT_EDIT_NOT_APPLIED');
          }
          if (onRecoveredOrder) {
            const reply: any = await bridge.orders.getById(original.orderId);
            const order = reply?.data || reply;
            if (order?.id !== original.orderId || !Array.isArray(order.items)) throw new Error('CHECKOUT_DRAFT_ORDER_INCOMPLETE');
            await onRecoveredOrder(order);
          }
          await draftPersistence.clear(true);
          onClose();
          return;
        }
        // A renewed permission or an ambiguous response can retry this original
        // mutation. Settlement replay retains the exact confirmed action and
        // amount; it never opens another picker or starts a provider charge.
        try {
          await onEditComplete({ ...original, orderId: original.orderId, total: original.total ?? original.items.reduce((sum: number, item: any) => sum + Number(item.totalPrice || item.total_price || 0), 0) } as any);
        } catch (failure) {
          // Fix 4: the exact retry was refused again. When the native journal
          // proves the confirmed attempt never applied (rolled back, nothing
          // recorded), offer a re-quote or a manager close instead of a
          // permanently disabled menu.
          const after = original.action === 'edit_settlement' ? await draftPersistence.inspect().catch(() => null) : null;
          const recovery = (after as { recovery?: { state?: string; response?: { requoteAllowed?: boolean } } } | null)?.recovery;
          if (recovery?.state === 'refused' && recovery.response?.requoteAllowed === true &&
            typeof original.client_event_id === 'string' && original.client_event_id) {
            setRefusedEdit({ event: original.client_event_id, orderId: original.orderId });
            return;
          }
          throw failure;
        }
        await draftPersistence.clear(true);
        onClose();
        return;
      }
      if (proof.outcome === 'not_found' || proof.outcome === 'declined') {
        const method = original?.paymentData?.method;
        const admitted = draftPersistence.restored?.state.paymentAdmission === 'admitted';
        let confirmedOnRecovery = false;
        if (proof.outcome === 'not_found' && decision === 'paid' && method === 'twint' && admitted) {
          original = await draftPersistence.confirmPaymentAdmission({ ...original!.paymentData, metadata: {
            ...original!.paymentData.metadata, provider: 'twint', confirmation: 'cashier', confirmation_action: 'confirm',
          } });
          confirmedOnRecovery = true;
        }
        // A card the cashier already confirmed in the app, whose order was
        // never written, gets the same question.
        const confirmedPlainCard = method === 'card' && draftPersistence.restored?.state.paymentAdmission === 'confirmed' &&
          !original?.paymentData?.metadata?.confirmation;
        // The cashier saw this amount on the bank POS. Only the receipt
        // evidence is added; the frozen request, amount and identity stay, and
        // native refuses it wherever its cash register would charge the card.
        if (proof.outcome === 'not_found' && decision === 'card_charged' && method === 'card' &&
          (admitted || confirmedPlainCard) && proof.cashierCanConfirmCard === true) {
          const metadata = { ...original!.paymentData.metadata, confirmation: 'cashier', confirmation_action: 'card_charged_outside_till' };
          original = admitted ? await draftPersistence.confirmPaymentAdmission({ ...original!.paymentData, metadata })
            : { ...original!, paymentData: { ...original!.paymentData, metadata } };
          confirmedOnRecovery = true;
        }
        const confirmedCardReceipt = method === 'card' &&
          (confirmedOnRecovery || draftPersistence.restored?.state.paymentAdmission === 'confirmed') &&
          original?.paymentData?.metadata?.confirmation === 'cashier' &&
          original?.paymentData?.metadata?.confirmation_action === 'card_charged_outside_till';
        const confirmedTwintReceipt = method === 'twint' &&
          (confirmedOnRecovery || draftPersistence.restored?.state.paymentAdmission === 'confirmed') &&
          original?.paymentData?.currency === 'CHF' && Boolean(original?.paymentData?.idempotencyKey) &&
          original?.paymentData?.metadata?.provider === 'twint' &&
          original?.paymentData?.metadata?.confirmation === 'cashier' &&
          ['confirm', 'skip'].includes(original?.paymentData?.metadata?.confirmation_action);
        const noProviderCollection = ['cash', 'table', 'pending'].includes(method) || confirmedTwintReceipt || confirmedCardReceipt ||
          (original?.is_ghost === true && !method);
        if (original && noProviderCollection && onOrderComplete) {
          // Replay the exact confirmed request. A not_found read never permits
          // starting a card terminal, gift debit or another provider collection.
          const accepted = await onOrderComplete(original as any);
          if (accepted === true) {
            await draftPersistence.clear(true);
            onClose();
            return;
          }
        }
        if (proof.outcome === 'not_found' && method === 'card' && (admitted || confirmedPlainCard) && !confirmedOnRecovery &&
          proof.checkoutInProgress !== true) {
          setCardRecovery({ chargeConfirmable: proof.cashierCanConfirmCard === true, confirmed: confirmedPlainCard });
          setParkOffered(true);
          return;
        }
      }
      const orderId = proof.order?.id || proof.orderId;
      if (proof.outcome !== 'saved' || !orderId) {
        setParkOffered(true);
        toast.error(t('modals.menu.draftNeedsReconciliation', { defaultValue: 'The original checkout still needs reconciliation. No new payment was started. Use payment recovery or ask a manager.' }));
        return;
      }
      const response: any = proof.order || await bridge.orders.getById(orderId);
      const order = response?.data || response;
      if (order?.id !== orderId || !Array.isArray(order.items)) throw new Error('CHECKOUT_DRAFT_ORDER_INCOMPLETE');
      await onRecoveredOrder?.(order);
      await draftPersistence.clear(true);
      onClose();
    } catch {
      setParkOffered(true);
      toast.error(t('modals.menu.draftRecoveryUnavailable', { defaultValue: 'The original checkout could not be verified. Its saved cart remains protected.' }));
    }
    finally { draftRecoveryInFlight.current = false; setDraftRecoveryBusy(false); }
  };

  // A manager sets aside what recovery cannot settle (an unknown terminal
  // result, held money, a replay the till keeps refusing). Native re-proves
  // the attempt, archives it and records the approver; nothing is collected,
  // voided or deleted, and Health lists the parked attempt.
  const parkFrozenCheckout = async () => {
    if (draftRecoveryInFlight.current || isLocalProcessing || !draftPersistence.isPending()) return;
    draftRecoveryInFlight.current = true;
    setDraftRecoveryBusy(true);
    try {
      await runWithPrivilegedConfirmation({ scope: 'cash_drawer_control', action: () => draftPersistence.park(),
        approvalSubtitle: t('modals.menu.checkoutParkApprovalSubtitle', { defaultValue: 'Setting aside a checkout needs the right to void payments. A staff member who has it enters their own PIN. Nothing is charged.' }) });
      admittedCheckoutRef.current = null;
      onCheckoutParked?.();
      toast.success(t('modals.menu.checkoutParked', { defaultValue: 'The checkout was set aside and new orders can be taken. Check the bank POS: if the customer was charged, do not charge again; a manager settles it. Health lists this attempt.' }), { duration: 10000 });
      onClose();
    } catch (error) {
      if (isPrivilegedConfirmationCancelled(error)) return;
      toast.error(privilegedActionFeedback(error, t) ?? t('modals.menu.checkoutParkFailed', { defaultValue: 'The checkout could not be set aside. It stays protected; nothing was changed.' }));
    } finally { draftRecoveryInFlight.current = false; setDraftRecoveryBusy(false); }
  };

  // Re-quote: keep the cart, renew the draft identity and let the next save
  // replace the refused attempt. The picker then records the money already
  // received once; the banner says not to collect or return it twice.
  const requoteRefusedEdit = async () => {
    if (!refusedEdit || draftRecoveryInFlight.current || draftRecoveryBusy) return;
    draftRecoveryInFlight.current = true;
    setDraftRecoveryBusy(true);
    try {
      // The renewed draft is rehydrated through the ordinary restore effect
      // (parent context first, then the retained cart and form state).
      await draftPersistence.renewRefusedEdit(refusedEdit.event);
      supersedesEditEventRef.current = refusedEdit.event;
      setRefusedEdit(null);
      toast.success(t('modals.menu.editRequoteReady', { defaultValue: 'Review the cart and save the correction again. Record only the money already received; do not collect or return it twice.' }));
    } catch {
      toast.error(t('modals.menu.draftRecoveryUnavailable', { defaultValue: 'The original checkout could not be verified. Its saved cart remains protected.' }));
    } finally { draftRecoveryInFlight.current = false; setDraftRecoveryBusy(false); }
  };

  const finishHeldEdit = async (close: () => Promise<{ success?: boolean; state?: string }>, retainCart: boolean) => {
    let reconciled = false;
    const result = await draftPersistence.finishHeldEdit(async () => {
      const reply = await close();
      if (reply?.success !== true || reply?.state !== 'reconciled') throw new Error('EDIT_RECONCILIATION_NOT_PROVEN');
      reconciled = true;
    }, retainCart ? draftSnapshot : null).catch(error => {
      // A successful reconciliation can outlive a failed draft read. Keep
      // the storage error visible without offering to close that hold again.
      if (reconciled) {
        setRefusedEdit(null);
        setHeldEditOrderId(null);
        toast.error(t('modals.menu.draftReadFailed'));
        return null;
      }
      throw error;
    });
    if (!result) return;
    setRefusedEdit(null);
    setHeldEditOrderId(null);
    setCardRecovery(null);
    setParkOffered(false);
    toast.success(result.retained ? t('modals.menu.editHeldClosedRetry') : t('modals.menu.editClosedWithoutMoney'));
    if (!result.draft) {
      onCheckoutParked?.();
      onClose();
    }
  };

  // A manager closes the refused attempt without recording money. Native
  // re-proves non-application before asking for approval and under its lock.
  const closeRefusedEdit = async (discard = false) => {
    if (!refusedEdit || draftRecoveryInFlight.current || draftRecoveryBusy) return;
    draftRecoveryInFlight.current = true;
    setDraftRecoveryBusy(true);
    try {
      const target = refusedEdit;
      const action = () => bridge.orders.applyEditSettlement({
        orderId: target.orderId, client_event_id: target.event, items: [], action: { type: 'none' },
        reconcile: discard ? { decision: 'discard_by_cashier', moneyChangedHands: false } : {
          decision: 'close_without_money',
          reason: String(t('modals.menu.editCloseWithoutMoneyReason', { defaultValue: 'Correction not saved; closed by a manager without recording money' })),
        },
      } as any);
      await finishHeldEdit(() => discard ? action() : runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action,
      }), false);
    } catch (error) {
      if (isPrivilegedConfirmationCancelled(error)) return;
      toast.error(privilegedActionFeedback(error, t) ?? (discard ? t(`modals.menu.${editRefusalMessageKey(String(error))}`) : t('modals.menu.editCloseWithoutMoneyFailed', { defaultValue: 'The correction could not be closed. It stays held; nothing was recorded.' })));
    } finally { draftRecoveryInFlight.current = false; setDraftRecoveryBusy(false); setDiscardEditTarget(null); }
  };

  const closeOrderHeldEdit = async (discard = false) => {
    if (!heldEditOrderId || heldEditOrderId !== editOrderId || draftRecoveryInFlight.current || draftRecoveryBusy) return;
    draftRecoveryInFlight.current = true;
    setDraftRecoveryBusy(true);
    const signInRequired = new Error(t('tillHealth.history.signInWithPin'));
    const sessionRefused = (error: unknown) => {
      const code = extractPrivilegedActionError(error)?.code;
      return code === 'AUTH_SESSION_EXPIRED' || code === 'AUTH_SESSION_REQUIRED'
        || /\bSTAFF_SESSION_EXPIRED\b/.test(String(error));
    };
    try {
      const action = async () => {
        try {
          const result = await bridge.orders.applyEditSettlement({
            orderId: heldEditOrderId, items: [], action: { type: 'none' },
            reconcile: discard
              ? { decision: 'discard_by_cashier', moneyChangedHands: false, scope: 'order' }
              : { decision: 'close_without_money', scope: 'order',
                  reason: String(t('modals.menu.editCloseWithoutMoneyReason')) },
          } as any);
          if (sessionRefused(result)) throw signInRequired;
          return result;
        } catch (error) {
          throw sessionRefused(error) ? signInRequired : error;
        }
      };
      await finishHeldEdit(() => discard ? action() : runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action,
        approvalSubtitle: t('modals.zReport.heldEditApprovalSubtitle'),
      }), true);
    } catch (error) {
      if (error === signInRequired || sessionRefused(error)) {
        toast.error(signInRequired.message);
        return;
      }
      if (isPrivilegedConfirmationCancelled(error)) return;
      toast.error(privilegedActionFeedback(error, t) ?? (discard ? t(`modals.menu.${editRefusalMessageKey(String(error))}`) : t('modals.menu.editCloseWithoutMoneyFailed')));
    } finally { draftRecoveryInFlight.current = false; setDraftRecoveryBusy(false); setDiscardEditTarget(null); }
  };

  // Refresh the refused order from the server, then reopen it: its cart was
  // built on the old order. The draft is let go (nothing was charged).
  const refreshStaleEdit = async () => {
    if (!editOrderId || staleRefreshBusy) return;
    const generation = staleRefreshGeneration.current;
    setStaleRefreshBusy(true);
    try {
      const result = await bridge.orders.refreshFromServer(editOrderId);
      if (generation !== staleRefreshGeneration.current) return;
      if (result?.success !== true) throw new Error('EDIT_REFRESH_FAILED');
      setStaleEdit(false);
      await draftPersistence.clear(true);
      if (generation !== staleRefreshGeneration.current) return;
      toast.success(t('modals.menu.editOrderRefreshed'));
      onClose();
    } catch {
      if (generation === staleRefreshGeneration.current) toast.error(t('modals.menu.editRefreshFailed'));
    } finally {
      if (generation === staleRefreshGeneration.current) setStaleRefreshBusy(false);
    }
  };

  const handleCheckout = async () => {
    if (!checkAppliedCoupon()) return;
    if (draftPersistence.status !== 'ready' || draftPersistence.isPending() || editSubmissionInFlight.current ||
      checkoutSaveInFlight.current) return;
    const ownsEditSubmission = Boolean(editMode && editOrderId && onEditComplete);
    // Fence close and repeated Save before the first persistence/preflight await.
    // The picker can wait without its parent editor losing the draft owner.
    if (ownsEditSubmission) { editSubmissionInFlight.current = true; setIsSavingEdit(true); }
    try {
    // An explicit checkout waits out a brief native binding refusal (about
    // 10 s) and shows "Saving…" meanwhile; a repeated press is ignored.
    checkoutSaveInFlight.current = true;
    setIsSavingCheckout(true);
    try { await draftPersistence.persist(draftSnapshot, { retryPrewriteRefusal: true }); }
    catch (cause) { draftPersistence.failedSave(cause); return; }
    finally { checkoutSaveInFlight.current = false; setIsSavingCheckout(false); }
    if (cartItems.length === 0) {
      return;
    }

    // Item H (fix review 30/09/2026): the store's discount cap could not be
    // read. Checkout is paused with "Try again" rather than capping a
    // discount on an assumed value.
    if (!editMode && discountCapUnavailable) {
      notifyMoneySettingsUnavailable(t, retryDiscountSettings);
      return;
    }

    // Preview the edit before retaining a confirmed financial attempt. Opening
    // or cancelling a delta picker is still ordinary editable cart state.
    if (editMode && editOrderId && onEditComplete) {
      if (!Number.isInteger(editExpectedVersionRef.current) || Number(editExpectedVersionRef.current) < 1) {
        toast.error(t('modals.menu.draftNeedsReconciliation'));
        return;
      }
      try {
        const normalizedItems = normalizePosOrderItems(cartItems);
        const originalResponse: any = editOriginalOrderRef.current ? null : await bridge.orders.getById(editOrderId);
        const original = editOriginalOrderRef.current ?? originalResponse?.data ?? originalResponse;
        if (!original) throw new Error('EDIT_CANONICAL_SNAPSHOT_INVALID');
        const changes = deriveMenuEditChanges(original, normalizedItems, orderType, editHeaders);
        if (orderType === 'pickup' && pickupCustomerEditedRef.current) Object.assign(changes.orderUpdates, {
          customerName: pickupCustomerDraft.name.trim(), customerPhone: pickupCustomerDraft.phone.trim(),
        });
        const total = changes.total;
        const orderData: MenuOrderEditData = {
          orderId: editOrderId, client_event_id: draftPersistence.identity(), expected_version: editExpectedVersionRef.current!,
          ...(supersedesEditEventRef.current ? { supersedes_client_event_id: supersedesEditEventRef.current } : {}),
          expected_local_version: undefined as number | undefined,
          renderer_local_version: Number.isSafeInteger(original.version) ? original.version : undefined,
          items: normalizedItems, ...changes, orderType,
          ...(orderType === 'pickup' && pickupCustomerEditedRef.current ? { notes: pickupCustomerDraft.notes.trim() } : {}),
        };
        const preflight = await onEditPreflight?.(orderData) || { kind: 'ordinary' as const };
        if (preflight.kind === 'settlement') {
          if (preflight.financials) { orderData.financials=preflight.financials; orderData.total=preflight.financials.totalAmount ?? orderData.total; }
          if (preflight.canonicalExpectedVersion !== undefined) orderData.expected_version = preflight.canonicalExpectedVersion;
          orderData.expected_local_version = preflight.localExpectedVersion;
          if (preflight.requiredAction === 'collect') await draftPersistence.checkAdmission({ orderId: editOrderId });
          let frozenSubmission: string | null = null;
          const beforeCommit = async (submission: Record<string, unknown>) => {
            if (submission.action !== 'edit_settlement' || submission.orderId !== editOrderId ||
              submission.client_event_id !== orderData.client_event_id || submission.expected_version !== orderData.expected_version ||
              submission.expected_local_version !== orderData.expected_local_version) {
              throw new Error('CHECKOUT_DRAFT_EDIT_CHANGED');
            }
            const signature = JSON.stringify(submission);
            if (frozenSubmission !== null) {
              if (signature !== frozenSubmission) throw new Error('CHECKOUT_DRAFT_EDIT_CHANGED');
              return;
            }
            const request = submission.settlementRequest as MenuOrderEditData['settlementRequest'];
            if (request?.action.type === 'refund') {
              const prepared = await runWithPrivilegedConfirmation({
                scope: 'cash_drawer_control',
                action: () => bridge.orders.applyEditSettlement(request, true),
              });
              if (prepared?.success !== true) throw new Error('CHECKOUT_DRAFT_EDIT_NOT_APPLIED');
            }
            await draftPersistence.freeze(draftSnapshot, { ...submission, total: orderData.total });
            frozenSubmission = signature;
          };
          await onEditComplete(orderData, { beforeCommit });
          if (frozenSubmission === null) throw new Error('CHECKOUT_DRAFT_EDIT_NOT_APPLIED');
        } else {
          await draftPersistence.freeze(draftSnapshot, { action: 'edit', ...orderData });
          await onEditComplete(orderData);
        }
        
        await draftPersistence.clear(true);
        // Reset state
        setCartItems([]);
        setSelectedCategory("all");
        setSelectedSubcategory("");
        onClose();
      } catch (error) {
        if (error instanceof LegacyShiftCurrencyConfirmationRequired) {
          setLegacyCurrency({ shiftId: error.shiftId, currency: error.currency, orderId: editOrderId });
          setLegacyCurrencyError('');
          setLegacyCurrencyPin('');
          return;
        }
        if (!draftPersistence.isPending() && (isPrivilegedConfirmationCancelled(error) ||
          (error instanceof Error ? error.message : String(error)) === 'EDIT_SETTLEMENT_CANCELLED')) return;
        console.error('Error saving order edit:', error);
        const code = error instanceof Error ? error.message : String(error);
        if (error instanceof RendererEditRefusal) {
          void Promise.resolve(bridge.orders.reportEditRefusal?.({ refusal: error.message, field: error.field })).catch(() => undefined);
        }
        // The till already refreshed the order from the server: its cart was
        // built on the old one, so the cashier opens it again.
        if (!draftPersistence.isPending() && code.includes('EDIT_ORDER_REFRESHED')) {
          await draftPersistence.clear(true).catch(() => undefined);
          toast.error(t('modals.menu.editOrderRefreshed'));
          onClose();
          return;
        }
        // Fix 1/5: refusals that waiting cannot heal get their own message,
        // decided before any money is confirmed.
        const specific = code.includes('LEGACY_EDIT_REVIEW_REQUIRED') ? 'legacyEditReview'
          : code.includes('EDIT_TOO_MANY_LINES') ? 'editTooManyLines'
          : code.includes('EDIT_SETTLEMENT_METHOD_UNAVAILABLE') ? 'editMethodUnavailable'
          : code.includes('ORDER_EDIT_SETTLEMENT_PENDING') ? 'editPreviousNotSaved'
          // 1.4.125: was the generic "Failed to save changes" (08/10/2026).
          : code.includes('EDIT_ORIGINAL_PROVIDER_REFUND_REQUIRED') ? 'editProviderRefundRequired'
          : null;
        if (specific) {
          if (specific === 'editPreviousNotSaved') setHeldEditOrderId(editOrderId);
          toast.error(t(`modals.menu.${specific}`, { maxLines: MENU_EDIT_MAX_LINES }));
          return;
        }
        const message = code.includes('POS_ORDER_SETTLEMENT_UNAVAILABLE') ? 'editServerUpdate'
          : !draftPersistence.isPending() && /(?:ORDER_HEADER_SYNC_REQUIRED|ORDER_VERSION_CONFLICT|EDIT_(?:CANONICAL_ORIGINAL_CHANGED|CANONICAL_QUOTE_CHANGED|CANONICAL_QUOTE_REQUIRED|SETTLEMENT_VERSION_CHANGED|ORIGINAL_ITEMS_UNAVAILABLE|CANONICAL_SNAPSHOT_INVALID))/.test(code) ? 'editCanonicalChanged'
          : /EDIT_(?:PREVIOUS_SETTLEMENT|ORIGINAL_PAYMENT)_SYNC_REQUIRED/.test(code) ? 'editSyncRequired' : editRefusalMessageKey(code);
        if (message === 'editCanonicalChanged') setStaleEdit(true);
        toast.error(privilegedActionFeedback(error, t) ?? (t(`modals.menu.${message}`) || 'Failed to save changes'));
      }
      return;
    }

    if (orderType === 'delivery' && hasDeliveryPro) {
      const validationResult = await ensureDeliveryValidationForCheckout();
      if (offlineZoneChoice.active && !validationResult) {
        toast.error(t('menu.cart.offlineZoneChoiceRequired'));
        return;
      }
      if (!selectedAddressValidationTarget) {
        toast.error(t('orderFlow.zoneValidationRequired'));
        return;
      }
      if (!canCheckoutWithDeliveryFeeStatus(getDeliveryFeeStatus(orderType, validationResult, false))) {
        toast.error(validationResult?.message || t('orderFlow.zoneValidationRequired'));
        return;
      }
    }

    try {
      await draftPersistence.checkAdmission();
    } catch (error) {
      if (error instanceof LegacyShiftCurrencyConfirmationRequired) {
        setLegacyCurrency({ shiftId: error.shiftId, currency: error.currency });
        setLegacyCurrencyError('');
        setLegacyCurrencyPin('');
        return;
      }
      const code = error instanceof Error ? error.message : String(error);
      const message = code.includes('SHIFT_CURRENCY')
        ? t('guestBilling.errors.shiftCurrency')
        : t('guestBilling.errors.currencyUnavailable');
      toast.error(message);
      return;
    }

    if (shouldBypassPaymentWithGhostMode) {
      if (await admitCheckoutPayment(undefined)) await handlePaymentComplete(undefined);
      return;
    }

    if (shouldBypassPaymentForTableOrder({
      orderType,
      editMode,
      ghostMode: shouldBypassPaymentWithGhostMode,
      // Round 236: a room-charge dine-in order must NOT auto-submit a pending table payment — it has
      // to reach PaymentModal so the room_charge tender appears and posts to the folio.
      hasRoomCharge: Boolean(roomChargeContext?.roomId && roomChargeContext?.activeFolioId),
    })) {
      const paymentData = { method: 'table', status: 'pending', amount: 0 };
      if (await admitCheckoutPayment(paymentData)) await handlePaymentComplete(paymentData);
      return;
    }

    // Show payment modal instead of immediately completing order
    setCheckoutPhase('payment');
    setShowPaymentModal(true);
    } finally {
      if (ownsEditSubmission) { editSubmissionInFlight.current = false; setIsSavingEdit(false); }
    }
  };

  const confirmLegacyCurrency = async () => {
    if (!legacyCurrency || legacyCurrencyBusy) return;
    setLegacyCurrencyBusy(true);
    setLegacyCurrencyError('');
    try {
      const result = await runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action: () => bridge.invoke('shift_confirm_legacy_currency', {
          ...legacyCurrency, confirmed: true,
          ...(legacyCurrencyPin ? { managerPin: legacyCurrencyPin } : {}),
        }),
      });
      if (result?.success !== true) throw new Error('LEGACY_SHIFT_CURRENCY_CONFIRMATION_FAILED');
      await draftPersistence.checkAdmission(legacyCurrency.orderId ? { orderId: legacyCurrency.orderId } : {});
      setLegacyCurrency(null);
      setLegacyCurrencyPin('');
      toast.success(t('modals.menu.legacyCurrency.ready'));
    } catch (error) {
      if (isPrivilegedConfirmationCancelled(error)) return;
      setLegacyCurrencyError(privilegedActionFeedback(error, t) ?? t('modals.menu.legacyCurrency.failed'));
    } finally { setLegacyCurrencyPin(''); setLegacyCurrencyBusy(false); }
  };

  const handleEditCartItem = async (item: any) => {
    if (item?.is_offer_reward === true) {
      return;
    }
    try {
      // Fetch the menu item from the database
      const menuItem = await menuService.getMenuItemById(item.menuItemId || item.id);
      if (menuItem) {
        // Store the cart item being edited (don't remove from cart yet)
        setEditingCartItem(item);
        // Open the menu item modal for re-customization
        setSelectedMenuItem(menuItem);
      } else {
        toast.error(t('modals.menu.itemNotFound'));
      }
    } catch (error) {
      console.error('Error loading menu item for edit:', error);
      toast.error(t('modals.menu.errorLoadingItem'));
    }
  };

  const handleRemoveCartItem = (itemId: string | number) => {
    setCartItems(prev => prev.filter(item => item.id !== itemId && !isOfferRewardLine(item)));
    toast.success(t('modals.menu.itemRemoved'));
  };

  const handleLinePriceChange = (itemId: string | number, newUnitPrice: number) => {
    const normalizedPrice = Math.max(0, Number.isFinite(newUnitPrice) ? newUnitPrice : 0);
    setCartItems(prev =>
      prev.map(item => {
        if (item.id !== itemId) return item;
        const originalUnitPrice = item.originalUnitPrice ?? item.unitPrice ?? item.price ?? 0;
        const isPriceOverridden = Math.abs(normalizedPrice - originalUnitPrice) > 0.0001;
        const totalPrice = Number((normalizedPrice * item.quantity).toFixed(2));
        return {
          ...item,
          unitPrice: normalizedPrice,
          unit_price: normalizedPrice,
          price: normalizedPrice,
          totalPrice,
          total_price: totalPrice,
          originalUnitPrice,
          original_unit_price: originalUnitPrice,
          isPriceOverridden,
          is_price_overridden: isPriceOverridden,
          discount: 0,
          discountAmount: 0,
          discount_amount: 0,
          discountBaseUnitPrice: undefined,
          discountBaseTotalPrice: undefined,
          lineDiscountMode: undefined,
          lineDiscountValue: undefined,
        };
      })
    );
  };

  const prepareCheckoutDiscounts = async () => {
    if (!checkAppliedCoupon()) return false;
    if (!effectiveLoyaltyRedemption || shouldBypassPaymentWithGhostMode) return true;
    try {
      await secureLoyaltyCheckout({ clientRequestId: draftPersistence.identity() }, {
        customer_id: effectiveLoyaltyRedemption.customerId,
        points_redeemed: effectiveLoyaltyRedemption.pointsRedeemed,
      }, bridge.loyalty);
      return true;
    } catch (error) {
      if (error instanceof LoyaltyRedemptionUnconfirmed) {
        // Ω11 D2: sent without an answer. The points stay on the sale and no
        // money is taken; Retry asks the server under the same checkout, and
        // only "Remove points" continues without the discount.
        notifyLoyaltyRedemptionUnconfirmed();
      } else if (error instanceof LoyaltyCheckoutRefused) {
        // Offline or refused: nothing was debited; the sale continues without points.
        setAppliedLoyaltyRedemption(null);
        setShowPaymentModal(false);
        setCheckoutPhase('editing');
        toast.error(t(loyaltyCheckoutMessageKey(error) ?? 'loyalty.checkoutRefused'));
      } else {
        toast.error(t('loyalty.redeem.releaseFailed'));
      }
      return false;
    }
  };

  const retryLoyaltyConfirmation = async () => {
    if (draftPersistence.isPending()) return;
    setIsLocalProcessing(true);
    try {
      if (await prepareCheckoutDiscounts()) toast.success(t('loyalty.redeem.confirmed'));
    } finally {
      setIsLocalProcessing(false);
    }
  };

  const removeUnconfirmedLoyaltyPoints = async () => {
    if (!await releaseLoyaltyRedemption()) return;
    // Back to the cart with its new total; Pay continues without points.
    setShowPaymentModal(false);
    setCheckoutPhase('editing');
  };

  const notifyLoyaltyRedemptionUnconfirmed = () => {
    toast.error(
      (current) => (
        <span className="flex flex-col gap-2" data-testid="loyalty-redemption-unconfirmed">
          <span>{t('loyalty.redeem.confirmationRequired')}</span>
          <span className="flex flex-wrap gap-2">
            <button
              type="button"
              className="pos-glass-field min-h-11 px-2 py-1 text-xs font-bold"
              onClick={() => {
                toast.dismiss(current.id);
                void retryLoyaltyConfirmation();
              }}
            >
              {t('common.actions.retry')}
            </button>
            <button
              type="button"
              className="pos-glass-field min-h-11 px-2 py-1 text-xs font-bold"
              onClick={() => {
                toast.dismiss(current.id);
                void removeUnconfirmedLoyaltyPoints();
              }}
            >
              {t('loyalty.redeem.removePoints')}
            </button>
          </span>
        </span>
      ),
      { id: 'loyalty-redemption-unconfirmed', duration: 15000 },
    );
  };

  const buildCheckoutSubmission = (paymentData?: any, isGhostOrder = shouldBypassPaymentWithGhostMode) => {
    const ghostMetadata = buildGhostMetadata();
    return {
      clientRequestId: draftPersistence.identity(),
      items: cartItems,
      total: discountedSubtotal,
      ...checkoutCustomerDetails,
      address: selectedAddress || null, // Explicitly pass null if undefined
      orderType,
      paymentData,
      loyalty_checkout_secured: Boolean(effectiveLoyaltyRedemption && !isGhostOrder),
      discountPercentage: currentDiscountPercentage,
      discountAmount: currentManualDiscountAmount,
      manualDiscountMode,
      manualDiscountValue,
      total_discount_amount: totalDiscountAmount,
      ...(effectiveLoyaltyRedemption ? {
        loyalty_redemption: {
          customer_id: effectiveLoyaltyRedemption.customerId,
          points_redeemed: effectiveLoyaltyRedemption.pointsRedeemed,
          discount_amount: currentLoyaltyDiscountAmount,
        },
        loyalty_discount_amount: currentLoyaltyDiscountAmount,
        loyalty_points_redeemed: effectiveLoyaltyRedemption.pointsRedeemed,
      } : {}),
      is_ghost: isGhostOrder,
      ghost_source: isGhostOrder ? 'manual_code_x_1' : null,
      ghost_metadata: ghostMetadata,
      deliveryFee: resolvedDeliveryFee,
      deliveryZoneInfo: effectiveDeliveryZoneInfo, // Pass delivery zone info to OrderDashboard for correct fee calculation
      ...(appliedCoupon ? {
        coupon_id: appliedCoupon.id,
        coupon_code: appliedCoupon.code,
        coupon_discount_amount: currentCouponDiscountAmount,
      } : {}),
    };
  };

  // An appointment's checkout claim is renewed right before money moves, as
  // on Android (codex review of PR #379, 22/10/2026). Any outcome that no
  // longer allows the checkout (another till holds it, it was settled, no
  // connection once the lease ran out) starts no payment and returns to the
  // editable cart. The cart's own lines name the appointments, so a restored
  // salon draft is checked too; an edit of a saved order is not a checkout.
  const appointmentClaimsAllowPayment = async (): Promise<boolean> => {
    if (editMode) return true;
    const refusal = await confirmAppointmentClaimsBeforePayment(cartItems);
    if (!refusal) return true;
    toast.error(appointmentClaimRefusalMessage(refusal.outcome, t));
    return false;
  };

  const admitCheckoutPayment = async (paymentData?: any) => {
    const original = admittedCheckoutRef.current;
    if (original) {
      // The folio refused this already-saved order. Its replacement tender
      // keeps the original quote; the existing-order payment journal owns it.
      return Boolean(original.fallbackOrderId && paymentData?.roomChargeFallback === true &&
        paymentData.existingOrderId === original.fallbackOrderId && paymentData.amount === original.submission.paymentData.amount);
    }
    if (draftPersistence.isPending()) return false;
    if (!await appointmentClaimsAllowPayment()) {
      setShowPaymentModal(false);
      setCheckoutPhase('editing');
      return false;
    }
    if (!await prepareCheckoutDiscounts()) return false;
    const { ordinaryOwner: _owner, ...durablePayment } = paymentData || {};
    const submission = JSON.parse(JSON.stringify(buildCheckoutSubmission(paymentData ? durablePayment : undefined)));
    admittedCheckoutRef.current = { submission, confirmed: false };
    try {
      await draftPersistence.freeze({ ...draftSnapshot, state: { ...draftSnapshot.state, paymentAdmission: 'admitted' } }, submission);
      return true;
    } catch (cause) {
      // No QR or terminal operation was started. Tomikro 21/10/2026: when
      // native proves the frozen write never committed, the cart is editable
      // again and Pay retries it; otherwise the retained draft owns recovery.
      setShowPaymentModal(false);
      setCheckoutPhase('editing');
      await returnFailedFreezeToCart(cause instanceof Error && cause.message === 'CHECKOUT_DRAFT_READBACK_CHANGED');
      return false;
    }
  };

  // `confirmed`: the cashier says a card the app had confirmed, whose order
  // was never written, was not charged (Tomikro 21/10/2026).
  // `readback`: native kept the frozen request differently from this cart
  // (Tomikro 22/10/2026), so the same Pay would fail the same way.
  const returnFailedFreezeToCart = async (readback = false): Promise<boolean> => {
    try {
      await draftPersistence.abandonFailedFreeze();
      admittedCheckoutRef.current = null;
      toast.error(readback
        ? t('modals.menu.freezeReadbackChanged', { defaultValue: 'No payment was started: the till could not save this cart for payment exactly as entered. Select the customer or address again, then press Pay. If it happens again, contact support.' })
        : t('modals.menu.freezeNotSaved', { defaultValue: 'The cart could not be saved for payment, so no payment was started. Press Pay to try again.' }));
      return true;
    } catch { return false; }
  };

  const cancelCheckoutPaymentAdmission = async (options: { confirmed?: boolean; keepLoyaltyReservation?: boolean } = {}) => {
    if (draftRecoveryInFlight.current) return false;
    const admission = admittedCheckoutRef.current;
    const pendingState = draftPersistence.isPending() ? draftPersistence.restored?.state.paymentAdmission : undefined;
    if (!admission && !(pendingState === 'admitted' || (options.confirmed === true && pendingState === 'confirmed'))) return true;
    if (admission?.confirmed && options.confirmed !== true) return false;
    draftRecoveryInFlight.current = true;
    setDraftRecoveryBusy(true);
    try {
      await draftPersistence.cancelPaymentAdmission({
        ...(options.confirmed === true ? { confirmed: true } : {}),
        ...(options.keepLoyaltyReservation === true ? { keepLoyaltyReservation: true } : {}),
      });
      admittedCheckoutRef.current = null;
      setShowPaymentModal(false);
      setCheckoutPhase('editing');
      return true;
    } catch {
      toast.error(t('modals.menu.draftRecoveryUnavailable'));
      return false;
    } finally { draftRecoveryInFlight.current = false; setDraftRecoveryBusy(false); }
  };

  // Tomikro 21/10/2026: an order write that failed before anything existed
  // left the admitted checkout frozen, and a card had no way back. When native
  // proves nothing names the attempt and no provider collected the money (cash,
  // split, a card this till records by hand), the admission ends and the cart
  // is editable again under the same identity, as before 20/10. A provider's
  // attempt (TWINT, a register that charges cards) stays for recovery.
  // `confirmationRefused`: the saved checkout refused this payment's
  // confirmation, so pressing Pay again would fail the same way (Tomikro
  // 22/10/2026).
  const releaseUnwrittenAdmission = async (confirmationRefused = false): Promise<boolean> => {
    const admission = admittedCheckoutRef.current;
    if (!draftPersistence.isPending() || admission?.fallbackOrderId) return false;
    try {
      await draftPersistence.cancelPaymentAdmission({ confirmed: true, automatic: true });
      admittedCheckoutRef.current = null;
      toast.error(confirmationRefused
        ? t('modals.menu.orderConfirmationRefused', { defaultValue: 'The order was not saved: its saved checkout did not match this payment, so pressing Pay again as it is will not help. No payment was recorded and the cart is kept. If you took the money, do not take it again. Select the customer or address again, then press Pay. If it happens again, contact support.' })
        : t('modals.menu.orderNotSavedCartKept', { defaultValue: 'The order was not saved and no payment was recorded. The cart is kept: press Pay again. If you already took the money, do not take it again.' }), { duration: 10000 });
      return true;
    } catch { return false; }
  };

  // `splitFirstPortion`: the split's first payment, saved with the order (founder 01/11, «Τίποτα»).
  const handlePaymentComplete = async (paymentData?: any, splitFirstPortion?: Record<string, unknown>): Promise<boolean> => {
    setIsLocalProcessing(true);
    setCheckoutPhase('finishing');
    let confirmationRefused = false;
    try {
      const admission = admittedCheckoutRef.current;
      if (!admission) throw new Error('CHECKOUT_DRAFT_ADMISSION_REQUIRED');
      admission.confirmed = true;
      // Eligibility and the debit were secured before collection. Only receipt
      // evidence is added now; all prices, discounts and identity stay frozen.
      const isRoomChargeFallback = admission.fallbackOrderId && paymentData?.roomChargeFallback === true && paymentData.existingOrderId === admission.fallbackOrderId;
      const submission = isRoomChargeFallback
        ? { ...admission.submission, paymentData }
        : paymentData
        ? await draftPersistence.confirmPaymentAdmission(paymentData).catch(cause => {
          confirmationRefused = /CHECKOUT_DRAFT_(AWAITING_RECONCILIATION|PAYMENT_CHANGED)/.test(cause instanceof Error ? cause.message : String(cause));
          throw cause;
        })
        : admission.submission;
      if (onOrderComplete) {
        const completionSubmission = { ...submission,
          ...(paymentData?.ordinaryOwner || splitFirstPortion ? { paymentData: { ...submission.paymentData,
            ...(paymentData?.ordinaryOwner ? { ordinaryOwner: paymentData.ordinaryOwner } : {}),
            ...(splitFirstPortion ? { splitFirstPortion } : {}) } } : {}),
        };
        const completionResult = await onOrderComplete(completionSubmission as any);
        if (paymentData && completionSubmission.paymentData) Object.assign(paymentData, completionSubmission.paymentData);
        if (completionResult === false && paymentData?.roomChargeFallback === true && paymentData.existingOrderId) {
          admission.fallbackOrderId = paymentData.existingOrderId;
        }
        if (completionResult === false) {
          setIsLocalProcessing(false);
          if (!(paymentData?.roomChargeFallback === true) && await releaseUnwrittenAdmission()) {
            setShowPaymentModal(false);
            setCheckoutPhase('editing');
            return false;
          }
          setCheckoutPhase('payment');
          return false;
        }
      }
      await draftPersistence.clear(true);
      admittedCheckoutRef.current = null;
      if (paymentData?.method === 'pending') { setIsLocalProcessing(false); return true; }
      setAppliedCoupon(null);
      setCartItems([]);
      setSelectedCategory('all');
      setSelectedSubcategory('');
      setManualDiscountMode('percentage');
      setManualDiscountValue(0);
      setAppliedLoyaltyRedemption(null);
      setGhostModeArmed(false);
      setGhostModeArmedAt(null);
      setShowPaymentModal(false);
      setIsLocalProcessing(false);
      onClose();
      return true;
    } catch (error) {
      console.error('Error completing order:', error);
      if (!await releaseUnwrittenAdmission(confirmationRefused)) toast.error(t('modals.menu.orderFailed'));
      setShowPaymentModal(false);
      setIsLocalProcessing(false);
      setCheckoutPhase('editing');
      return false;
    }
  };

  // The stylists on the ticket's lines: a tip may go to one of them (salon, 21/10/2026).
  const tipStaffOptions = React.useMemo(() => tipStaffOptionsFromItems(cartItems), [cartItems]);

  // Split admits the frozen cart. For an order paid now (`onSplitCheckout`), nothing is saved yet: the split window
  // collects on this cart and its first portion saves the order with that payment (founder 01/11, «Τίποτα»).
  // Without it (a table order, paid later), the pending order is saved first, as before.
  // The tip chosen before a split the cashier backed out of: the payment window opens with it again.
  const [splitTipToRestore, setSplitTipToRestore] = useState<TipSelection | null>(null);
  const handleSplitPayment = async (tipSelection: TipSelection | null) => {
    if (!onOrderComplete) return;
    setSplitTipToRestore(null);
    setIsLocalProcessing(true);
    const paymentData = { method: 'pending', status: 'pending', amount: 0,
      ...tipPaymentFields(tipSelection) };
    if (!await admitCheckoutPayment(paymentData)) { setIsLocalProcessing(false); return; }
    const admitted = admittedCheckoutRef.current;
    // A ghost order keeps the split it always had (saved pending first): only an order on the books starts a split
    // on its cart.
    if (onSplitCheckout && admitted && admitted.submission.is_ghost !== true) {
      setShowPaymentModal(false);
      setIsLocalProcessing(false);
      onSplitCheckout({
        submission: admitted.submission,
        commit: async (firstPayment) => {
          const saved = await handlePaymentComplete(paymentData, firstPayment);
          // Nothing saved and the admission still stands: its payment window comes back for another try.
          if (!saved && admittedCheckoutRef.current) setShowPaymentModal(true);
          return saved;
        },
        backOut: async () => {
          if (!await cancelCheckoutPaymentAdmission({ keepLoyaltyReservation: true })) return;
          setSplitTipToRestore(tipSelection);
          setShowPaymentModal(true);
          setCheckoutPhase('payment');
        },
      });
      return;
    }
    const completionResult = await handlePaymentComplete(paymentData);
    if (completionResult === false) {
      setCheckoutPhase('payment');
      return;
    }
  };

  // handleSplitComplete moved to OrderDashboard (where SplitPaymentModal now renders)

  // Generate modal title based on mode
  const getModalTitle = () => {
    if (salonMode) return t('salonSale.title');
    const typeLabel =
      orderType === 'delivery'
        ? t('modals.menu.delivery')
        : orderType === 'dine-in'
          ? t('orders.type.dineIn', { defaultValue: 'Dine In' })
          : t('modals.menu.pickup');
    if (editMode && editOrderNumber) {
      const original = editOriginalOrderRef.current;
      return `${t('modals.menu.editOrder') || 'Edit Order'} ${formatCompactOrderNumberForDisplay(editOrderNumber, original?.created_at || original?.createdAt)} - ${typeLabel}`;
    }
    return `${typeLabel} ${t('modals.menu.order')}`;
  };

  // Closed-state early return (same pattern as OrderDetailsModal).
  // OrderDashboard mounts this modal twice, unconditionally; without this the
  // full menu-surface vDOM (grid, cart, header) was rebuilt on every parent
  // render while closed, because React constructs children before
  // LiquidGlassModal can decide to return null. Every hook above still runs
  // while closed, so the isOpen-gated loaders and their falling-edge cleanups
  // keep their existing semantics; everything rendered after the shared modal
  // below was already gated on `isOpen &&` or on open-only local state.
  // Trade-off, accepted: a parent-driven close (isOpen flipping false)
  // unmounts instantly instead of playing LiquidGlassModal's exit animation —
  // this modal's own header X and discard-confirm already closed through
  // onClose -> parent state, i.e. the same external path.
  if (!isOpen) {
    return null;
  }

  return (
    <>
      <LiquidGlassModal
        isOpen={isOpen && checkoutPhase === 'editing'}
        onClose={handleMenuSurfaceClose}
        ariaLabel={getModalTitle()}
        header={
          <div className="flex flex-col gap-1 px-5 py-2.5 shrink-0 min-w-0">
            {/* Main row: Title + Customer + Close */}
            <div className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-3 w-full min-w-0">
              <h2
                className="liquid-glass-modal-title text-xl flex flex-wrap items-center gap-2 min-w-0"
              >
                <span className="whitespace-normal wrap-break-word">{getModalTitle()}</span>
                {editMode && (
                  <span className="shrink-0 whitespace-normal text-xs font-medium liquid-glass-modal-text-muted pos-glass-form-card px-2! py-0.5!">
                    <Pencil className="w-3 h-3 inline mr-1" />
                    {t('modals.menu.editModeMessage') || 'Editing'}
                  </span>
                )}
              </h2>

              <div className="relative min-w-0 col-span-2 row-start-2">
                <Search className="absolute left-3 top-1/2 -translate-y-1/2 w-4 h-4 text-gray-400" />
                <input
                  ref={menuSearchRef}
                  type="text"
                  autoFocus
                  value={menuSearchQuery}
                  onChange={(e) => setMenuSearchQuery(e.target.value)}
                  placeholder={salonMode ? t('salonSale.search') : t('menu.search', { defaultValue: 'Search menu items...' })}
                  className="liquid-glass-modal-input pos-glass-field min-h-11 h-11 w-full rounded-xl pl-9 pr-16 text-sm focus:border-(--pos-s-yellow) focus:outline-hidden focus:ring-1 focus:ring-yellow-400"
                />
                {menuSearchQuery && (
                  <button
                    onClick={() => setMenuSearchQuery('')}
                    className="absolute right-2.5 top-1/2 -translate-y-1/2 pos-glass-field flex h-11 w-11 items-center justify-center transition-colors"
                    aria-label={t('common.actions.clear', 'Clear')}
                  >
                    <X className="w-4 h-4" />
                  </button>
                )}
              </div>

              <div className="flex items-center gap-3 min-w-0 shrink-0 col-start-2 row-start-1">
                {/* Customer info chip or Add Customer button */}
                <div className="min-w-0">
                  {orderType === 'delivery' && selectedCustomer ? (
                    <OrderContextChip>
                      <span className="truncate">{selectedCustomer.name}{selectedCustomer.phone_number || selectedCustomer.phone ? ` \u00B7 ${selectedCustomer.phone_number || selectedCustomer.phone}` : ''}</span>
                    </OrderContextChip>
                  ) : hasCustomerInfo ? (
                    <OrderContextChip onClick={() => setShowCustomerPopover(true)}>
                      <span className="truncate">
                        {customerChipName || customerChipPhone}
                        {customerChipName && customerChipPhone ? ` \u00B7 ${customerChipPhone}` : ''}
                      </span>
                    </OrderContextChip>
                  ) : (
                    <button
                      onClick={() => setShowCustomerPopover(true)}
                      className="inline-flex min-h-11 items-center gap-2 px-3 py-1.5 text-sm pos-glass-field transition-colors"
                    >
                      <UserPlus className="w-3.5 h-3.5" />
                      {t('modals.menu.addCustomer', { defaultValue: 'Add Customer' })}
                    </button>
                  )}
                </div>

                {/* Close button */}
                <button
                  onClick={requestClose}
                  className="liquid-glass-modal-close shrink-0"
                  aria-label={t('common.actions.close')}
                >
                  <X className="h-5 w-5" aria-hidden="true" />
                </button>
              </div>
            </div>

            {/* Delivery address subtitle */}
            {orderType === 'delivery' && selectedAddress && (
              <div className="flex items-center gap-3 text-xs liquid-glass-modal-text-muted">
                <span>{selectedAddress.street_address || selectedAddress.street}, {selectedAddress.postal_code || selectedAddress.city}</span>
                {effectiveDeliveryZoneInfo?.zone && (
                  <>
                    <span className="pos-glass-form-card px-2! py-0.5! liquid-glass-modal-text-muted font-medium">
                      {effectiveDeliveryZoneInfo.zone.name}
                    </span>
                    <span>{t('modals.menu.fee')}: {formatCurrency(resolvedDeliveryFee)}</span>
                    {effectiveDeliveryZoneInfo.zone.estimatedTime && (
                      <span>{effectiveDeliveryZoneInfo.zone.estimatedTime.min}-{effectiveDeliveryZoneInfo.zone.estimatedTime.max} min</span>
                    )}
                  </>
                )}
              </div>
            )}
          </div>
        }
        size="full"
        className="h-[92vh]"
        closeOnBackdrop={false}
        closeOnEscape={true}
      >

        <AnimatePresence initial={false}>{editMode && hasLoadedItemsRef.current && cartItems.length === 0 && draftPersistence.status === 'ready' && (
          <motion.div key="glass-reveal-1" {...revealMotion}><p role="status" className="px-4 py-3 text-sm text-gray-600 dark:text-gray-300">{t('modals.menu.emptyEditHint')}</p></motion.div>
        )}</AnimatePresence>
        <AnimatePresence initial={false}>{(draftPersistence.error || draftPersistence.status !== 'ready' || draftPersistence.isPending()) && (
          <motion.div key="glass-reveal-2" {...revealMotion}><div role="status" className="pos-glass-form-card mx-4 my-1 px-4! py-3! text-amber-800 dark:text-amber-200">
            {(draftPersistence.error ? t(`modals.menu.${draftPersistence.error}`) : null) || (draftPersistence.isPending()
              ? (editMode
                ? t('modals.menu.editDraftPending', { defaultValue: 'Your original change is saved for recovery. Check its result before making another change.' })
                : t('modals.menu.draftPending', { defaultValue: 'The original checkout is retained. Confirm its result before starting another payment.' }))
              : t('modals.menu.draftLoading', { defaultValue: 'Loading the saved cart…' }))}
            {draftPersistence.isPending() && !refusedEdit && <button type="button" disabled={draftRecoveryBusy || isSavingEdit || isLocalProcessing} onClick={() => void recoverSavedCheckout()} className="ml-3 pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50">
              {t('modals.menu.draftRecover', { defaultValue: 'Check original checkout' })}
            </button>}
            {draftPersistence.isPending() && draftPersistence.restored?.state.paymentAdmission === 'admitted' &&
              draftPersistence.restored?.submission?.paymentData?.method === 'twint' && <>
              <button type="button" data-testid="twint-recover-paid" disabled={draftRecoveryBusy || isLocalProcessing}
                onClick={() => void recoverSavedCheckout('paid')} className="ml-3 pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50">
                {t('modals.menu.twintRecoveryPaid')}
              </button>
              <button type="button" data-testid="twint-recover-not-paid" disabled={draftRecoveryBusy || isLocalProcessing}
                onClick={() => void cancelCheckoutPaymentAdmission()} className="ml-3 pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50">
                {t('modals.menu.twintRecoveryNotPaid')}
              </button>
            </>}
            <AnimatePresence initial={false}>{draftPersistence.isPending() && cardRecovery && <motion.div key="glass-reveal-3" {...revealMotion}><div data-testid="card-recovery" className="mt-2 space-y-2">
              <p>{t('modals.menu.cardRecoveryQuestion', { defaultValue: 'Was the card charged? Check the bank POS for this amount before you answer. Nothing is charged here.' })}</p>
              {!cardRecovery.chargeConfirmable && <p>{t('modals.menu.cardRecoveryRegisterNote', { defaultValue: 'This till records card charges through its cash register or terminal, and nothing there shows this card was charged. If the bank POS shows a charge, ask a manager.' })}</p>}
              <div className="flex flex-wrap gap-3">
                {cardRecovery.chargeConfirmable && <button type="button" data-testid="card-recover-charged" disabled={draftRecoveryBusy || isLocalProcessing}
                  onClick={() => void recoverSavedCheckout('card_charged')} className="pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50">
                  {t('modals.menu.cardRecoveryCharged', { defaultValue: 'The card was charged – record it' })}
                </button>}
                <button type="button" data-testid="card-recover-not-charged" disabled={draftRecoveryBusy || isLocalProcessing}
                  onClick={() => void cancelCheckoutPaymentAdmission({ confirmed: cardRecovery.confirmed })} className="pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50">
                  {t('modals.menu.cardRecoveryNotCharged', { defaultValue: 'The card was NOT charged – back to the cart' })}
                </button>
              </div>
            </div></motion.div>}</AnimatePresence>
            {draftPersistence.isPending() && parkOffered && !refusedEdit && <button type="button" data-testid="checkout-park"
              disabled={draftRecoveryBusy || isLocalProcessing} onClick={() => void parkFrozenCheckout()}
              className="ml-3 pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50">
              {t('modals.menu.checkoutPark', { defaultValue: 'Set aside (manager)' })}
            </button>}
            {draftPersistence.isPending() && <button
              type="button"
              disabled={draftRecoveryBusy || isSavingEdit || checkoutPhase !== 'editing' || draftPersistence.error === 'draftSaveFailed'}
              onClick={() => void requestClose()}
              className="ml-3 pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50"
            >
              {t('modals.menu.draftReturnToOrders', { defaultValue: 'Return to orders' })}
            </button>}
          </div></motion.div>
        )}</AnimatePresence>
        <AnimatePresence initial={false}>{staleEdit && editMode && editOrderId && !draftPersistence.isPending() && (
          <motion.div key="glass-reveal-4" {...revealMotion}><div role="alert" data-testid="menu-edit-stale" className="pos-glass-form-card mx-4 my-1 px-4! py-3! text-amber-800 dark:text-amber-100 space-y-2">
            <p>{t('modals.menu.editCanonicalChanged')}</p>
            <button type="button" disabled={staleRefreshBusy} onClick={() => void refreshStaleEdit()}
              className="min-h-11 pos-glass-field min-h-11 px-3 py-2 font-semibold disabled:opacity-50" data-testid="menu-edit-refresh-order">
              {staleRefreshBusy ? t('modals.menu.editRefreshing') : t('modals.menu.editRefreshOrder')}
            </button>
          </div></motion.div>
        )}</AnimatePresence>
        <AnimatePresence initial={false}>{heldEditOrderId === editOrderId && editMode && heldEditOrderId && (
          <motion.div key="glass-reveal-5" {...revealMotion}><div role="alert" data-testid="menu-order-held-edit" className="pos-glass-form-card mx-4 my-1 px-4! py-3! text-amber-800 dark:text-amber-100 space-y-2">
            <p>{t('modals.menu.editPreviousNotSaved')}</p>
            <p>{t('modals.zReport.heldEditApprovalSubtitle')}</p>
            <button type="button" disabled={draftRecoveryBusy} onClick={() => void closeOrderHeldEdit()}
              className="pos-glass-field min-h-11 px-3 underline font-semibold" data-testid="menu-order-close-held-edit">
              {t('modals.menu.editCloseWithoutMoney')}
            </button>
            <button type="button" disabled={draftRecoveryBusy} onClick={() => setDiscardEditTarget('order')}
              className="pos-glass-field min-h-11 ml-3 px-3 underline font-semibold" data-testid="menu-order-discard-held-edit">{t('modals.menu.editDiscard')}</button>
          </div></motion.div>
        )}</AnimatePresence>
        <AnimatePresence initial={false}>{refusedEdit && draftPersistence.isPending() && (
          <motion.div key="glass-reveal-6" {...revealMotion}><div role="alert" data-testid="menu-edit-not-applied" className="pos-glass-form-card mx-4 my-1 px-4! py-3! text-amber-800 dark:text-amber-100 space-y-2">
            <p>{t('modals.menu.editNotApplied', { defaultValue: 'This correction was not saved, so its difference was not recorded anywhere. If money already changed hands, prepare the correction again and record that same money once; never collect or return it twice. Otherwise a manager can close it without recording money.' })}</p>
            <div className="flex flex-wrap gap-3">
              <button type="button" disabled={draftRecoveryBusy} onClick={requoteRefusedEdit} className="pos-glass-field min-h-11 px-3 underline font-semibold" data-testid="menu-edit-requote">
                {t('modals.menu.editRequote', { defaultValue: 'Prepare the correction again' })}
              </button>
              <button type="button" disabled={draftRecoveryBusy} onClick={() => void closeRefusedEdit()} className="pos-glass-field min-h-11 px-3 underline" data-testid="menu-edit-close-without-money">
                {t('modals.menu.editCloseWithoutMoney', { defaultValue: 'Close without recording money (manager)' })}
              </button>
              <button type="button" disabled={draftRecoveryBusy} onClick={() => setDiscardEditTarget('refused')}
                className="pos-glass-field min-h-11 px-3 underline font-semibold" data-testid="menu-edit-discard">{t('modals.menu.editDiscard')}</button>
            </div>
          </div></motion.div>
        )}</AnimatePresence>
        <div className="flex flex-col sm:flex-row flex-1 overflow-hidden min-h-0" style={draftPersistence.status !== 'ready' || draftPersistence.isPending() ? { pointerEvents: 'none', opacity: 0.6 } : undefined}>
          {/* Left Panel - Menu */}
          <div className="flex-1 flex flex-col min-w-0 min-h-0 overflow-hidden">
            {salonMode ? <SalonCatalogPicker branchId={staff?.branchId || ''} organizationId={getCachedTerminalCredentials()?.organizationId || ''}
              search={menuSearchQuery} menuItems={menuItemsForCategoryTabs} cartItems={cartItems}
              onAdd={line => setCartItems(previous => [...previous, line])} /> : <>
            <MenuCategoryTabs
              selectedCategory={selectedCategory}
              onCategoryChange={(cat) => { setSelectedCategory(cat); setMenuSearchQuery(''); }}
              selectedSubcategory={selectedSubcategory}
              onSubcategoryChange={setSelectedSubcategory}
              categories={categories}
              menuItems={menuItemsForCategoryTabs}
            />
            <MenuItemGrid
              menuItems={menuItemsForCategoryTabs}
              loading={isMenuCatalogLoading}
              error={menuCatalogError}
              selectedCategory={selectedCategory}
              selectedSubcategory={selectedSubcategory}
              orderType={orderType}
              onItemSelect={(item) => { setSelectedMenuItem(item); setMenuSearchQuery(''); }}
              onQuickAdd={handleQuickAdd}
              topSellerIds={topSellerIds}
              featuredRankedIds={rankedTopSellerIds}
              topSellers={topSellers}
              categories={categories}
              onShortcutNavigate={handleFeaturedShortcutNavigate}
              comboMode={selectedCategory === 'combos'}
              combos={combos}
              onComboSelect={handleComboSelect}
              searchQuery={menuSearchQuery}
            />
            </>}
          </div>

          {/* Right Panel - Cart - Flex layout for proper height inheritance */}
          <div className="w-72 md:w-76 shrink-0 min-h-0 bg-transparent py-2 pl-3 pr-2">
            <div className="flex h-full min-h-0 flex-col overflow-visible bg-transparent">
              <MenuCart
              cartItems={cartItems}
              completeLabel={salonMode ? t('salonSale.complete') : undefined}
              onCheckout={handleCheckout}
              onUpdateCart={setCartItems}
              onEditItem={handleEditCartItem}
              onRemoveItem={handleRemoveCartItem}
              discountPercentage={manualDiscountMode === 'percentage' ? manualDiscountValue : 0}
              manualDiscountMode={manualDiscountMode}
              manualDiscountValue={manualDiscountValue}
              maxDiscountPercentage={maxDiscountPercentage}
              onManualDiscountChange={
                editMode
                  ? undefined
                  : (mode, value) => {
                      setManualDiscountMode(mode);
                      setManualDiscountValue(value);
                    }
              }
              editMode={editMode}
              isSaving={isSavingEdit || isSavingCheckout}
              submissionBlocked={draftPersistence.status !== 'ready' || draftPersistence.isPending()}
              orderType={orderType}
              minimumOrderAmount={effectiveMinimumOrderAmount}
              deliveryFee={resolvedDeliveryFee}
              deliveryFeeStatus={deliveryFeeStatus}
              onRepickDeliveryAddress={editMode ? undefined : onRepickDeliveryAddress}
              deliveryZoneChoice={offlineZoneChoice.active ? {
                options: offlineZoneChoice.options,
                loading: offlineZoneChoice.loading,
                selectedZoneId: offlineZoneChoice.selectedZoneId,
                onChoose: offlineZoneChoice.choose,
              } : null}
              allowManualDeliveryFee={orderType === 'delivery' && hasDeliveryModule && !hasDeliveryPro}
              manualDeliveryFeeValue={manualDeliveryFee}
              onManualDeliveryFeeChange={editMode ? undefined : value => {manualDeliveryFeeEditedRef.current = true; setManualDeliveryFee(value)}}
              appliedCoupon={appliedCoupon}
              onApplyCoupon={editMode ? undefined : handleApplyCoupon}
              onRemoveCoupon={handleRemoveCoupon}
              couponDiscount={currentCouponDiscountAmount}
              isValidatingCoupon={isValidatingCoupon}
              couponError={couponError}
              loyaltyRedemption={effectiveLoyaltyRedemption}
              loyaltyDiscount={currentLoyaltyDiscountAmount}
              loyaltyRedeemAvailable={hasLoyaltyModule && (loyaltyRedeemAvailable || Boolean(effectiveLoyaltyRedemption))}
              loyaltyRedeemLoading={hasLoyaltyModule && isLoadingLoyalty}
              loyaltyRedeemDisabledReason={hasLoyaltyModule ? loyaltyRedeemDisabledReason : null}
              loyaltyRedeemablePoints={hasLoyaltyModule ? maxLoyaltyRedeemablePoints : 0}
              loyaltyRedeemableAmount={hasLoyaltyModule ? maxLoyaltyRedeemableAmount : 0}
              onOpenLoyaltyRedeem={
                !editMode && hasLoyaltyModule ? handleOpenLoyaltyRedeem : undefined
              }
              onRemoveLoyaltyRedemption={hasLoyaltyModule ? handleRemoveLoyaltyRedemption : undefined}
              offerDiscountAmount={offerDiscountAmount}
              matchedOfferNames={matchedOfferNames}
              onAddManualItem={handleAddManualItem}
              onLinePriceChange={handleLinePriceChange}
              ghostModeFeatureEnabled={ghostModeFeatureEnabled}
              ghostModeArmed={ghostModeArmed}
              />
            </div>
          </div>
        </div>
      </LiquidGlassModal>

      {/* Menu Item Customization Modal */}
      {isOpen && selectedMenuItem && (
        <MenuItemModal
          isOpen={!!selectedMenuItem}
          menuItem={selectedMenuItem}
          orderType={orderType}
          onClose={() => {
            setSelectedMenuItem(null);
            setEditingCartItem(null); // Clear editing state when modal closes
            refocusMenuSearch();
          }}
          onAddToCart={handleAddToCart}
          isCustomizable={selectedMenuItem.is_customizable || false}
          initialCustomizations={editingCartItem?.customizations || []}
          initialQuantity={editingCartItem?.quantity || 1}
          initialNotes={editingCartItem?.notes || ''}
          isEditMode={!!editingCartItem}
        />
      )}

      {/* Combo Choice Modal */}
      {isOpen && selectedCombo && (
        <ComboChoiceModal
          isOpen={!!selectedCombo}
          combo={selectedCombo}
          orderType={orderType}
          onClose={() => {
            setSelectedCombo(null);
            refocusMenuSearch();
          }}
          onConfirm={handleComboChoiceConfirm}
        />
      )}

      {/* Loyalty Redemption Modal */}
      {isOpen && hasLoyaltyModule && isLoyaltyRedeemModalOpen && loyaltyCustomerId && loyaltySettings && loyaltyCustomer && (
        <LoyaltyRedeemModal
          isOpen={isLoyaltyRedeemModalOpen}
          onClose={() => setIsLoyaltyRedeemModalOpen(false)}
          onRedeem={handleApplyLoyaltyRedemption}
          customerId={loyaltyCustomerId}
          customerName={loyaltyCustomer.customer_name || selectedCustomerName || undefined}
          pointsBalance={loyaltyPointsBalance}
          tier={loyaltyCustomer.tier ?? undefined}
          redemptionRate={loyaltyRedemptionRate}
          minRedemptionPoints={loyaltyMinRedemptionPoints}
          maxRedeemablePoints={maxLoyaltyRedeemablePoints}
        />
      )}

      {/* Payment Modal */}
      {isOpen && (
        <PaymentModal
          isOpen={showPaymentModal}
          onClose={async () => {
            if (admittedCheckoutRef.current && !admittedCheckoutRef.current.confirmed && !await cancelCheckoutPaymentAdmission()) return;
            setSplitTipToRestore(null);
            if (effectiveLoyaltyRedemption && checkoutPhase === 'payment' && !draftPersistence.isPending()) {
              setIsLocalProcessing(true);
              try {
                const released = await bridge.loyalty.releaseRedemption({ orderId: draftPersistence.identity() });
                if (released?.success !== true) throw new Error('LOYALTY_RELEASE_NOT_CONFIRMED');
              } catch {
                toast.error(t('loyalty.redeem.releaseFailed'));
                setIsLocalProcessing(false);
                return;
              }
              setIsLocalProcessing(false);
            }
            setShowPaymentModal(false);
            // PaymentModal also calls onClose after a successful completion.
            // Keep the menu surface suppressed while the parent is opening the
            // receipt prompt; only an actual cancel from the payment phase may
            // return to editing.
            if (checkoutPhase === 'payment') {
              setCheckoutPhase('editing');
            }
          }}
          orderTotal={admittedCheckoutRef.current ? admittedCheckoutRef.current.submission.total + admittedCheckoutRef.current.submission.deliveryFee : finalOrderTotal}
          discountAmount={admittedCheckoutRef.current?.submission.total_discount_amount ?? totalDiscountAmount}
          deliveryFee={resolvedDeliveryFee}
          orderType={orderType}
          minimumOrderAmount={hasDeliveryPro ? (effectiveDeliveryZoneInfo?.zone?.minimumOrderAmount ?? 0) : 0}
          onBeforePayment={admitCheckoutPayment}
          onPaymentAdmissionCancelled={cancelCheckoutPaymentAdmission}
          onPaymentComplete={handlePaymentComplete}
          onSplitPayment={onOrderComplete ? handleSplitPayment : undefined}
          initialTipSelection={splitTipToRestore}
          isProcessing={effectiveProcessing}
          roomChargeContext={roomChargeContext}
          tipStaffOptions={tipStaffOptions}
        />
      )}

      {/* SplitPaymentModal now rendered in OrderDashboard */}

      {/* Customer Info Modal - compact centered overlay */}
      {showCustomerPopover && renderModalPortal(
        <div className="fixed inset-0 z-20050 flex items-center justify-center" onClick={() => setShowCustomerPopover(false)}>
          {/* Heavy blur backdrop */}
          <div className="absolute inset-0 bg-black/50 backdrop-blur-md" />

          {/* Compact glass card */}
          <div
            role="dialog"
            aria-modal="true"
            className="relative w-[340px] rounded-2xl overflow-hidden liquid-glass-modal-shell fixed! top-1/2! left-1/2! -translate-x-1/2! -translate-y-1/2! max-w-[340px]! max-h-fit! animate-none!"
            onClick={(e) => e.stopPropagation()}
          >
            {/* Header */}
            <div className="liquid-glass-modal-header pos-glass-header--plain py-4! px-5!">
              <h3 className="liquid-glass-modal-title text-lg!">
                {t('modals.menu.customerInfo', { defaultValue: 'Customer Info (Optional)' })}
              </h3>
              <button
                onClick={() => setShowCustomerPopover(false)}
                aria-label={t('common.actions.close', { defaultValue: 'Close' })}
                className="liquid-glass-modal-close min-w-11 min-h-11 text-base!"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            {/* Body */}
            <div className="space-y-3">
              {onPickSavedCustomer && (
                <div className="mx-5">
                  <button
                    type="button"
                    data-testid="menu-pick-saved-customer"
                    onClick={() => { setShowCustomerPopover(false); onPickSavedCustomer(); }}
                    className="pos-glass-button min-h-11 w-full rounded-xl px-4 text-sm font-semibold"
                  >
                    {t('modals.menu.findOrCreateCustomer', { defaultValue: 'Find or add a customer' })}
                  </button>
                </div>
              )}
              <div className="pos-glass-form-card mx-5 space-y-3">
                <input
                  type="text"
                  value={pickupCustomerName}
                  onChange={(e) => { pickupCustomerEditedRef.current = true; setPickupCustomerDraft(current => ({ ...current, name: e.target.value })); }}
                  placeholder={t('modals.menu.customerName', { defaultValue: 'Name' })}
                  className="liquid-glass-modal-input pos-glass-field min-h-11 w-full"
                  autoFocus
                />
                <input
                  type="tel"
                  value={pickupCustomerPhone}
                  onChange={(e) => { pickupCustomerEditedRef.current = true; setPickupCustomerDraft(current => ({ ...current, phone: e.target.value })); }}
                  placeholder={t('modals.menu.customerPhone', { defaultValue: 'Phone' })}
                  className="liquid-glass-modal-input pos-glass-field min-h-11 w-full"
                />
                <input
                  type="text"
                  value={pickupCustomerNotes}
                  onChange={(e) => { pickupCustomerEditedRef.current = true; setPickupCustomerDraft(current => ({ ...current, notes: e.target.value })); }}
                  placeholder={t('modals.menu.customerNotes', { defaultValue: 'Notes' })}
                  className="liquid-glass-modal-input pos-glass-field min-h-11 w-full"
                />
              </div>
              <div className="px-6 pb-5 pt-2">
                <button
                  onClick={() => setShowCustomerPopover(false)}
                  className="liquid-glass-modal-button pos-modal-primary w-full"
                >
                  {t('common.actions.save', { defaultValue: 'Save' })}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}

      <LiquidGlassModal
        isOpen={isOpen && legacyCurrency !== null}
        onClose={() => { if (!legacyCurrencyBusy) { setLegacyCurrency(null); setLegacyCurrencyPin(''); } }}
        title={t('modals.menu.legacyCurrency.title')}
        size="sm"
        className="[&_.liquid-glass-modal-header]:border-b-0"
        closeOnBackdrop={false}
        closeDisabled={legacyCurrencyBusy}
      >
        <div className="space-y-4 p-5">
          <p className="liquid-glass-modal-text">{t('modals.menu.legacyCurrency.message', { currency: legacyCurrency?.currency })}</p>
          <label className="pos-glass-form-card block text-sm font-semibold liquid-glass-modal-text-muted">
            {t('modals.menu.legacyCurrency.pin')}
            <input type="password" inputMode="numeric" autoComplete="off" maxLength={8}
              value={legacyCurrencyPin} disabled={legacyCurrencyBusy}
              onChange={event => setLegacyCurrencyPin(event.target.value.replace(/\D/g, ''))}
              className="liquid-glass-modal-input pos-glass-field min-h-11 mt-2 w-full rounded-lg px-3 py-2" />
          </label>
          <AnimatePresence initial={false}>{legacyCurrencyError && <motion.div key="glass-reveal-7" {...revealMotion}><p role="alert" className="text-sm text-red-600 dark:text-red-400">{legacyCurrencyError}</p></motion.div>}</AnimatePresence>
          <div className="flex justify-end gap-3 px-6 pb-5 pt-2">
            <button disabled={legacyCurrencyBusy} onClick={() => { setLegacyCurrency(null); setLegacyCurrencyPin(''); }}
              className="liquid-glass-modal-button rounded-lg px-4 py-2">{t('common.actions.cancel')}</button>
            <button disabled={legacyCurrencyBusy} onClick={() => void confirmLegacyCurrency()}
              className="pos-raised pos-raised--yellow rounded-lg bg-(--pos-s-yellow) px-4 py-2 font-semibold text-gray-950 disabled:opacity-50">
              {t('modals.menu.legacyCurrency.confirm', { currency: legacyCurrency?.currency })}
            </button>
          </div>
        </div>
      </LiquidGlassModal>

      <DiscardEditConfirmation isOpen={discardEditTarget !== null} onClose={() => setDiscardEditTarget(null)}
        onDiscard={() => discardEditTarget === 'order' ? closeOrderHeldEdit(true) : closeRefusedEdit(true)} />
      {confirmationModal}

      {/* Processing Overlay */}
      {isOpen && effectiveProcessing && (
        <div className="fixed inset-0 bg-black/50 backdrop-blur-sm flex items-center justify-center z-1100">
          <div className="pos-glass-form-card p-8!">
            <div className="flex flex-col items-center space-y-4">
              <div className="animate-spin rounded-full h-12 w-12 border-b-2 border-amber-500"></div>
              <p className="text-lg font-medium liquid-glass-modal-text">
                {t('modals.menu.processingOrder')}
              </p>
              <p className="text-sm liquid-glass-modal-text-muted">
                {t('modals.menu.pleaseWait')}
              </p>
            </div>
          </div>
        </div>
      )}
    </>
  );
};
