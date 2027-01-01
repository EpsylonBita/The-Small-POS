import { discountCents, fromCents, toCents } from '@shared/utils/money';
import { formatCurrency } from '../../utils/format';
/**
 * ProductCatalogModal - POS Product Selection Modal for Retail Vertical
 * 
 * A modal version of the ProductCatalog for order flow.
 * Supports barcode scanning and cart functionality.
 */

import React, { useState, useEffect, useRef, useMemo, useCallback } from 'react';
import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import { X, Package, Search, Barcode, Plus, Minus, ShoppingCart, CheckCircle2, Gift } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { useTheme } from '../../contexts/theme-context';
import { useCashierOperationsLocked } from '../../contexts/cashier-gate-context';
import { CouponDialog } from '../menu/MenuCartDialog';
import { useLoyaltyReader } from '../../hooks/useLoyaltyReader';
import { useCartCoupon } from '../../hooks/useCartCoupon';
import { couponEligibilityError, COUPON_ERROR_FALLBACKS } from '../../utils/couponErrors';
import { storeLacksCoupons, useStoreLacks } from '../../services/store-acquisitions';
import { useModules } from '../../contexts/module-context';
import { useProductCatalog } from '../../hooks/useProductCatalog';
import { useDiscountSettings } from '../../hooks/useDiscountSettings';
import { notifyMoneySettingsUnavailable } from '../../utils/checkoutMoneySettings';
import { useDeliveryValidation } from '../../hooks/useDeliveryValidation';
import { useOfflineDeliveryZoneChoice } from '../../hooks/useOfflineDeliveryZoneChoice';
import { OfflineDeliveryZonePicker } from '../menu/OfflineDeliveryZonePicker';
import { useAcquiredModules, MODULE_IDS } from '../../hooks/useAcquiredModules';
import { useOnBarcodeScan, useBarcodeScannerContext } from '../../contexts/barcode-scanner-context';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import {
  PaymentModal,
  type RoomChargeContext,
} from './PaymentModal';
import type { Product, ProductFilters, BarcodeScanResult } from '../../services/ProductCatalogService';
import { RetailSaleError, scannedRetailLine, scaleQuantity, variantBlocked } from '../../utils/retail-sale';
import {
  blockOversellingFromSettings,
  catalogCartStockLine,
  desktopRetailStockVerdict,
  loadUnsyncedRetailQuantities,
  refuseOversell,
  type UnsyncedRetailQuantities,
} from '../../services/retail-stock-guard';
import { useScale } from '../../hooks/useScale';
import toast from 'react-hot-toast';
import type { DeliveryBoundaryValidationResponse } from '../../../shared/types/delivery-validation';
import { getBridge, offEvent, onEvent } from '../../../lib';
import {
  getCachedTerminalCredentials,
  refreshTerminalCredentialCache,
} from '../../services/terminal-credentials';
import {
  canCheckoutWithDeliveryFeeStatus,
  getDeliveryFeeStatus,
  isDeliveryZoneUnchecked,
  resolveDeliveryFee,
  type DeliveryFeeStatus,
} from '../../utils/delivery-fee';
import { CentsMoneyInput } from '../ui/CentsMoneyInput';
import {
  buildSavedAddressQuery,
  extractSavedAddressCoordinates,
  persistGeocodedSavedAddressCoordinates,
  resolveSavedAddressCoordinates,
  savedAddressIdentityKey,
} from '../../utils/saved-address-geolocation';
import { parseSpecialAddressInput } from '../../utils/specialAddress';
import { isLegacyFallbackAddress } from '../../utils/customer-addresses';
import { resolvePersistedCustomerId } from '../../utils/persisted-customer-id';
import {
  isOfferRewardLine,
  mapRewardActionsWithSignatures,
  validateCatalogOffers,
  type OfferRewardLineMetadata,
} from '../../utils/catalog-offers';
import type {
  CatalogOfferEvaluationResult,
  MatchedCatalogOffer,
  OfferEvaluationCartItem,
} from '../../../../../shared/types/catalog-offer';

// Debounce hook for search input
function useDebounce<T>(value: T, delay: number): T {
  const [debouncedValue, setDebouncedValue] = useState<T>(value);

  useEffect(() => {
    const handler = setTimeout(() => {
      setDebouncedValue(value);
    }, delay);

    return () => {
      clearTimeout(handler);
    };
  }, [value, delay]);

  return debouncedValue;
}

// Monotonic per-session line ids are enough: lineId only disambiguates cart
// lines inside the renderer and never leaves it.
let cartLineIdCounter = 0;
const nextCartLineId = (productId: string): string => {
  cartLineIdCounter += 1;
  return `${productId}::${cartLineIdCounter}`;
};

interface CartItem extends Product {
  /** Cart-local line identity. Two scale scans of the same product must stay
      distinct lines, so product.id cannot key the cart. Never sent to the
      server — the order payload keeps the real product UUID fields. */
  lineId: string;
  cartQuantity: number;
  /** Scale-scanned lines (embedded weight/price barcodes) keep their own line
      and never merge with plain adds. */
  scaleScanned?: boolean;
  retail_variant_id?: string;
  is_offer_reward?: boolean;
  auto_added_by_offer?: boolean;
  offer_id?: string;
  offer_name?: string;
  reward_item_id?: string;
  reward_item_category_id?: string | null;
  reward_source_item_id?: string | null;
  reward_source_category_id?: string | null;
  reward_signature?: string;
  originalUnitPrice?: number;
}

interface ProductCatalogModalProps {
  isOpen: boolean;
  onClose: () => void;
  selectedCustomer?: any;
  selectedAddress?: any;
  orderType?: 'pickup' | 'delivery';
  isProcessingOrder?: boolean;
  deliveryZoneInfo?: DeliveryBoundaryValidationResponse | null;
  roomChargeContext?: RoomChargeContext | null;
  /** "Pick the address again" from the zone-not-checked notice. */
  onRepickDeliveryAddress?: () => void;
  onOrderComplete?: (orderData: {
    items: any[];
    subtotal: number;
    total: number;
    customer?: any;
    address?: any;
    orderType?: string;
    notes?: string;
    paymentData?: any;
    manualDiscountMode?: 'percentage';
    manualDiscountValue?: number;
    discountPercentage?: number;
    discountAmount?: number;
    total_discount_amount?: number;
    coupon_id?: string;
    coupon_code?: string;
    coupon_discount_amount?: number;
    deliveryFee?: number;
    deliveryZoneInfo?: DeliveryBoundaryValidationResponse | null;
  }) => Promise<boolean> | boolean;
}

