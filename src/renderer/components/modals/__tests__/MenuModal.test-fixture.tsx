import React from 'react';
import { cleanup, render } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// founder 11/11/2026: exercise the same behavior with motion reduced and exits synchronous.
vi.mock('framer-motion', async (importOriginal) => {
  const actual = await importOriginal<typeof import('framer-motion')>();
  return {
    ...actual,
    useReducedMotion: () => true,
    AnimatePresence: ({ children }: { children: React.ReactNode }) => <>{children}</>,
  };
});

// Item H, fix review 30/09/2026 (the same decision as Android). While the
// store's discount cap cannot be read, the order menu used to cap discounts
// on an assumed 30% and go on to payment. Now checkout pauses with a clear
// message and "Try again", and no discount is allowed on an assumed cap.

const mocks = vi.hoisted(() => ({
  coupon: null as any,
  loyaltyEnabled: false,
  lacksCoupons: false,
  redeem: vi.fn(),
  settings: {
    maxDiscountPercentage: 30,
    unavailable: true,
    refreshSettings: vi.fn(async () => undefined),
  },
  toastError: vi.fn(),
  cartMaxDiscount: [] as number[],
  admissionError: null as string | null,
  legacyAdmission: false,
  confirmationError: false,
  draftFreezeError: false,
  confirmationFreezeError: false,
  readError: false,
  freezeAckLost: false,
  readbackChange: null as null | ((draft: any) => any),
  editOrder: null as any,
  inspect: null as any,
  applyEditSettlement: vi.fn(),
  refreshFromServer: vi.fn(async (..._args: any[]): Promise<any> => ({ success: true, orderId: 'paid-order', refreshed: ['items.identity'] })),
  reportEditRefusal: vi.fn(async (..._args: any[]) => ({ success: true })),
  recoverySnapshot: vi.fn(),
  appointmentClaims: vi.fn(async (): Promise<any> => null),
}));

vi.mock('react-hot-toast', () => ({
  default: Object.assign(vi.fn(), {
    success: vi.fn(),
    error: mocks.toastError,
    dismiss: vi.fn(),
  }),
}));

vi.mock('../../../contexts/theme-context', () => {
  const theme = { resolvedTheme: 'light' };
  return { useTheme: () => theme };
});

vi.mock('react-i18next', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-i18next')>();
  const translation = {
    t: (key: string, fallback?: string | { defaultValue?: string }) => (
      typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key
    ),
  };
  return { ...actual, useTranslation: () => translation };
});

vi.mock('../../../contexts/i18n-context', () => {
  const i18n = { language: 'en', setLanguage: vi.fn(), t: (key: string) => key };
  return { useI18n: () => i18n };
});

vi.mock('../../../contexts/shift-context', () => {
  const shiftValue = {
    staff: { branchId: 'branch-1', organizationId: 'org-1', terminalId: 'terminal-1' },
    activeShift: null,
    isShiftActive: false,
    refreshActiveShift: vi.fn(async () => undefined),
  };
  return { useShift: () => shiftValue };
});

vi.mock('../../../hooks/useDiscountSettings', () => ({
  useDiscountSettings: () => mocks.settings,
}));

vi.mock('../../../hooks/useFeaturedItems', () => {
  const value = {
    topSellerIds: [],
    rankedTopSellerIds: [],
    topSellers: [],
    lastUpdated: null,
    refresh: vi.fn(async () => {}),
    isLoading: false,
    error: null,
    isTopSeller: () => false,
  };
  return { useFeaturedItems: () => value };
});

vi.mock('../../../hooks/useDeliveryValidation', () => {
  const value = { validateAddress: vi.fn(), isValidating: false };
  return { useDeliveryValidation: () => value };
});

vi.mock('../../../hooks/useAcquiredModules', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../../hooks/useAcquiredModules')>();
  const value = { hasModule: (id: string) => mocks.loyaltyEnabled && id === actual.MODULE_IDS.LOYALTY };
  return { ...actual, useAcquiredModules: () => value };
});

vi.mock('../../../services/store-acquisitions', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../../services/store-acquisitions')>()),
  storeLacksCoupons: () => mocks.lacksCoupons,
}));

vi.mock('../../../hooks/useKdsLiveDraftSync', () => ({
  useKdsLiveDraftSync: vi.fn(),
}));

vi.mock('../../../services/MenuService', () => ({
  menuService: {
    getMenuItems: vi.fn(async () => []),
    getMenuCategories: vi.fn(async () => []),
    getIngredients: vi.fn(async () => []),
    getMenuCombos: vi.fn(async () => []),
    getMenuItemById: vi.fn(async () => null),
    getLoadingStatus: () => ({ menuItems: 'success' }),
    clearCacheEntry: vi.fn(),
  },
}));

vi.mock('../../../services/terminal-credentials', () => ({
  getCachedTerminalCredentials: vi.fn(() => ({ branchId: 'branch-1', organizationId: 'org-1', terminalId: 'terminal-1' })),
  refreshTerminalCredentialCache: vi.fn(async () => ({ branchId: 'branch-1', organizationId: 'org-1', terminalId: 'terminal-1' })),
}));

vi.mock('../../../services/appointment-checkout-claims', () => ({
  confirmAppointmentClaimsBeforePayment: mocks.appointmentClaims,
}));

vi.mock('../../../utils/api-helpers', () => ({
  posApiGet: vi.fn(async () => ({ success: false })),
  posApiPost: vi.fn(async () => ({ success: true, data: { valid: true, coupon: mocks.coupon } })),
}));

vi.mock('../../../utils/catalog-offers', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../../utils/catalog-offers')>()),
  validateCatalogOffers: vi.fn(async () => null),
}));

const draftStorage = vi.hoisted(() => ({ draft: null as any, generation: 0, invalidated: false, deletes: 0, deleteError: false,
  setAside: null as any, setAsideError: false, loadGate: null as Promise<void> | null, parked: null as any, parkError: null as string | null,
  strictCas: false, beforePut: null as ((input: any) => Promise<void>) | null,
  afterSetAside: null as (() => Promise<void>) | null }));