export const ProductCatalogModal: React.FC<ProductCatalogModalProps> = ({
  isOpen,
  onClose,
  selectedCustomer,
  selectedAddress,
  orderType = 'pickup',
  isProcessingOrder = false,
  deliveryZoneInfo,
  roomChargeContext = null,
  onRepickDeliveryAddress,
  onOrderComplete
}) => {
  const { t, i18n } = useTranslation();
  // Retail simulation #116: stock in the till's language with its unit («3,5 kg»), not «3.5 in stock».
  const formatStockQuantity = (product: { quantity: number; soldByMeasure?: boolean; unitOfMeasure?: string | null }) => {
    const amount = new Intl.NumberFormat(i18n?.language || 'el', { maximumFractionDigits: 3 }).format(Number(product.quantity) || 0);
    const unit = product.soldByMeasure && product.unitOfMeasure && product.unitOfMeasure !== 'piece' ? ` ${product.unitOfMeasure}` : '';
    return `${amount}${unit}`;
  };
  const { resolvedTheme } = useTheme();
  const { organizationId: moduleOrgId } = useModules();
  const {
    maxDiscountPercentage: storeMaxDiscountPercentage,
    unavailable: discountCapUnavailable,
    refreshSettings: retryDiscountSettings,
  } = useDiscountSettings();
  // No discount on an assumed cap while the store's cap cannot be read.
  const maxDiscountPercentage = discountCapUnavailable ? 0 : storeMaxDiscountPercentage;
  const { hasModule } = useAcquiredModules();
  const hasDeliveryModule = hasModule(MODULE_IDS.DELIVERY);
  const hasDeliveryZonesModule = hasModule(MODULE_IDS.DELIVERY_ZONES);
  const hasDeliveryPro = hasDeliveryModule && hasDeliveryZonesModule;
  const { state: scannerState } = useBarcodeScannerContext();
  const isDark = resolvedTheme === 'dark';

  const [branchId, setBranchId] = useState<string | null>(null);
  const cashierLocked = useCashierOperationsLocked();
  const cashierLockedRef = useRef(cashierLocked);
  cashierLockedRef.current = cashierLocked;
  const [localOrgId, setLocalOrgId] = useState<string | null>(null);
  const [searchTerm, setSearchTerm] = useState('');
  const [categoryFilter, setCategoryFilter] = useState<string>('all');
  const [barcodeInput, setBarcodeInput] = useState('');
  const [cartItems, setCartItems] = useState<CartItem[]>([]);
  // The cart as of the last change, so a second scan before a re-render
  // checks stock against the first one (retail.block_overselling).
  const cartRef = useRef<CartItem[]>(cartItems);
  cartRef.current = cartItems;
  const commitCart = (next: CartItem[]) => {
    cartRef.current = next;
    setCartItems(next);
  };
  const [variantPicker, setVariantPicker] = useState<Product | null>(null);
  // `retail.block_overselling` (branch pos_configurations row, default false):
  // when on, the shared rule refuses any add or edit beyond the stock left.
  const [blockOverselling, setBlockOverselling] = useState(false);
  const blockOversellingRef = useRef(blockOverselling);
  blockOversellingRef.current = blockOverselling;
  // This till's sales not yet on the server: no snapshot counts them.
  const [unsyncedRetail, setUnsyncedRetail] = useState<UnsyncedRetailQuantities>(() => new Map());
  const unsyncedRetailRef = useRef<UnsyncedRetailQuantities>(unsyncedRetail);
  const [scaleSettings, setScaleSettings] = useState<{ scale_port?: string; scale_baud_rate?: number; scale_protocol?: string }>({});
  const [scaleEnabled, setScaleEnabled] = useState(false);
  const scale = useScale(isOpen && scaleEnabled, scaleSettings);
  const [readingScale, setReadingScale] = useState(false);
  // Raw text drafts for the sold-by-measure quantity inputs, keyed by lineId.
  // Keystrokes only edit the draft; the parsed value commits on blur/Enter.
  const [measuredQuantityDrafts, setMeasuredQuantityDrafts] = useState<Record<string, string>>({});
  const [offerEvaluation, setOfferEvaluation] = useState<CatalogOfferEvaluationResult | null>(null);
  const [checkout, setCheckout] = useState<{
    total: number; discount: number; deliveryFee: number;
    complete: (paymentData: any) => Promise<boolean>;
  } | null>(null);
  const lacksCoupons = useStoreLacks(storeLacksCoupons);
  const [couponOpen, setCouponOpen] = useState(false);
  const [couponInput, setCouponInput] = useState('');
  const subtotalCents = cartItems.reduce((sum, item) => sum + toCents(item.price * item.cartQuantity), 0);
  const subtotal = fromCents(subtotalCents);
  const { cancelCouponValidation, appliedCoupon, handleApplyCoupon, handleRemoveCoupon, couponError, isValidatingCoupon } =
    useCartCoupon(subtotal, branchId);
  React.useLayoutEffect(() => {
    cancelCouponValidation();
  }, [cartItems, isOpen, branchId, lacksCoupons, cancelCouponValidation]);

  const closeCoupon = () => {
    cancelCouponValidation();
    setCouponOpen(false);
    setCouponInput('');
  };
  const { start: startLoyaltyReader } = useLoyaltyReader(false, ({ uid }) => {
    if (!couponOpen || !isOpen || checkout || lacksCoupons || isValidatingCoupon || cashierLockedRef.current) return;
    const code = uid.trim().toUpperCase();
    if (code) {
      setCouponInput(code);
      void handleApplyCoupon(code);
    }
  });
  const couponReason = appliedCoupon && couponEligibilityError(appliedCoupon, subtotal);
  useEffect(() => {
    if (!cartItems.length) {
      setCouponOpen(false);
      if (appliedCoupon) handleRemoveCoupon();
    } else if (couponReason) {
      handleRemoveCoupon();
      toast.error(t(couponReason, COUPON_ERROR_FALLBACKS[couponReason]));
    } else if (appliedCoupon) {
      setCouponOpen(false);
      setCouponInput('');
    }
  }, [appliedCoupon, couponReason, cartItems.length]);
  const [discountPercentage, setDiscountPercentage] = useState<number>(0);
  const [manualDeliveryFee, setManualDeliveryFee] = useState<number>(0);
  const manualDeliveryFeeEditedRef = useRef(false);
  const [manualDeliveryFeeInput, setManualDeliveryFeeInput] = useState('');
  const [localDeliveryZoneInfo, setLocalDeliveryZoneInfo] =
    useState<DeliveryBoundaryValidationResponse | null>(null);
  const [resolvedSelectedAddressCoordinates, setResolvedSelectedAddressCoordinates] =
    useState<{ lat: number; lng: number } | null>(null);
  const [isResolvingSelectedAddressCoordinates, setIsResolvingSelectedAddressCoordinates] =
    useState(false);
  const barcodeInputRef = useRef<HTMLInputElement>(null);
  const {
    validateAddress: validateDeliveryAddress,
    isValidating: isValidatingDeliveryFee,
  } = useDeliveryValidation({ debounceMs: 0 });

  // Debounce search term to avoid excessive API calls (300ms delay)
  const debouncedSearchTerm = useDebounce(searchTerm, 300);
  const bridge = getBridge();
  useEffect(() => {
    if (!isOpen) {
      setVariantPicker(null);
      setCouponOpen(false);
      setCouponInput('');
      return;
    }
    let disposed = false;
    void bridge.settings.getLocal().then((value: any) => {
      if (disposed) return;
      const setting = (group: string, key: string) => value?.[group]?.[key] ?? value?.[`${group}.${key}`];
      const enabled = (value: unknown) => value === true || value === 'true' || value === 1 || value === '1';
      setBlockOverselling(blockOversellingFromSettings(value));
      setScaleEnabled(enabled(setting('scale', 'enabled') ?? setting('hardware', 'scale_enabled')));
      setScaleSettings({
        scale_port: setting('scale', 'port') ?? setting('hardware', 'scale_port'),
        scale_baud_rate: Number(setting('scale', 'baud_rate') ?? setting('hardware', 'scale_baud_rate')) || 9600,
        scale_protocol: setting('scale', 'protocol') ?? setting('hardware', 'scale_protocol'),
      });
    }).catch(() => {});
    return () => { disposed = true; };
  }, [isOpen]);
  useEffect(() => {
    if (!isOpen || orderType !== 'delivery' || hasDeliveryPro) {return}
    manualDeliveryFeeEditedRef.current = false;
    let cancelled = false;
    void bridge.settings.get('delivery', 'delivery_fee').then((value: unknown) => {
      const raw = value && typeof value === 'object' ? (value as { value?: unknown }).value : value;
      if (!cancelled && !manualDeliveryFeeEditedRef.current) {setManualDeliveryFee(Math.max(0, Number(raw) || 0))}
    }).catch(() => {});
    return () => {cancelled = true};
  }, [isOpen, orderType, hasDeliveryPro]);
  const offerValidationRequestIdRef = useRef(0);

  useEffect(() => {
    let disposed = false;

    const hydrateTerminalIdentity = async () => {
      const cached = getCachedTerminalCredentials();
      if (!disposed) {
        setBranchId(cached.branchId || null);
        setLocalOrgId(cached.organizationId || null);
      }

      const refreshed = await refreshTerminalCredentialCache();
      if (!disposed) {
        setBranchId(refreshed.branchId || null);
        setLocalOrgId(refreshed.organizationId || null);
      }
    };

    const handleConfigUpdate = (data: { branch_id?: string; organization_id?: string }) => {
      if (disposed) return;
      if (typeof data?.branch_id === 'string' && data.branch_id.trim()) {
        setBranchId(data.branch_id.trim());
      }
      if (typeof data?.organization_id === 'string' && data.organization_id.trim()) {
        setLocalOrgId(data.organization_id.trim());
      }
    };

    hydrateTerminalIdentity();
    onEvent('terminal-config-updated', handleConfigUpdate);

    return () => {
      disposed = true;
      offEvent('terminal-config-updated', handleConfigUpdate);
    };
  }, []);

  // Use module context organizationId if available, otherwise fall back to cache
  const organizationId = moduleOrgId || localOrgId;

  // Memoize filters to avoid unnecessary re-renders
  const filters: ProductFilters = useMemo(() => ({
    categoryFilter,
    searchTerm: debouncedSearchTerm,
    lowStockOnly: false,
  }), [categoryFilter, debouncedSearchTerm]);

  const {
    products,
    categories,
    isLoading,
    scanBarcode,
  } = useProductCatalog({
    branchId: branchId || '',
    organizationId: organizationId || '',
    filters,
    enableRealtime: true,
  });
  const productsRef = useRef(products);
  productsRef.current = products;

  const refreshUnsyncedRetail = useCallback((force = false) => {
    void loadUnsyncedRetailQuantities({ force }).then(value => {
      unsyncedRetailRef.current = value;
      setUnsyncedRetail(value);
    });
  }, []);
  useEffect(() => {
    if (isOpen) refreshUnsyncedRetail(true);
  }, [isOpen, refreshUnsyncedRetail]);

  /** Latest snapshot stock of a cart line's product or variant; the line's own copy otherwise. */
  const currentStock = useCallback((productId: string, variantId: string | null | undefined, fallback: number) => {
    const product = productsRef.current.find(candidate => candidate.id === productId);
    if (!product) return fallback;
    if (variantId) return product.variants?.find(variant => variant.id === variantId)?.quantity ?? fallback;
    return product.quantity;
  }, []);

  /** The shared overselling rule on one add or edit; shows the block and returns true when refused. */
  const oversold = useCallback((change: {
    productId: string; variantId?: string | null; stock: number | null | undefined; nextQuantity: number;
    editedLineId?: string; previousQuantity?: number; unit?: string | null;
  }, cart: CartItem[] = cartRef.current): boolean => refuseOversell(t, desktopRetailStockVerdict({
    blockOverselling: blockOversellingRef.current,
    productId: change.productId,
    variantId: change.variantId ?? null,
    stock: change.stock,
    nextQuantity: change.nextQuantity,
    editedLineId: change.editedLineId,
    previousQuantity: change.previousQuantity,
    lines: cart.map(catalogCartStockLine),
    unsynced: unsyncedRetailRef.current,
  }), change.unit), [t]);

  // Parents rebuild the address object on every render; the zone check keys
  // on its content so an identical address is never searched again.
  const zoneAddressKey = savedAddressIdentityKey(selectedAddress);
  const zoneAddressRef = useRef<{ key: string; address: any }>({ key: zoneAddressKey, address: selectedAddress });
  if (zoneAddressRef.current.key !== zoneAddressKey) {
    zoneAddressRef.current = { key: zoneAddressKey, address: selectedAddress };
  }
  const zoneSelectedAddress = zoneAddressRef.current.address;
  // A caller's "not checked" verdict does not stop this modal from
  // geolocating the address and checking the zone itself.
  const isProvidedZoneInfoUsable = Boolean(deliveryZoneInfo) && !isDeliveryZoneUnchecked(deliveryZoneInfo);
  // The store's zones, local-first: offline this is the till's cached list.
  const loadStoreDeliveryZones = useCallback(async (preferredBranchId: string | null) => {
    const resolvedBranchId = preferredBranchId || getCachedTerminalCredentials().branchId;
    if (!resolvedBranchId) {
      return [];
    }
    return bridge.branchData.getDeliveryZones({ branch_id: resolvedBranchId });
  }, [bridge.branchData]);
  // Offline week Ω6β, as in the menu: offline, an address that cannot be
  // located (Google point older than 28 days, or none) gets its zone from the
  // cashier. Never fee 0 without that choice; never the expired point.
  const offlineZoneChoice = useOfflineDeliveryZoneChoice({
    enabled: isOpen && orderType === 'delivery' && hasDeliveryPro,
    address: zoneSelectedAddress,
    addressKey: zoneAddressKey,
    located: Boolean(resolvedSelectedAddressCoordinates ?? extractSavedAddressCoordinates(zoneSelectedAddress)),
    resolving: isResolvingSelectedAddressCoordinates,
    providedZoneUsable: isProvidedZoneInfoUsable,
    branchId,
    loadZones: loadStoreDeliveryZones,
  });

  // Re-runs when the connection changes (offlineZoneChoice.offline): offline
  // the address is never searched, so once the connection returns it is
  // located online again.
  useEffect(() => {
    let cancelled = false;

    const resolveCoordinates = async () => {
      // Geolocation only serves the zone check (a billable lookup).
      if (!isOpen || orderType !== 'delivery' || !zoneSelectedAddress || !hasDeliveryPro) {
        setResolvedSelectedAddressCoordinates(null);
        setIsResolvingSelectedAddressCoordinates(false);
        return;
      }

      const existingCoordinates = extractSavedAddressCoordinates(zoneSelectedAddress);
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
          branchId || refreshed.branchId || getCachedTerminalCredentials().branchId || undefined
        );

        if (cancelled) {
          return;
        }

        if (!resolved?.coordinates) {
          setResolvedSelectedAddressCoordinates(null);
          return;
        }

        setResolvedSelectedAddressCoordinates(resolved.coordinates);

        // Only a point accepted by the area rule is written back.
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
          console.warn('[ProductCatalogModal] Failed to persist resolved address coordinates:', error);
        }
      } catch (error) {
        if (!cancelled) {
          console.warn('[ProductCatalogModal] Failed to resolve saved address coordinates:', error);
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
  }, [branchId, bridge.customers, hasDeliveryPro, isOpen, offlineZoneChoice.offline, orderType, selectedCustomer?.id, zoneSelectedAddress]);

  useEffect(() => {
    if (!hasDeliveryPro) {
      setLocalDeliveryZoneInfo(null);
      return;
    }
    if (!isOpen || orderType !== 'delivery') {
      setLocalDeliveryZoneInfo(null);
      return;
    }

    if (isProvidedZoneInfoUsable) {
      setLocalDeliveryZoneInfo(null);
      return;
    }

      const exactCoordinates =
        resolvedSelectedAddressCoordinates || extractSavedAddressCoordinates(zoneSelectedAddress);

      if (!exactCoordinates) {
        setLocalDeliveryZoneInfo(null);
        return;
      }

    let cancelled = false;

      const validate = async () => {
        try {
          const result = await validateDeliveryAddress(exactCoordinates, 0);
          if (!cancelled) {
            setLocalDeliveryZoneInfo(result);
          }
      } catch (error) {
        if (!cancelled) {
          console.error('[ProductCatalogModal] Delivery validation failed:', error);
          setLocalDeliveryZoneInfo(null);
        }
      }
    };

    void validate();

    return () => {
      cancelled = true;
    };
  }, [hasDeliveryPro, isOpen, isProvidedZoneInfoUsable, orderType, resolvedSelectedAddressCoordinates, validateDeliveryAddress, zoneSelectedAddress]);

  useEffect(() => {
    if (!hasDeliveryPro) {
      const normalized = Math.max(0, manualDeliveryFee || 0);
      setManualDeliveryFeeInput(normalized > 0 ? normalized.toFixed(2) : '');
      return;
    }

    setManualDeliveryFeeInput('');
  }, [hasDeliveryPro, manualDeliveryFee]);

  // Focus barcode input when modal opens
  useEffect(() => {
    if (isOpen) {
      setTimeout(() => barcodeInputRef.current?.focus(), 100);
    }
  }, [isOpen]);

  useEffect(() => {
    if (isOpen) {
      return
    }

    setManualDeliveryFee(0)
    setManualDeliveryFeeInput('')
    setLocalDeliveryZoneInfo(null)
  }, [isOpen])

  // Age-restricted goods (tobacco, alcohol, …) need a blocking staff
  // confirmation before they reach the cart. The minimum age is per product,
  // not per jurisdiction.
  const passesAgeCheck = useCallback((product: Product): boolean => {
    if (!product.ageRestriction || product.ageRestriction <= 0) {
      return true;
    }
    return window.confirm(
      t('productCatalog.ageRestrictionPrompt', {
        age: product.ageRestriction,
        name: product.name,
        defaultValue: 'Age check: verify the customer is {{age}}+ before selling "{{name}}". Continue?',
      })
    );
  }, [t]);

  // Add to cart function (defined before barcode handlers)
  const addToCart = useCallback((product: Product, retailVariantId: string | null = null) => {
    if (cashierLockedRef.current) return;
    if (!retailVariantId && product.variants?.some(variant => variant.isActive)) {
      setVariantPicker(product);
      return;
    }
    let line: ReturnType<typeof scannedRetailLine>;
    try {
      line = scannedRetailLine({ product, variantId: retailVariantId, embedded: null });
    } catch (error) {
      toast.error(t(`productCatalog.retailReadiness.${error instanceof RetailSaleError ? error.code : 'variantUnavailable'}`));
      return;
    }
    const cart = cartRef.current;
    // Merge only into a plain line for the same product at its default
    // price: scale-scanned and price-overridden lines always stay distinct.
    const existing = cart.find(item =>
      item.id === product.id
      && (item.retail_variant_id ?? null) === retailVariantId
      && item.is_offer_reward !== true
      && item.scaleScanned !== true
      && item.originalUnitPrice === undefined
    );
    // The line's stock is the variant's for a variant (variantProduct), else the product's.
    if (oversold({
      productId: product.id, variantId: retailVariantId, stock: line.quantity,
      nextQuantity: (existing?.cartQuantity ?? 0) + line.cartQuantity,
      editedLineId: existing?.lineId, previousQuantity: existing?.cartQuantity, unit: product.unitOfMeasure,
    })) return;
    if (!passesAgeCheck(product)) {
      return;
    }
    const lineId = nextCartLineId(product.id);
    commitCart(existing
      ? cart.map(item =>
          item.lineId === existing.lineId
            ? { ...item, cartQuantity: item.cartQuantity + 1 }
            : item
        )
      : [...cart, { ...line, lineId }]);
    setVariantPicker(null);
    refreshUnsyncedRetail();
  }, [passesAgeCheck, oversold, refreshUnsyncedRetail, t]);

  // Add a scanned product, applying scale/embedded-value data: a weight label
  // sets the line quantity; a price label derives the measured quantity and
  // fixes the line total. Non-scale scans behave
  // like a normal add.
  const addScannedToCart = useCallback((scan: BarcodeScanResult) => {
    if (cashierLockedRef.current) return;
    const { product, embedded, variantId } = scan;
    if (!embedded) {
      addToCart(product, variantId);
      return;
    }
    let line: ReturnType<typeof scannedRetailLine>;
    try {
      line = scannedRetailLine(scan);
    } catch (error) {
      toast.error(t(`productCatalog.retailReadiness.${error instanceof RetailSaleError ? error.code : 'invalidScaleLabel'}`));
      return;
    }
    // A scale label is refused whole: its printed amount is never cut down.
    if (oversold({
      productId: product.id, variantId: line.retail_variant_id ?? null, stock: line.quantity,
      nextQuantity: line.cartQuantity, unit: product.unitOfMeasure,
    })) return;
    if (!passesAgeCheck(product)) {
      return;
    }
    const lineId = nextCartLineId(product.id);
    commitCart([...cartRef.current, { ...line, lineId }]);
    refreshUnsyncedRetail();
  }, [addToCart, passesAgeCheck, oversold, refreshUnsyncedRetail, t]);

  // Handle barcode scan from input field
  const handleBarcodeScan = async (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === 'Enter' && barcodeInput.trim()) {
      const scan = await scanBarcode(barcodeInput.trim());
      if (scan) {
        addScannedToCart(scan);
      }
      setBarcodeInput('');
    }
  };

  // Handle global barcode scanner (USB barcode scanner support)
  const handleGlobalBarcodeScan = useCallback(async (barcode: string) => {
    if (!isOpen || checkout || cashierLockedRef.current) return;

    if (couponOpen) {
      const code = barcode.trim().toUpperCase();
      if (code && !isValidatingCoupon) {
        setCouponInput(code);
        await handleApplyCoupon(code);
      }
      return;
    }
    console.log('[ProductCatalogModal] Received barcode scan:', barcode);
    const scan = await scanBarcode(barcode);
    if (cashierLockedRef.current) return;
    if (scan) {
      addScannedToCart(scan);
      // Also update the input field to show what was scanned
      setBarcodeInput(barcode);
      setTimeout(() => setBarcodeInput(''), 1000); // Clear after 1 second
    }
  }, [isOpen, checkout, scanBarcode, addScannedToCart, couponOpen, isValidatingCoupon, handleApplyCoupon]);

  // Subscribe to global barcode scanner events
  useOnBarcodeScan(handleGlobalBarcodeScan, [isOpen, checkout, scanBarcode, addScannedToCart, couponOpen, isValidatingCoupon, handleApplyCoupon]);

  const updateCartQuantity = (lineId: string, delta: number) => {
    const cart = cartRef.current;
    const line = cart.find(item => item.lineId === lineId && item.is_offer_reward !== true);
    if (!line) return;
    const nextQuantity = Math.max(0, line.cartQuantity + delta);
    if (delta > 0 && oversold({
      productId: line.id, variantId: line.retail_variant_id ?? null,
      stock: currentStock(line.id, line.retail_variant_id, line.quantity), nextQuantity,
      editedLineId: lineId, previousQuantity: line.cartQuantity, unit: line.unitOfMeasure,
    })) return;
    commitCart(cart
      .map(item => item.lineId === lineId ? { ...item, cartQuantity: nextQuantity } : item)
      .filter(item => item.cartQuantity > 0));
  };

  const clearMeasuredQuantityDraft = (lineId: string) => {
    setMeasuredQuantityDrafts(prev => {
      if (!(lineId in prev)) {
        return prev;
      }
      const next = { ...prev };
      delete next[lineId];
      return next;
    });
  };

  // Weighed/measured goods (sold_by_measure) take a typed decimal quantity
  // (e.g. 0.35 kg) instead of +/- stepping. Commit runs on blur/Enter only:
  // transient keystrokes like '0' or '1.' must never delete the line or snap
  // the value mid-edit. An unparsable/non-positive draft reverts to the
  // line's current quantity.
  const commitMeasuredQuantity = (lineId: string, rawValue: string) => {
    clearMeasuredQuantityDraft(lineId);
    const parsed = parseFloat(rawValue.replace(',', '.'));
    if (!Number.isFinite(parsed) || parsed <= 0) {
      return;
    }
    const quantity = Math.max(0.001, Math.round(parsed * 1000) / 1000);
    const cart = cartRef.current;
    const line = cart.find(item => item.lineId === lineId && item.is_offer_reward !== true);
    if (!line) return;
    if (oversold({
      productId: line.id, variantId: line.retail_variant_id ?? null,
      stock: currentStock(line.id, line.retail_variant_id, line.quantity), nextQuantity: quantity,
      editedLineId: lineId, previousQuantity: line.cartQuantity, unit: line.unitOfMeasure,
    })) return;
    commitCart(cart.map(item =>
      item.lineId === lineId
        ? { ...item, price: item.originalUnitPrice ?? item.price, originalUnitPrice: undefined, cartQuantity: quantity }
        : item
    ));
  };

  const readScaleIntoLine = async (item: CartItem) => {
    if (cashierLockedRef.current || readingScale) return;
    setReadingScale(true);
    try {
      const reading = await scale.readWeight();
      const quantity = scaleQuantity(reading, item.unitOfMeasure);
      if (!cashierLockedRef.current) commitMeasuredQuantity(item.lineId, String(quantity));
    } catch {
      toast.error(t('productCatalog.retailReadiness.scaleNotReady'));
    } finally { setReadingScale(false); }
  };

  const removeFromCart = (lineId: string) => {
    clearMeasuredQuantityDraft(lineId);
    setCartItems(prev => prev.filter(item => item.lineId !== lineId && item.is_offer_reward !== true));
  };

  const paidCartItems = useMemo(
    () => cartItems.filter((item) => !isOfferRewardLine(item)),
    [cartItems],
  );
  const offerValidationItems = useMemo<OfferEvaluationCartItem[]>(
    () =>
      paidCartItems.flatMap((item) => {
        if (typeof item.id !== 'string' || !item.id.trim()) {
          return [];
        }

        // Measured/weighed goods do not participate in catalog offers. The
        // server schema (pos/offers/_shared.ts) requires an integer
        // quantity >= 1: one fractional line would 400 the whole evaluation
        // (clearing ALL offers), and inflating a sub-1 quantity would
        // discount from the wrong base. Drop such lines from the payload.
        const quantity = item.cartQuantity || 0;
        if (!Number.isInteger(quantity) || quantity < 1) {
          return [];
        }

        return [{
          item_id: item.id,
          quantity,
          unit_price: Math.max(0, item.price || 0),
          category_id: item.categoryId ?? null,
        }];
      }),
    [paidCartItems],
  );
  const offerValidationSignature = useMemo(
    () => JSON.stringify(offerValidationItems),
    [offerValidationItems],
  );

  const createRewardCartLine = useCallback((
    action: CatalogOfferEvaluationResult['reward_actions'][number],
    signature: string,
  ): CartItem & OfferRewardLineMetadata => ({
    id: `offer-reward-${signature}`,
    // Signatures are unique per reward occurrence, so they double as lineId.
    lineId: `offer-reward-${signature}`,
    organizationId: organizationId || '',
    branchId: branchId || '',
    sku: '',
    barcode: null,
    name: action.item_name,
    description: null,
    categoryId: action.category_id ?? null,
    categoryName: null,
    price: 0,
    cost: null,
    quantity: 0,
    lowStockThreshold: 0,
    isActive: true,
    imageUrl: null,
    wholesalePrice: null,
    memberPrice: null,
    minWholesaleQuantity: null,
    vatCategoryCode: null,
    priceIncludesVat: null,
    taxExemptionReason: null,
    unitOfMeasure: 'piece',
    soldByMeasure: false,
    pluCode: null,
    ageRestriction: null,
    depositAmount: null,
    brand: null,
    preferredSupplierId: null,
    preferredSupplierName: null,
    createdAt: new Date(0).toISOString(),
    updatedAt: new Date(0).toISOString(),
    cartQuantity: Math.max(1, action.quantity || 1),
    originalUnitPrice: action.unit_price,
    is_offer_reward: true,
    auto_added_by_offer: true,
    offer_id: action.offer_id,
    offer_name: action.offer_name,
    reward_item_id: action.item_id,
    reward_item_category_id: action.category_id ?? null,
    reward_source_item_id: action.source_item_id ?? null,
    reward_source_category_id: action.source_category_id ?? null,
    reward_signature: signature,
  }), [branchId, organizationId]);

  useEffect(() => {
    if (!isOpen) {
      return;
    }

    const requestId = offerValidationRequestIdRef.current + 1;
    offerValidationRequestIdRef.current = requestId;

    if (offerValidationItems.length === 0) {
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
          catalogType: 'product',
          cartItems: offerValidationItems,
        });

        if (cancelled || offerValidationRequestIdRef.current !== requestId) {
          return;
        }

        const rewardLines = mapRewardActionsWithSignatures(evaluation?.reward_actions ?? []).map(
          ({ action, signature }) => createRewardCartLine(action, signature),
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
        console.error('[ProductCatalogModal] Failed to validate catalog offers:', error);
        setOfferEvaluation(null);
        setCartItems((prev) => prev.filter((item) => !isOfferRewardLine(item)));
      }
    };

    void syncOffers();

    return () => {
      cancelled = true;
    };
  }, [createRewardCartLine, isOpen, offerValidationSignature]);

  const offerDiscountCents = Math.min(subtotalCents, toCents(offerEvaluation?.discount_total ?? 0));
  const manualDiscountCents = discountCents('percentage', discountPercentage, subtotalCents - offerDiscountCents);
  const offerDiscountAmount = fromCents(offerDiscountCents);
  const discountAmount = fromCents(manualDiscountCents);
  const couponCents = appliedCoupon && !couponReason
    ? discountCents(appliedCoupon.discount_type, appliedCoupon.discount_value, subtotalCents - offerDiscountCents - manualDiscountCents)
    : 0;
  const combinedDiscount = fromCents(offerDiscountCents + manualDiscountCents + couponCents);
  const effectiveDeliveryZoneInfo = offlineZoneChoice.active
    ? offlineZoneChoice.zoneInfo
    : isProvidedZoneInfoUsable
      ? deliveryZoneInfo
      : localDeliveryZoneInfo || deliveryZoneInfo || null;
  const exactDeliveryCoordinates =
    resolvedSelectedAddressCoordinates || extractSavedAddressCoordinates(zoneSelectedAddress);
  const deliveryValidationTarget =
    exactDeliveryCoordinates || buildSavedAddressQuery(zoneSelectedAddress) || null;
  const hasExactDeliveryCoordinates = !!exactDeliveryCoordinates;
  const isSpecialDeliveryAddress = parseSpecialAddressInput(
    String(zoneSelectedAddress?.street_address || zoneSelectedAddress?.street || '')
  ).shouldSkipZoneValidation;
  // An address without a usable point (and no geolocation match) is "zone
  // not checked": the sale proceeds with a notice, never as out of zone.
  const deliveryFeeStatus: DeliveryFeeStatus =
      orderType !== 'delivery'
        ? 'resolved'
        : !hasDeliveryPro
          ? 'resolved'
          : offlineZoneChoice.active
            ? (offlineZoneChoice.zoneInfo ? 'resolved' : 'requires_zone_choice')
          : !deliveryValidationTarget
            ? 'requires_selection'
            : isProvidedZoneInfoUsable
              ? getDeliveryFeeStatus(orderType, effectiveDeliveryZoneInfo, false)
              : isSpecialDeliveryAddress
                ? 'resolved'
                : !hasExactDeliveryCoordinates
                  ? (isResolvingSelectedAddressCoordinates ? 'loading' : 'not_checked')
                  : getDeliveryFeeStatus(orderType, effectiveDeliveryZoneInfo, isValidatingDeliveryFee || isResolvingSelectedAddressCoordinates);
  const deliveryFee =
    orderType !== 'delivery'
      ? 0
      : hasDeliveryPro
        ? (deliveryFeeStatus === 'resolved' ? resolveDeliveryFee(effectiveDeliveryZoneInfo) : 0)
        : Math.max(0, manualDeliveryFee);
  const netGoodsCents = subtotalCents - offerDiscountCents - manualDiscountCents - couponCents;
  const subtotalAfterDiscount = fromCents(netGoodsCents);
  // Returnable-container deposits (bottles, crates, cylinders) are a
  // pass-through charge, not a discountable good: summed from cart lines,
  // added post-discount like a fee, and itemised as their own lines at
  // checkout. Reward lines never carry a deposit.
  const depositCents = cartItems.reduce(
    (sum, item) => sum + (isOfferRewardLine(item) ? 0 : toCents((item.depositAmount ?? 0) * item.cartQuantity)),
    0,
  );
  const depositTotal = fromCents(depositCents);
  const total = fromCents(netGoodsCents + toCents(deliveryFee) + depositCents);
  const matchedOfferNames: string[] = Array.from(
    new Set(
      (offerEvaluation?.matched_offers ?? [])
        .map((offer: MatchedCatalogOffer) => offer.offer_name)
        .filter((offerName): offerName is string => typeof offerName === 'string' && offerName.trim().length > 0),
    ),
  );
  const deliveryFeeText =
    deliveryFeeStatus === 'resolved'
      ? formatCurrency(deliveryFee)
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

  const handleCheckout = async () => {
    closeCoupon();
    if (appliedCoupon) {
      const reason = couponEligibilityError(appliedCoupon, subtotal);
      if (reason) {
        handleRemoveCoupon();
        toast.error(t(reason, COUPON_ERROR_FALLBACKS[reason]));
        return;
      }
    }
    if (cartItems.length === 0) return;

    // Item H (fix review 30/09/2026): the store's discount cap could not be
    // read. Checkout is paused with "Try again" rather than capping a
    // discount on an assumed value.
    if (discountCapUnavailable) {
      notifyMoneySettingsUnavailable(t, retryDiscountSettings);
      return;
    }

    if (orderType === 'delivery' && hasDeliveryPro && offlineZoneChoice.active && !offlineZoneChoice.zoneInfo) {
      toast.error(t('menu.cart.offlineZoneChoiceRequired'));
      return;
    }

    // Final stock check with fresh unsynced sales: a sale on this till since
    // the cart was built may have taken the last unit.
    if (blockOversellingRef.current) {
      const unsynced = await loadUnsyncedRetailQuantities({ force: true });
      unsyncedRetailRef.current = unsynced;
      setUnsyncedRetail(unsynced);
      const cart = cartRef.current;
      for (const item of cart) {
        if (isOfferRewardLine(item)) continue;
        if (oversold({
          productId: item.id, variantId: item.retail_variant_id ?? null,
          stock: currentStock(item.id, item.retail_variant_id, item.quantity), nextQuantity: item.cartQuantity,
          editedLineId: item.lineId, unit: item.unitOfMeasure,
        }, cart)) return;
      }
    }

    if (orderType === 'delivery' && hasDeliveryPro && !canCheckoutWithDeliveryFeeStatus(deliveryFeeStatus)) {
        if (!deliveryValidationTarget || !hasExactDeliveryCoordinates) {
          return;
        }

      try {
        const result = await validateDeliveryAddress(exactDeliveryCoordinates, subtotalAfterDiscount);
        setLocalDeliveryZoneInfo(result);
        if (!canCheckoutWithDeliveryFeeStatus(getDeliveryFeeStatus(orderType, result, false))) {
          return;
        }
      } catch (error) {
        console.error('[ProductCatalogModal] Failed to validate delivery fee before checkout:', error);
        return;
      }
    }

    if (appliedCoupon && couponCents === 0) {
      handleRemoveCoupon();
      toast(t('menu.cart.couponUnused', 'The coupon saved nothing. Keep it for another sale.'));
    }
    // The payment sheet and its completion must use the same accepted cart.
    setCheckout({ total, discount: combinedDiscount, deliveryFee, complete: handlePaymentComplete });
  };

  const handlePaymentComplete = async (paymentData: any): Promise<boolean> => {
    const productLines = cartItems.map(item => {
      // Offer-reward lines carry a synthetic 'offer-reward-*' id; the granted
      // product's real UUID lives in reward_item_id and must be what reaches
      // menu_item_id, or hasValidSyncedPosMenuItemId rejects the whole order.
      const itemId = item.is_offer_reward && item.reward_item_id ? item.reward_item_id : item.id;
      return {
        id: itemId,
        menu_item_id: itemId,
        product_id: itemId,
        // Explicit retail identity: the native menu-cache admission skips
        // retail lines (the server owns their org/branch validation).
        retail_product_id: itemId,
        retail_variant_id: item.retail_variant_id ?? null,
        product_name: item.name,
        name: item.name,
        quantity: item.cartQuantity,
        price: item.price,
        original_unit_price: item.originalUnitPrice,
        // Per-product Greek VAT category — the fiscal pipeline falls back to
        // the org default when null, so 6%/13% goods must carry their code.
        vat_class: item.vatClass ?? 'standard',
        vat_category_code: item.vatCategoryCode ?? null,
        price_includes_vat: item.priceIncludesVat ?? null,
        tax_exemption_reason: item.taxExemptionReason ?? null,
        customizations: null
      };
    });
    // Returnable-container deposit lines — one manual line per deposit-bearing
    // product, itemised on the receipt. is_manual + null menu_item_id so they
    // pass the synced-item gate and the sanitizer, and inherit the product's
    // VAT category. Generic for any retail store's deposit scheme.
    const depositLines = cartItems
      .filter(item => !isOfferRewardLine(item) && (item.depositAmount ?? 0) > 0)
      .map(item => ({
        id: 'manual',
        menu_item_id: null,
        product_id: null,
        is_manual: true,
        line_role: 'deposit',
        product_name: t('productCatalog.depositLineName', { name: item.name, defaultValue: 'Deposit — {{name}}' }),
        name: t('productCatalog.depositLineName', { name: item.name, defaultValue: 'Deposit — {{name}}' }),
        quantity: item.cartQuantity,
        price: item.depositAmount ?? 0,
        vat_class: item.vatClass ?? 'standard',
        vat_category_code: item.vatCategoryCode ?? null,
        price_includes_vat: item.priceIncludesVat ?? null,
        tax_exemption_reason: item.taxExemptionReason ?? null,
        customizations: null,
      }));
    const completionResult = await onOrderComplete?.({
      items: [...productLines, ...depositLines],
      // Both amounts include deposits; delivery and tips are applied by the order flow.
      subtotal: fromCents(subtotalCents + depositCents),
      total: fromCents(netGoodsCents + depositCents),
      customer: selectedCustomer,
      address: selectedAddress,
      orderType,
      paymentData,
      discountPercentage,
      manualDiscountMode: 'percentage',
      manualDiscountValue: discountPercentage,
      discountAmount,
      total_discount_amount: combinedDiscount,
      ...(appliedCoupon && couponCents > 0 ? {
        coupon_id: appliedCoupon.id,
        coupon_code: appliedCoupon.code,
        coupon_discount_amount: fromCents(couponCents),
      } : {}),
      deliveryFee,
      deliveryZoneInfo: effectiveDeliveryZoneInfo,
    });

    // A false completion means createOrder never persisted the order (timeout,
    // offline fallback also failed). Keep the cart and the payment modal open
    // so staff can retry without re-keying the order.
    if (completionResult === false) {
      return false;
    }

    setCheckout(null);
    handleRemoveCoupon();
    setCartItems([]);
    setMeasuredQuantityDrafts({});
    setOfferEvaluation(null);
    setDiscountPercentage(0);
    setManualDeliveryFee(0);
    setManualDeliveryFeeInput('');
    setLocalDeliveryZoneInfo(null);
    return true;
  };

  // Presentation only: reveal conditional blocks without animating cart-line updates (founder 11/11/2026).
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  if (!isOpen) return null;

  return (
    <>
      <LiquidGlassModal
        isOpen={isOpen}
        onClose={onClose}
        title={t('productCatalog.title', 'Product Catalog')}
        className="max-w-[95vw]! w-[1400px]! h-[90vh]! [&>.liquid-glass-modal-header]:border-b-0!"
      >
        <div className="flex h-full gap-4">
          {/* Left: Product Grid */}
          <div className="flex-1 flex flex-col min-w-0">
            {/* Search and Filters */}
            <div className="pos-glass-form-card flex gap-2 mb-3">
              <div className="relative flex-1">
                <Barcode className={`absolute left-3 top-1/2 -translate-y-1/2 w-4 h-4 transition-colors ${
                  scannerState.isScanning ? 'text-green-400 animate-pulse' : 'liquid-glass-modal-text-muted'
                }`} />
                <input
                  ref={barcodeInputRef}
                  type="text"
                  value={barcodeInput}
                  onChange={(e) => setBarcodeInput(e.target.value)}
                  onKeyDown={handleBarcodeScan}
                  placeholder={scannerState.isScanning
                    ? t('productCatalog.scanning', 'Scanning...')
                    : t('productCatalog.scanBarcode', 'Scan barcode or enter SKU...')}
                  className={`liquid-glass-modal-input pos-glass-field min-h-touch w-full pl-10 pr-4 py-2 rounded-2xl transition-colors ${
                    scannerState.isScanning
                      ? 'border-green-600! ring-1 ring-(--pos-s-border)'
                      : ''
                  }`}
                />
                {/* Scanner status indicator */}
                {scannerState.scanCount > 0 && (
                  <div className="absolute right-3 top-1/2 -translate-y-1/2 text-xs liquid-glass-modal-text-muted">
                    {t('productCatalog.scansCount', '{{count}} scans', { count: scannerState.scanCount })}
                  </div>
                )}
              </div>
              <div className="relative">
                <Search className="absolute left-3 top-1/2 -translate-y-1/2 w-4 h-4 liquid-glass-modal-text-muted" />
                <input
                  type="text"
                  value={searchTerm}
                  onChange={(e) => setSearchTerm(e.target.value)}
                  placeholder={t('productCatalog.search', 'Search products...')}
                  className="liquid-glass-modal-input pos-glass-field min-h-touch w-48 pl-10 pr-4 py-2 rounded-2xl"
                />
              </div>
            </div>
            {/* Category Tabs */}
            <div className="pos-scroll-row mb-4 gap-2">
              <button
                onClick={() => setCategoryFilter('all')}
                className={`min-h-touch px-4 py-2 rounded-2xl whitespace-nowrap transition-colors duration-150 ${
                  categoryFilter === 'all'
                    ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border border-(--pos-s-sel-bg)'
                    : 'pos-glass-field liquid-glass-modal-text'
                }`}
              >
                {t('productCatalog.allProducts', 'All Products')}
              </button>
              {categories.map(cat => (
                <button
                  key={cat.id}
                  onClick={() => setCategoryFilter(cat.id)}
                  className={`min-h-touch px-4 py-2 rounded-2xl whitespace-nowrap transition-colors duration-150 ${
                    categoryFilter === cat.id
                      ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border border-(--pos-s-sel-bg)'
                      : 'pos-glass-field liquid-glass-modal-text'
                  }`}
                >
                  {cat.name}
                </button>
              ))}
            </div>
            {/* Product Grid */}
            <div className="flex-1 overflow-y-auto scrollbar-hide">
              <AnimatePresence initial={false}>
                {isLoading ? (
                  <div className="flex items-center justify-center h-full">
                    <div className="animate-spin rounded-full h-8 w-8 border-b-2 border-(--pos-s-muted)"></div>
                  </div>
                ) : products.length === 0 ? (
                  <motion.div key="catalog-no-products" {...revealMotion} className="flex flex-col items-center justify-center h-full liquid-glass-modal-text-muted">
                    <Package className="w-16 h-16 mb-4" />
                    <p>{t('productCatalog.noProducts', 'No products found')}</p>
                  </motion.div>
                ) : (
                  <motion.div key="catalog-results" {...revealMotion} className="grid grid-cols-2 md:grid-cols-3 lg:grid-cols-4 gap-3">
                    {products.map(product => (
                      <button
                        key={product.id}
                        onClick={() => addToCart(product)}
                        className="pos-glass-tap-card min-h-touch p-4 rounded-2xl border-(--pos-s-border)! text-left liquid-glass-modal-text"
                      >
                        <div className="flex items-start justify-between mb-2">
                          <Package className="w-8 h-8 liquid-glass-modal-text-muted" />
                          {/* Retail simulation #116: an empty shelf reads «Εξαντλήθηκε», not «Low Stock». */}
                          {product.quantity <= 0 ? (
                            <span className="text-xs px-2 py-0.5 rounded-sm bg-(--pos-s-surface-2) text-(--pos-s-muted)">
                              {t('productCatalog.outOfStock', 'Out of stock')}
                            </span>
                          ) : product.quantity <= product.lowStockThreshold && (
                            <span className="text-xs px-2 py-0.5 rounded-sm bg-(--pos-s-surface-2) text-yellow-800 dark:text-yellow-300">
                              {t('productCatalog.lowStock', 'Low stock')}
                            </span>
                          )}
                        </div>
                        <h3 className="font-medium liquid-glass-modal-text truncate">{product.name}</h3>
                        <p className="text-sm liquid-glass-modal-text-muted truncate">{product.sku}</p>
                        <div className="flex items-center justify-between mt-2">
                          <span className="text-lg font-bold text-green-400">
                            {formatCurrency(product.price)}
                          </span>
                          <span className="text-sm liquid-glass-modal-text-muted">
                            {formatStockQuantity(product)} {t('productCatalog.inStock', 'in stock')}
                          </span>
                        </div>
                      </button>
                    ))}
                  </motion.div>
                )}
              </AnimatePresence>
            </div>
          </div>
          {/* Right: Cart */}
          <div className="pos-glass-form-card w-80 flex min-h-0 flex-col p-4!">
            <div className="flex items-center gap-2 mb-4">
              <ShoppingCart className="w-5 h-5 liquid-glass-modal-text" />
              <h3 className="text-lg font-semibold liquid-glass-modal-text">
                {t('productCatalog.cart', 'Cart')} ({cartItems.length})
              </h3>
            </div>
            {/* Customer Info */}
            <AnimatePresence initial={false}>
              {selectedCustomer && (
                <motion.div {...revealMotion} className="pos-glass-form-card p-3! mb-3">
                  <p className="text-sm liquid-glass-modal-text-muted">{t('productCatalog.customer', 'Customer')}</p>
                  <p className="liquid-glass-modal-text font-medium">{selectedCustomer.name}</p>
                  {selectedCustomer.phone && (
                    <p className="text-sm liquid-glass-modal-text-muted">{selectedCustomer.phone}</p>
                  )}
                </motion.div>
              )}
            </AnimatePresence>
            {/* Cart Items */}
            <div className="flex-1 overflow-y-auto space-y-2 scrollbar-hide">
              <AnimatePresence initial={false}>
                {cartItems.length === 0 ? (
                  <motion.div key="catalog-cart-empty" {...revealMotion} className="text-center liquid-glass-modal-text-muted py-8">
                    {t('productCatalog.emptyCart', 'Cart is empty')}
                  </motion.div>
                ) : (
                  cartItems.map(item => (
                    <div key={item.lineId} className="pos-glass-form-card p-3! shadow-(--pos-s-depth-card)">
                      <div className="flex justify-between items-start mb-2">
                        <div className="flex-1 min-w-0">
                          <span className="liquid-glass-modal-text font-medium truncate block">{item.name}</span>
                          {item.is_offer_reward && (
                            <div className="mt-1 flex items-center gap-1.5">
                              <span className="inline-flex items-center gap-1 rounded-full bg-(--pos-s-surface-2) px-2 py-0.5 text-[11px] font-semibold text-emerald-800 dark:text-emerald-200">
                                <Gift className="w-3 h-3" />
                                {t('menu.cart.autoOfferReward', 'Auto reward')}
                              </span>
                              {item.offer_name && (
                                <span className="text-[11px] liquid-glass-modal-text-muted truncate">{item.offer_name}</span>
                              )}
                            </div>
                          )}
                        </div>
                        {!item.is_offer_reward && (
                          <button
                            onClick={() => removeFromCart(item.lineId)}
                            aria-label={t('common.remove', 'Remove')}
                            className="min-h-touch min-w-touch flex items-center justify-center text-red-400 active:text-red-300 ml-2 transition-transform duration-150 active:scale-95"
                          >
                            <X className="w-4 h-4" />
                          </button>
                        )}
                      </div>
                      <div className="flex items-center justify-between">
                        {item.soldByMeasure && !item.is_offer_reward ? (
                          /* Weighed/measured goods: typed decimal quantity in the
                             product's own unit (kg, L, m …) instead of stepping.
                             Edits a raw text draft; commits on blur/Enter. */
                          <div className="flex items-center gap-2">
                            <input
                              type="text"
                              inputMode="decimal"
                              value={measuredQuantityDrafts[item.lineId] ?? String(item.cartQuantity)}
                              onChange={(e) => {
                                const draft = e.target.value;
                                setMeasuredQuantityDrafts(prev => ({ ...prev, [item.lineId]: draft }));
                              }}
                              onBlur={(e) => commitMeasuredQuantity(item.lineId, e.target.value)}
                              onKeyDown={(e) => {
                                if (e.key === 'Enter') {
                                  e.currentTarget.blur();
                                }
                              }}
                              aria-label={t('productCatalog.measuredQuantity', 'Quantity')}
                              className="liquid-glass-modal-input pos-glass-field min-h-touch w-20 px-2 py-1 rounded-sm text-center focus:outline-hidden"
                            />
                            <span className="liquid-glass-modal-text-muted text-sm">{item.unitOfMeasure}</span>
                            {['kg', 'g', 'lb', 'oz'].includes(item.unitOfMeasure.toLowerCase()) && (
                              <button type="button" disabled={readingScale} onClick={() => void readScaleIntoLine(item)}
                                className="pos-glass-field min-h-touch rounded-2xl px-2 py-1 text-sm disabled:opacity-40">
                                {t('productCatalog.retailReadiness.readScale')}
                              </button>
                            )}
                          </div>
                        ) : (
                        <div className="flex items-center gap-2">
                          <button
                            onClick={() => updateCartQuantity(item.lineId, -1)}
                            disabled={item.is_offer_reward}
                            className="pos-glass-field h-11 w-11 shrink-0 rounded-full flex items-center justify-center disabled:cursor-not-allowed disabled:opacity-40"
                          >
                            <Minus className="w-4 h-4 liquid-glass-modal-text" />
                          </button>
                          <span className="liquid-glass-modal-text w-8 text-center">{item.cartQuantity}</span>
                          <button
                            onClick={() => updateCartQuantity(item.lineId, 1)}
                            disabled={item.is_offer_reward}
                            className="pos-glass-field h-11 w-11 shrink-0 rounded-full flex items-center justify-center disabled:cursor-not-allowed disabled:opacity-40"
                          >
                            <Plus className="w-4 h-4 liquid-glass-modal-text" />
                          </button>
                        </div>
                        )}
                        {item.is_offer_reward ? (
                          <span className="rounded-full bg-(--pos-s-surface-2) px-2 py-1 text-sm font-medium text-emerald-800 dark:text-emerald-200">
                            {t('menu.cart.freeLabel', 'Free')}
                          </span>
                        ) : (
                          <span className="text-green-400 font-medium">
                            {formatCurrency((item.price * item.cartQuantity))}
                          </span>
                        )}
                      </div>
                    </div>
                  ))
                )}
              </AnimatePresence>
            </div>
            {cartItems.length > 0 && (!lacksCoupons || appliedCoupon) && (
              <div className="mt-3 flex items-center justify-between gap-2">
                {appliedCoupon ? (
                  <>
                    <span>{appliedCoupon.code} −{formatCurrency(fromCents(couponCents))}</span>
                    <button type="button" className="pos-service-action min-h-11 min-w-11 active:scale-95" onClick={handleRemoveCoupon}>
                      {t('common.remove', 'Remove')}
                    </button>
                  </>
                ) : (
                  <button type="button" className="pos-service-action min-h-11 min-w-11 active:scale-95" onClick={() => setCouponOpen(true)}>
                    {t('menu.cart.couponButton', 'Coupon')}
                  </button>
                )}
                {couponOpen && !lacksCoupons && (
                  <CouponDialog heading={t('menu.cart.couponButton', 'Coupon')} onClose={closeCoupon} startLoyaltyReader={startLoyaltyReader}
                    couponInput={couponInput} setCouponInput={setCouponInput} onApplyCoupon={handleApplyCoupon}
                    isValidatingCoupon={isValidatingCoupon} couponError={couponError} />
                )}
              </div>
            )}
            {/* Discount */}
            <AnimatePresence initial={false}>
              {cartItems.length > 0 && maxDiscountPercentage > 0 && (
                <motion.div {...revealMotion} className="mt-3 pos-glass-form-card p-3!">
                  <label className="text-xs font-semibold liquid-glass-modal-text-muted block mb-2">
                    {t('productCatalog.discountUpTo', { max: maxDiscountPercentage, defaultValue: 'Discount (up to {{max}}%)' })}
                  </label>
                  <input
                    type="number"
                    min="0"
                    max={maxDiscountPercentage}
                    value={discountPercentage}
                    onChange={(e) => setDiscountPercentage(Math.min(maxDiscountPercentage, Math.max(0, Number(e.target.value))))}
                    className="liquid-glass-modal-input pos-glass-field min-h-touch w-full px-3 py-2 rounded-2xl"
                  />
                </motion.div>
              )}
            </AnimatePresence>
            {/* Totals and checkout stay opaque in both themes. */}
            <div className="mt-3 rounded-2xl bg-(--pos-s-surface) p-3">
              <div>
                <div className="flex justify-between liquid-glass-modal-text-muted mb-1">
                  <span>{t('productCatalog.subtotal', 'Subtotal')}</span>
                  <span>{formatCurrency(subtotal)}</span>
                </div>
                <AnimatePresence initial={false}>
                  {offerDiscountAmount > 0 && (
                    <motion.div {...revealMotion} className="flex justify-between text-emerald-400 mb-1">
                      <span>
                        {matchedOfferNames.length > 0
                          ? t('menu.cart.offerDiscountWithNames', 'Offers ({{names}})', {
                              names: matchedOfferNames.join(', '),
                            })
                          : t('menu.cart.offerDiscount', 'Offers')}
                      </span>
                      <span>-{formatCurrency(offerDiscountAmount)}</span>
                    </motion.div>
                  )}
                </AnimatePresence>
                <AnimatePresence initial={false}>
                  {discountAmount > 0 && (
                    <motion.div {...revealMotion} className="flex justify-between text-red-400 mb-1">
                      <span>{t('productCatalog.discountLabel', 'Discount')}</span>
                      <span>-{formatCurrency(discountAmount)}</span>
                    </motion.div>
                  )}
                </AnimatePresence>
                <AnimatePresence initial={false}>
                  {depositTotal > 0 && (
                    <motion.div {...revealMotion} className="flex justify-between liquid-glass-modal-text-muted mb-1">
                      <span>{t('productCatalog.depositTotal', 'Deposits')}</span>
                      <span>{formatCurrency(depositTotal)}</span>
                    </motion.div>
                  )}
                </AnimatePresence>
                <AnimatePresence initial={false}>
                  {orderType === 'delivery' && hasDeliveryPro && offlineZoneChoice.active && (
                    <motion.div {...revealMotion}>
                      <OfflineDeliveryZonePicker
                        options={offlineZoneChoice.options}
                        loading={offlineZoneChoice.loading}
                        selectedZoneId={offlineZoneChoice.selectedZoneId}
                        onChoose={offlineZoneChoice.choose}
                      />
                    </motion.div>
                  )}
                </AnimatePresence>
                <AnimatePresence initial={false}>
                  {orderType === 'delivery' && hasDeliveryPro && deliveryFeeStatus === 'not_checked' && (
                    <motion.p {...revealMotion}
                      role="status"
                      data-testid="product-catalog-zone-not-checked"
                      className="mb-1 rounded-2xl border border-(--pos-s-warn) bg-(--pos-s-warn-bg) px-2 py-1.5 text-xs text-amber-800 dark:text-amber-200"
                    >
                      {t('menu.cart.deliveryZoneNotCheckedNotice')}
                      {onRepickDeliveryAddress && (
                        <button
                          type="button"
                          onClick={onRepickDeliveryAddress}
                          data-testid="product-catalog-zone-repick"
                          className="pos-glass-field mt-1.5 block min-h-touch rounded-2xl px-3 py-1 text-xs font-semibold liquid-glass-modal-text"
                        >
                          {t('menu.cart.repickDeliveryAddress')}
                        </button>
                      )}
                    </motion.p>
                  )}
                </AnimatePresence>
                <AnimatePresence initial={false}>
                  {orderType === 'delivery' && (
                    <motion.div {...revealMotion} className="flex justify-between liquid-glass-modal-text-muted mb-1">
                      <span>{t('menu.cart.deliveryFee')}</span>
                      {hasDeliveryPro ? (
                        <span>{deliveryFeeText}</span>
                      ) : (
                        <CentsMoneyInput
                          aria-label={t('menu.cart.deliveryFee')}
                          value={manualDeliveryFeeInput}
                          onValueChange={(value, amount) => {
                            manualDeliveryFeeEditedRef.current = true;
                            setManualDeliveryFeeInput(value)
                            setManualDeliveryFee(amount)
                          }}
                          placeholder={t('menu.cart.manualDeliveryFeePlaceholder', '0,00')}
                          className="liquid-glass-modal-input pos-glass-field min-h-touch w-24 rounded-2xl px-2 py-1 text-right focus:outline-hidden focus:ring-2 focus:ring-yellow-400"
                        />
                      )}
                    </motion.div>
                  )}
                </AnimatePresence>
                <div className="flex justify-between liquid-glass-modal-text text-xl font-bold mt-2">
                  <span>{t('productCatalog.total', 'Total')}</span>
                  <span>{formatCurrency(total)}</span>
                </div>
              </div>
              {/* Checkout Button */}
              <button
                onClick={() => void handleCheckout()}
                disabled={
                  cartItems.length === 0 ||
                  isProcessingOrder ||
                  (orderType === 'delivery' && hasDeliveryPro && !canCheckoutWithDeliveryFeeStatus(deliveryFeeStatus))
                }
                className="pos-raised pos-raised--yellow mt-4 w-full py-3 rounded-2xl bg-(--pos-s-yellow) active:bg-yellow-500 disabled:bg-gray-600 disabled:cursor-not-allowed text-black font-semibold flex items-center justify-center gap-2 transition-transform duration-150 active:scale-[0.98] disabled:active:scale-100"
              >
                {/* Founder 02/12: «Ολοκλήρωση», not «Λήξη», and no dollar sign on a euro till. */}
                <CheckCircle2 className="w-5 h-5" aria-hidden />
                {isProcessingOrder 
                  ? t('productCatalog.processing', 'Processing...')
                  : t('productCatalog.checkout', 'Checkout')
                }
              </button>
            </div>
          </div>
        </div>
      </LiquidGlassModal>
      <LiquidGlassModal isOpen={Boolean(variantPicker)} onClose={() => setVariantPicker(null)}
        title={t('productCatalog.retailReadiness.chooseVariant', { name: variantPicker?.name })}
        className="[&>.liquid-glass-modal-header]:border-b-0!">
        <div className="flex flex-col gap-2">
          {variantPicker?.variants?.filter(variant => variant.isActive).map(variant => (
            <button key={variant.id} type="button"
              disabled={variantBlocked(variant, blockOverselling, {
                productId: variantPicker.id, lines: cartItems.map(catalogCartStockLine), unsynced: unsyncedRetail,
              })}
              onClick={() => addToCart(variantPicker, variant.id)}
              className="pos-glass-tap-card min-h-touch rounded-2xl p-3 text-left liquid-glass-modal-text disabled:opacity-40">
              <span>{variant.name} · {formatCurrency(variantPicker.price + variant.priceAdjustment)}</span>
              <span className="block text-sm liquid-glass-modal-text-muted">{t('productCatalog.retailReadiness.stock', { quantity: variant.quantity })}</span>
            </button>
          ))}
        </div>
      </LiquidGlassModal>
      {/* Payment Modal */}
      <PaymentModal
        isOpen={!!checkout}
        onClose={() => setCheckout(null)}
        orderTotal={checkout?.total ?? total}
        discountAmount={checkout?.discount ?? combinedDiscount}
        deliveryFee={checkout?.deliveryFee ?? deliveryFee}
        orderType={orderType}
        minimumOrderAmount={hasDeliveryPro ? (effectiveDeliveryZoneInfo?.zone?.minimumOrderAmount ?? 0) : 0}
        onPaymentComplete={checkout?.complete ?? handlePaymentComplete}
        roomChargeContext={roomChargeContext}
      />
    </>
  );
};

export default ProductCatalogModal;