beforeEach(() => {
  draftStorage.draft = null; draftStorage.generation = 0; draftStorage.invalidated = false;
  draftStorage.deletes = 0; draftStorage.deleteError = false; draftStorage.loadGate = null;
  draftStorage.parked = null; draftStorage.parkError = null;
  draftStorage.setAside = null; draftStorage.setAsideError = false;
  draftStorage.strictCas = false; draftStorage.beforePut = null; draftStorage.afterSetAside = null;
});
vi.mock('../../../../lib', async (importOriginal) => {
  const bridge = {
    invoke: vi.fn(async (command: string, input: any) => {
      if (command === 'checkout_draft_check_admission') {
        if (mocks.admissionError) throw new Error(mocks.admissionError);
        if (mocks.legacyAdmission) return { success: false, code: 'LEGACY_SHIFT_CURRENCY_CONFIRMATION_REQUIRED', shiftId: 'legacy-shift', currency: 'EUR' };
        return { success: true, currency: 'EUR' };
      }
      if (command === 'shift_confirm_legacy_currency') {
        if (mocks.confirmationError) throw new Error('APPROVAL_REQUIRED');
        mocks.legacyAdmission = false;
        return { success: true };
      }
      if (command === 'checkout_draft_get' && draftStorage.loadGate) await draftStorage.loadGate;
      if (command === 'checkout_draft_get' && mocks.readError) throw new Error('DISK_UNAVAILABLE');
      if (command === 'checkout_draft_report_failure') return { success: true };
      if (command === 'checkout_draft_inspect') return mocks.inspect ?? { success: true, outcome: 'not_found', canCollect: false };
      if (command === 'checkout_draft_put') {
        if (draftStorage.beforePut) await draftStorage.beforePut(input);
        if (draftStorage.strictCas && input.expectedGeneration !== draftStorage.generation) {
          throw new Error('CHECKOUT_DRAFT_VERSION_CHANGED');
        }
        if (draftStorage.strictCas && draftStorage.draft &&
          input.draft.checkoutRequestId !== draftStorage.draft.checkoutRequestId) {
          throw new Error('CHECKOUT_REQUEST_ID_CHANGED');
        }
        if ((mocks.draftFreezeError && input.draft.phase === 'checkout_pending') ||
          (mocks.confirmationFreezeError && input.draft.state.paymentAdmission === 'confirmed')) throw new Error('DISK_UNAVAILABLE');
        draftStorage.draft = mocks.readbackChange ? mocks.readbackChange(input.draft) : input.draft; draftStorage.generation++;
        if (mocks.freezeAckLost && input.draft.phase === 'checkout_pending') { mocks.freezeAckLost = false; throw new Error('IPC_LOST'); }
      }
      if (command === 'checkout_draft_delete') {
        if (draftStorage.deleteError) throw new Error('DISK_UNAVAILABLE');
        draftStorage.deletes++; draftStorage.draft = null; draftStorage.generation++;
      }
      if (command === 'checkout_draft_set_aside_edit') {
        if (draftStorage.deleteError || draftStorage.setAsideError) throw new Error('DISK_UNAVAILABLE');
        if (input.expectedGeneration !== draftStorage.generation || input.draftId !== draftStorage.draft?.draftId ||
          input.clientRequestId !== draftStorage.draft?.checkoutRequestId) throw new Error('CHECKOUT_DRAFT_CHANGED');
        if (draftStorage.draft?.context.editMode !== true) throw new Error('CHECKOUT_DRAFT_NOT_EDIT');
        draftStorage.setAside = structuredClone(draftStorage.draft);
        draftStorage.draft = null; draftStorage.generation++;
        if (draftStorage.afterSetAside) {
          const generation = draftStorage.generation;
          await draftStorage.afterSetAside();
          return { success: true, scope: { organizationId: 'org-1', branchId: 'branch-1', terminalId: 'terminal-1' }, generation, draft: null };
        }
      }
      if (command === 'checkout_draft_park') {
        if (draftStorage.parkError) throw new Error(draftStorage.parkError);
        if (input.expectedGeneration !== draftStorage.generation || input.clientRequestId !== draftStorage.draft?.checkoutRequestId) throw new Error('CHECKOUT_DRAFT_VERSION_CHANGED');
        draftStorage.parked = draftStorage.draft; draftStorage.draft = null; draftStorage.generation++;
        return { success: true, scope: { organizationId: 'org-1', branchId: 'branch-1', terminalId: 'terminal-1' }, generation: draftStorage.generation, draft: null,
          parked: { outcome: 'uncertain', generation: draftStorage.generation - 1 } };
      }
      return { success: true, scope: { organizationId: 'org-1', branchId: 'branch-1', terminalId: 'terminal-1' }, generation: draftStorage.generation, draft: draftStorage.draft,
        ...(draftStorage.invalidated ? { invalidation: { reason: 'edit_target_cancelled', orderId: 'cancelled-order' } } : {}) };
    }),
    settings: { get: vi.fn(async () => null) },
    recovery: { createPreActionSnapshot: mocks.recoverySnapshot },
    orders: { getById: vi.fn(async () => mocks.editOrder), applyEditSettlement: (...args: any[]) => mocks.applyEditSettlement(...args),
      refreshFromServer: (...args: any[]) => mocks.refreshFromServer(...args), reportEditRefusal: (...args: any[]) => mocks.reportEditRefusal(...args) },
    branchData: { validateCoupon: vi.fn(async () => ({ success: true, data: { valid: true, coupon: mocks.coupon } })) },
    loyalty: {
      redeemPoints: (...args: any[]) => mocks.redeem(...args),
      releaseRedemption: vi.fn(async () => ({ success: true })),
      getSettings: vi.fn(async () => ({ settings: { is_active: true, min_redemption_points: 100, redemption_rate: 0.01 } })),
      getCustomerBalance: vi.fn(async () => ({ customer: { points_balance: 1000 } })),
    },
  };
  return {
    ...(await importOriginal<typeof import('../../../../lib')>()),
    getBridge: () => bridge,
  };
});

vi.mock('../../menu/MenuCategoryTabs', () => ({
  MenuCategoryTabs: () => <div data-testid="menu-category-tabs" />,
}));
vi.mock('../../menu/MenuItemGrid', () => ({
  MenuItemGrid: ({ onQuickAdd }: any) => (
    <button onClick={() => onQuickAdd({
      id: 'espresso', name: 'Espresso', category_id: 'coffee', price: 8, pickup_price: 8,
    }, 1)}>Add espresso</button>
  ),
}));
vi.mock('../../menu/MenuCart', () => ({
  MenuCart: ({ onCheckout, maxDiscountPercentage, onApplyCoupon, appliedCoupon, couponDiscount, onRemoveItem, cartItems, onOpenLoyaltyRedeem, loyaltyRedemption }: any) => {
    mocks.cartMaxDiscount.push(maxDiscountPercentage);
    return (
      <div data-testid="menu-cart">
        <button onClick={onCheckout}>Checkout</button>
        {onApplyCoupon && <button onClick={() => onApplyCoupon('SAVE')}>Apply coupon</button>}
        <button onClick={() => onRemoveItem(cartItems[0].id)}>Remove first item</button>
        <button onClick={onOpenLoyaltyRedeem}>Redeem points</button>
        <span data-testid="applied-coupon">{appliedCoupon?.code ?? 'none'}</span>
        <span data-testid="coupon-discount">{couponDiscount}</span>
        <span data-testid="loyalty-applied">{loyaltyRedemption?.pointsRedeemed ?? 0}</span>
      </div>
    );
  },
}));
vi.mock('../../menu/MenuItemModal', () => ({ MenuItemModal: () => null }));
vi.mock('../../menu/ComboChoiceModal', () => ({ ComboChoiceModal: () => null }));
vi.mock('../PaymentModal', () => ({
  PaymentModal: ({ isOpen, onPaymentComplete, onBeforePayment, onSplitPayment, orderTotal, onClose, initialTipSelection }: any) => (isOpen ? <div data-testid="payment-modal" data-initial-tip={initialTipSelection?.amount ?? ''}>payment
    <button onClick={() => onClose()}>Close payment</button>
    <button onClick={() => onSplitPayment({ amount: 2, recipientRole: 'cashier' })}>Confirm split with tip</button>
    <button onClick={() => onBeforePayment({ method: 'twint', amount: 7, currency: 'CHF', idempotencyKey: 'loyalty-twint' })}>Admit loyalty QR</button>
    <button onClick={() => onPaymentComplete({ method: 'twint', amount: 7, currency: 'CHF', idempotencyKey: 'loyalty-twint', metadata: { provider: 'twint', confirmation: 'cashier', confirmation_action: 'confirm' } })}>Confirm loyalty receipt</button>
    <button onClick={() => onBeforePayment({ method: 'twint', amount: 7.2, currency: 'CHF', idempotencyKey: 'admitted-twint' })}>Admit QR</button>
    <button onClick={() => onPaymentComplete({ method: 'twint', amount: 7.2, currency: 'CHF', idempotencyKey: 'admitted-twint', metadata: { provider: 'twint', confirmation: 'cashier', confirmation_action: 'confirm' } })}>Confirm TWINT receipt</button>
    <button onClick={() => onBeforePayment({ method: 'card', amount: 7.2, transactionId: 'approved-card' })}>Admit card</button>
    <button onClick={() => onPaymentComplete({ method: 'card', amount: 7.2, transactionId: 'approved-card' })}>Complete approved card</button>
    <button onClick={async () => { const data = { method: 'cash', amount: orderTotal }; if (await onBeforePayment(data)) await onPaymentComplete(data); }}>Confirm cash</button>
    <button onClick={async () => { if (await onBeforePayment({ method: 'cash', amount: orderTotal })) await onPaymentComplete({ method: 'cash', amount: orderTotal + 1 }); }}>Confirm cash for another amount</button>
    <button onClick={async () => { const data = { method: 'card', amount: orderTotal }; if (await onBeforePayment(data)) await onPaymentComplete(data); }}>Confirm card</button>
    <button onClick={() => onSplitPayment(null)}>Confirm split</button>
  </div> : null),
}));
vi.mock('../LoyaltyRedeemModal', () => ({ LoyaltyRedeemModal: ({ isOpen, onRedeem }: any) => isOpen ? <button onClick={() => onRedeem(1, 100)}>Use 100 points</button> : null }));

import { MenuModal } from '../MenuModal';

const customer = { id: 'customer-1', name: 'Test Customer', phone: '6900000000' };

const renderMenu = (onClose = vi.fn()) =>
  render(
    <MenuModal
      isOpen
      onClose={onClose}
      orderType="pickup"
      selectedCustomer={customer}
    />,
  );

beforeEach(() => {
  mocks.coupon = { id: 'coupon-1', code: 'SAVE', discount_type: 'percentage', discount_value: 10, min_order_amount: 10 };
  mocks.loyaltyEnabled = false;
  mocks.redeem.mockReset().mockResolvedValue({ success: true });
  mocks.settings.unavailable = true;
  mocks.settings.maxDiscountPercentage = 30;
  mocks.settings.refreshSettings.mockClear();
  mocks.toastError.mockReset();
  mocks.cartMaxDiscount.length = 0;
  mocks.admissionError = null;
  mocks.legacyAdmission = false;
  mocks.confirmationError = false;
  mocks.editOrder = null;
  mocks.draftFreezeError = false;
  mocks.confirmationFreezeError = false;
  mocks.readError = false;
  mocks.freezeAckLost = false;
  mocks.readbackChange = null;
  mocks.inspect = null;
  mocks.applyEditSettlement.mockReset();
  mocks.recoverySnapshot.mockReset().mockResolvedValue({ id: 'pre-action-snapshot' });
  mocks.appointmentClaims.mockReset().mockResolvedValue(null);
});

afterEach(() => {
  cleanup();
});

export { customer, draftStorage, mocks, renderMenu };
