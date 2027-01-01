import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { serviceSaleLine } from '../../pages/verticals/salon/salon-sale';

// The real OrderFlow host, Outstanding/Payment modals, gift card Tender,
// checkout service and ordinary collection controller; only the native
// bridge, store hook, contexts and unrelated child surfaces are replaced.
const redeemOrQueue = vi.hoisted(() => vi.fn(async () => ({ applied: false, queued: true })));
vi.mock('../../services/CouponRedemptionService', () => ({ couponRedemptionService: { redeemOrQueue } }));
const h = vi.hoisted(() => {
  interface Held<T> {
    promise: Promise<T>;
    resolve: (value: T) => void;
    reject: (error: unknown) => void;
    taken: boolean;
  }
  function hold<T>(): Held<T> {
    let resolve!: (value: T) => void;
    let reject!: (error: unknown) => void;
    const promise = new Promise<T>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject, taken: false };
  }
  function take<T>(held: Held<T> | null, fallback: T): Promise<T> {
    if (held && !held.taken) {
      held.taken = true;
      return held.promise;
    }
    return Promise.resolve(fallback);
  }

  const state = {
    orderId: '',
    hotelEnabled: false,
    checkoutDraft: null as any,
    returnedCustomer: null as any,
    menuProps: null as any,
    menuCreateId: undefined as string | undefined,
    recoveryError: '',
    serial: 0,
    orderTotal: 12.5,
    giftBooked: false,
    importPending: false,
    imports: 0,
    fiscalNext: 'finalize' as 'finalize' | 'none',
    ledger: 'normal' as 'normal' | 'fail' | 'nonmatching',
    recordPayment: 'ok' as 'ok' | 'lost',
    ordinaryBooked: null as null | { id: string; ref: string },
    orders: [] as Array<Record<string, unknown>>,
    // The one host reread to hold: after the gift import or the ordinary write.
    holdRefreshOn: null as null | 'import' | 'record',
    refreshArmed: false,
    refresh: null as null | Held<void>,
    askPrint: null as null | Held<boolean>,
  };
  const serialHex = () => String(state.serial).padStart(12, '0');
  const giftPaymentId = () => `5b0f3c2e-8c1d-4e7a-9f10-${serialHex()}`;
  const giftKey = () => `9e8d7c6b-5a4f-4e3d-8c2b-${serialHex()}`;

  const snapshot = (orderId: string) => {
    if (state.ledger === 'fail') return Promise.reject(new Error('ledger unavailable'));
    const completedPayments: Array<Record<string, unknown>> = [];
    if (state.giftBooked) {
      completedPayments.push({
        id: giftPaymentId(),
        method: 'gift_card',
        amount: state.orderTotal,
        currency: 'EUR',
        status: 'completed',
      });
    }
    if (state.ordinaryBooked) {
      completedPayments.push({
        id: state.ordinaryBooked.id,
        method: 'card',
        amount: state.orderTotal,
        currency: 'EUR',
        status: 'completed',
        transactionRef: state.ordinaryBooked.ref,
      });
    }
    if (state.ledger === 'nonmatching') {
      completedPayments.push({
        id: 'foreign-payment',
        method: 'cash',
        amount: 1,
        currency: 'EUR',
        status: 'completed',
        transactionRef: 'FOREIGN-REF',
      });
    }
    const paid = completedPayments.reduce((sum, row) => sum + Number(row.amount), 0);
    const netPaid = Math.min(state.orderTotal, paid);
    return Promise.resolve({
      success: true as const,
      orderId,
      orderTotal: state.orderTotal,
      netPaid,
      outstandingAmount: Math.round((state.orderTotal - netPaid) * 100) / 100,
      completedPayments,
      generation: (netPaid > 0 ? 'b' : 'a').repeat(64),
    });
  };

  const fiscalReply = (orderId: string) => (state.fiscalNext === 'finalize'
    ? { status: 'ready', orderId, order: { orderId, status: 'ready', requiresFinalize: true } }
    : { status: 'ready', orderId, order: { orderId, status: 'approved', certified: true } });

  const native = {
    getSettlementSnapshot: vi.fn((orderId: string) => snapshot(orderId)),
    recordPayment: vi.fn(async (payload: { transactionRef?: string }) => {
      if (state.holdRefreshOn === 'record') state.refreshArmed = true;
      if (state.recordPayment === 'lost') throw new Error('reply lost');
      state.ordinaryBooked = { id: 'card-payment-1', ref: String(payload.transactionRef ?? '') };
      return { success: true, paymentId: 'card-payment-1', paymentApproved: true, paymentPersisted: true };
    }),
    printReceipt: vi.fn(async () => ({ success: true })),
    fiscalPrint: vi.fn(async () => ({ success: true })),
    settingsGet: vi.fn(async () => true),
    getBranchId: vi.fn(async () => 'branch-1'),
    getTerminalId: vi.fn(async () => 'term-1'),
    getNetworkStatus: vi.fn(async () => ({ isOnline: true })),
    redeemForOrder: vi.fn(async () => {
      throw new Error('no gift debit may run here');
    }),
    reconcileOrder: vi.fn(async ({ orderId }: { orderId: string }) => {
      const applied = state.importPending && orderId === state.orderId
        ? [{
            idempotencyKey: giftKey(),
            localPaymentId: giftPaymentId(),
            remotePaymentId: null,
            amountCents: Math.round(state.orderTotal * 100),
            currency: 'EUR',
          }]
        : [];
      if (applied.length > 0) {
        state.importPending = false;
        state.imports += 1;
        if (state.holdRefreshOn === 'import') state.refreshArmed = true;
      }
      return { success: true, orderId, applied, unresolved: [], reconciliationPending: false };
    }),
    fiscalReadiness: vi.fn(async ({ orderId }: { orderId: string }) => fiscalReply(orderId)),
    fiscalFinalize: vi.fn(async ({ orderId }: { orderId: string }) => {
      state.fiscalNext = 'none';
      return fiscalReply(orderId);
    }),
    fiscalReconcile: vi.fn(async ({ orderId }: { orderId: string }) => fiscalReply(orderId)),
  };

  const bridge = {
    orders: { previewEditSettlement: vi.fn(), applyEditSettlement: vi.fn(async () => ({ success: true })), getById: vi.fn(async (id: string) => ({ id })) },
    payments: {
      getSettlementSnapshot: native.getSettlementSnapshot,
      recordPayment: native.recordPayment,
      printReceipt: native.printReceipt,
    },
    ecr: { fiscalPrint: native.fiscalPrint, checkoutDirectSale: vi.fn(async () => ({ directSale: null })) },
    settings: { get: native.settingsGet },
    terminalConfig: { getBranchId: native.getBranchId, getTerminalId: native.getTerminalId },
    sync: { getNetworkStatus: native.getNetworkStatus },
    giftCardCheckout: {
      redeemForOrder: native.redeemForOrder,
      reconcileOrder: native.reconcileOrder,
      fiscalReadiness: native.fiscalReadiness,
      fiscalFinalize: native.fiscalFinalize,
      fiscalReconcile: native.fiscalReconcile,
    },
    loyalty: { redeemPoints: vi.fn(async () => ({ success: true })) },
  };

  const store = {
    createOrder: vi.fn(async () => ({ success: true, orderId: state.orderId, orderNumber: '42' })),
    updateOrderStatusDetailed: vi.fn(async () => ({ success: true })),
    silentRefresh: vi.fn(() => {
      if (!state.refreshArmed) return Promise.resolve();
      state.refreshArmed = false;
      return take(state.refresh, undefined);
    }),
    get orders() {
      return state.orders;
    },
  };

  const printPrompt = {
    askForPaymentPrint: vi.fn(async () => false),
    shouldAskPaymentPrint: vi.fn(() => take(state.askPrint, false)),
    paymentPrintPromptModal: null,
  };

  const translate = (key: string, fallback?: unknown): string => {
    if (key === 'common.actions.close') return 'Close';
    if (typeof fallback === 'string') return fallback;
    const defaultValue = (fallback as { defaultValue?: unknown } | undefined)?.defaultValue;
    return typeof defaultValue === 'string' ? defaultValue : key;
  };

  return {
    state,
    native,
    bridge,
    store,
    printPrompt,
    translate,
    hold,
    identity: { current: { branchId: 'branch-1', organizationId: 'org-1', terminalId: 'term-1' } },
    toast: Object.assign(vi.fn(), { error: vi.fn(), success: vi.fn(), loading: vi.fn(), dismiss: vi.fn() }),
    getSetting: (_category: string, _key: string, fallback: unknown) => fallback,
    giftStatus: {
      ok: true,
      data: { moduleEnabled: true, enabled: true, unavailable: false, supportsLookup: true, currency: 'EUR' },
    },
    orderData: () => ({
      items: [{
        id: 'line-1',
        menuItemId: '1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f',
        menu_item_id: '1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f',
        name: 'Coffee',
        quantity: 1,
        price: 12.5,
        unitPrice: 12.5,
        unit_price: 12.5,
        totalPrice: 12.5,
        total_price: 12.5,
      }],
      total: 12.5,
      paymentData: { method: 'pending' },
    }),
  };
});

vi.mock('react-i18next', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-i18next')>();
  return { ...actual, useTranslation: () => ({ t: h.translate, i18n: { language: 'en' } }) };
});
vi.mock('react-hot-toast', () => ({ default: h.toast, toast: h.toast }));
vi.mock('../../../lib', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../../lib')>()),
  getBridge: () => h.bridge,
  onEvent: vi.fn(() => () => undefined),
  offEvent: vi.fn(),
  emitCompatEvent: vi.fn(),
}));
vi.mock('../../contexts/i18n-context', () => ({
  useI18n: () => ({ t: h.translate, language: 'en', setLanguage: vi.fn() }),
}));
vi.mock('../../contexts/shift-context', () => ({
  useShift: () => ({
    staff: { staffId: 'staff-1', terminalId: 'term-1', branchId: 'branch-1' },
    activeShift: { id: '50000000-0000-4000-8000-000000000001', staff_id: '30000000-0000-4000-8000-000000000001', role_type: 'cashier' },
    isShiftActive: true,
  }),
}));
vi.mock('../../contexts/module-context', () => ({
  useModules: () => ({ organizationId: 'org-1', businessType: 'restaurant' }),
}));
vi.mock('../../hooks/useFeatures', () => ({
  useFeatures: () => ({ isFeatureEnabled: () => true, isMobileWaiter: false, loading: false }),
}));
vi.mock('../../hooks/useAcquiredModules', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../hooks/useAcquiredModules')>();
  return {
    ...actual,
    useAcquiredModules: () => ({
      modules: [],
      hasDeliveryModule: false,
      hasTablesModule: false,
      hasModule: (id: string) => id === actual.MODULE_IDS.GIFT_CARDS ||
        (h.state.hotelEnabled && ['rooms', 'orders', 'guest_billing'].includes(id)),
    }),
  };
});
vi.mock('../../hooks/useTables', () => ({
  useTables: () => ({ tables: [], refetch: vi.fn(), updateTableStatus: vi.fn() }),
}));
vi.mock('../../hooks/useDeliveryValidation', () => ({
  useDeliveryValidation: () => ({ requestOverride: vi.fn(), validateAddress: vi.fn() }),
}));
vi.mock('../../hooks/useTerminalSettings', () => ({
  useTerminalSettings: () => ({ getSetting: h.getSetting, refresh: vi.fn() }),
}));
vi.mock('../../hooks/useResolvedPosIdentity', () => ({
  useResolvedPosIdentity: () => h.identity.current,
}));
vi.mock('../../hooks/usePaymentPrintPrompt', () => ({
  usePaymentPrintPrompt: () => h.printPrompt,
}));
vi.mock('../../hooks/useOrderStore', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../hooks/useOrderStore')>();
  return { ...actual, useOrderStore: () => h.store };
});
vi.mock('../../services/ActivityTracker', () => ({
  ActivityTracker: { trackOrderCreated: vi.fn(), trackDiscount: vi.fn(), trackPaymentCompleted: vi.fn() },
}));
vi.mock('../../services/ReservationsService', () => ({
  reservationsService: {},
  buildChangedReservationUpdate: vi.fn(),
}));
vi.mock('../../services/RoomsService', () => ({
  getRoomEffectiveStatus: (room: any) => room.status,
  roomsService: { setContext: vi.fn(), fetchRooms: vi.fn(async () => [{
    id: 'room-spa', roomNumber: '201', organizationId: 'org-1', branchId: 'branch-1', status: 'occupied',
    activeFolio: { id: 'folio-spa', guestName: 'Spa Guest', currency: 'EUR' },
  }]) },
}));
vi.mock('../../services/terminal-credentials', () => ({
  getCachedTerminalCredentials: () => ({ branchId: 'branch-1', organizationId: 'org-1' }),
  refreshTerminalCredentialCache: async () => ({ branchId: 'branch-1', organizationId: 'org-1' }),
}));
vi.mock('../../services/GiftCardsApiService', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../services/GiftCardsApiService')>();
  return { ...actual, giftCardsApiService: { getStatus: async () => h.giftStatus } };
});
vi.mock('../../utils/active-cashier', () => ({
  resolveActiveCashierShift: async () => ({ id: 'shift-1' }),
}));
vi.mock('../../../shared/utils/pos-order-items', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../../shared/utils/pos-order-items')>();
  return { ...actual, hasValidSyncedPosMenuItemId: () => true };
});
vi.mock('../ui/FloatingActionButton', () => ({
  FloatingActionButton: ({ onClick, disabled }: { onClick: () => void; disabled?: boolean }) => (
    <button type="button" data-testid="new-order" onClick={onClick} disabled={disabled}>new order</button>
  ),
}));
vi.mock('../../services/CheckoutDraftStore', () => ({ getCheckoutDraftStore: async () => ({ load: async () => h.state.checkoutDraft }) }));
vi.mock('../modals/MenuModal', () => ({
  MenuModal: (props: any) => { if (props.isOpen) h.state.menuProps = props; const { isOpen, onOrderComplete, onEditComplete, onRecoveredOrder, onClose, editMode, orderType, draftContext } = props; return (
    isOpen
      ? <><button data-testid="edit-address" onClick={props.onRepickDeliveryAddress}>edit address</button><button type="button" data-testid={editMode ? 'edit-complete' : 'menu-complete'} data-order-type={orderType} data-table-id={draftContext?.selectedTable?.id} onClick={() => {
          if (editMode) void onEditComplete(h.state.checkoutDraft.submission).then(() => { h.state.checkoutDraft = null; onClose(); });
          else void onOrderComplete(h.state.checkoutDraft ? { ...h.orderData(), clientRequestId: h.state.menuCreateId ?? h.state.checkoutDraft.checkoutRequestId, paymentData: { method: 'table', status: 'pending', amount: 0 } }
            : { ...h.orderData(), ...(h.state.menuCreateId ? { clientRequestId: h.state.menuCreateId } : {}) });
        }}>complete order</button>
        <button type="button" data-testid="menu-close" onClick={() => { h.state.checkoutDraft = null; onClose(); }}>close editor</button>
        <button type="button" data-testid="menu-recover-saved" onClick={() => { void onRecoveredOrder({ id: 'original-saved-order' }).then(() => { h.state.checkoutDraft = null; onClose(); }).catch((error: unknown) => { h.state.recoveryError = String(error); }); }}>recover saved order</button></>
      : null
  ); },
}));
vi.mock('../modals/ProductCatalogModal', () => ({ ProductCatalogModal: (props: any) => {
  h.state.menuProps = props;
  return <input aria-label="Scan barcode" />;
} }));
vi.mock('../modals/CustomerSearchModal', () => ({ CustomerSearchModal: (props: any) => { if (props.isOpen) h.state.customerSearchProps = props; return null; } }));
vi.mock('../modals/AddCustomerModal', () => ({ AddCustomerModal: ({ isOpen, onCustomerAdded }: any) => isOpen ? <button data-testid="save-address-edit" onClick={() => onCustomerAdded(h.state.returnedCustomer)}>save address</button> : null }));
vi.mock('../modals/SplitPaymentModal', () => ({
  SplitPaymentModal: (props: { orderId: string; onClose: () => void }) => {
    h.state.splitProps = props;
    return (
      <div data-testid="split-payment-modal" data-order-id={props.orderId}>
        <button type="button" onClick={props.onClose}>close split</button>
      </div>
    );
  },
}));
vi.mock('../delivery/ZoneValidationAlert', () => ({ ZoneValidationAlert: () => null }));
vi.mock('../tables', () => ({ TableSelector: () => null, TableActionModal: () => null, ReservationForm: () => null }));

import OrderFlow from '../OrderFlow';
import { setStoreCurrencyFromSettings } from '../../utils/store-currency';
import {
  claimOrdinaryCollectionOwner,
  releaseOrdinaryOwnerBeforeSend,
  retainedOrdinaryOwner,
} from '../../hooks/useOrderStore';

const SCOPE = { organizationId: 'org-1', terminalId: 'term-1' };

const targetOrder = (orderId: string): string => {
  h.state.serial += 1;
  h.state.orderId = orderId;
  h.state.orders = [{ id: orderId, supabase_id: `remote-${orderId}`, sync_status: 'synced' }];
  return orderId;
};

// Real-timer settle for chained native answers.
const settle = () => act(async () => {
  await new Promise((resolve) => setTimeout(resolve, 25));
});

// jsdom runs no CSS animations: end the glass modals' exit so they unmount
// and release the page they hid.
const finishLeavingModals = () => {
  document.querySelectorAll('.liquid-glass-modal-shell.leaving').forEach((shell) => {
    // React binds a vendor-prefixed name when jsdom lacks AnimationEvent.
    for (const type of ['animationend', 'webkitAnimationEnd', 'mozAnimationEnd']) {
      fireEvent(shell, new Event(type, { bubbles: true }));
    }
  });
};

// New pickup order -> pending split -> dismissed split -> unpaid outstanding.
const openOutstanding = async () => {
  fireEvent.click(screen.getByTestId('new-order'));
  await waitFor(() => expect(document.querySelector('[data-order-type-card="pickup"]')).not.toBeNull());
  fireEvent.click(document.querySelector('[data-order-type-card="pickup"]') as HTMLElement);
  const complete = await screen.findByTestId('menu-complete');
  finishLeavingModals();
  fireEvent.click(complete);
  await screen.findByTestId('split-payment-modal');
  finishLeavingModals();
  fireEvent.click(screen.getByRole('button', { name: 'close split' }));
  await screen.findByRole('button', { name: /gift card/i });
};

const cardOption = (): HTMLElement => {
  const button = screen.getAllByRole('button').find((candidate) => {
    const text = candidate.textContent ?? '';
    return /\bcard\b/i.test(text) && !/gift/i.test(text);
  });
  if (!button) throw new Error('card option missing');
  return button;
};

const closeModal = () => {
  fireEvent.click(screen.getAllByRole('button', { name: 'Close' })[0]);
  finishLeavingModals();
};

// An earlier gift debit of this order is booked natively; the Tender's
// recovery imports it once and reports the trusted full-gift event. The
// host's reread after that import is held.
const openTenderOverBookedGift = async () => {
  h.state.giftBooked = true;
  h.state.importPending = true;
  h.state.holdRefreshOn = 'import';
  const refresh = h.hold<void>();
  h.state.refresh = refresh;
  fireEvent.click(screen.getByRole('button', { name: /gift card/i }));
  await waitFor(() => expect(refresh.taken).toBe(true));
  return refresh;
};

const recoveryBanner = () => screen.getByTestId('gift-receipt-recovery');

const expectOnlyTheOriginalImport = () => {
  expect(h.state.imports).toBe(1);
  expect(h.native.redeemForOrder).not.toHaveBeenCalled();
  expect(h.native.recordPayment).not.toHaveBeenCalled();
  expect(h.native.printReceipt).not.toHaveBeenCalled();
  expect(h.native.fiscalPrint).not.toHaveBeenCalled();
};

// Success messages about this payment and its receipt. The delivery-address notice of an earlier
// test in this file can land late, before or after a count is taken, so it is not one of them.
const paymentSuccessToasts = () =>
  h.toast.success.mock.calls.filter(([message]) => message !== 'orderFlow.deliveryTo').length;

describe('OrderFlow gift receipt kept across an early Close (mounted host)', () => {
  beforeEach(() => {
    Object.assign(h.state, {
      orderId: '',
      hotelEnabled: false,
      checkoutDraft: null,
      returnedCustomer: null,
      menuProps: null,
      menuCreateId: undefined,
      recoveryError: '',
      giftBooked: false,
      importPending: false,
      imports: 0,
      fiscalNext: 'finalize',
      ledger: 'normal',
      recordPayment: 'ok',
      ordinaryBooked: null,
      orders: [],
      holdRefreshOn: null,
      refreshArmed: false,
      refresh: null,
      askPrint: null,
      splitProps: null,
      customerSearchProps: null,
    });
    h.identity.current = { branchId: 'branch-1', organizationId: 'org-1', terminalId: 'term-1' };
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it('opens the existing retail pickup scanner and creates nothing from Scan alone', async () => {
    h.store.createOrder.mockClear();
    const toolbar = render(<div />).container;
    render(<OrderFlow forceRetailMode retailScanTarget={toolbar} showFab={false} restoreDraftOnMount={false} />);
    fireEvent.click(screen.getByRole('button', { name: 'dashboard.scanProduct' }));
    expect(await screen.findByRole('textbox', { name: 'Scan barcode' })).toBeInTheDocument();
    expect(h.state.menuProps.orderType).toBe('pickup');
    expect(h.store.createOrder).not.toHaveBeenCalled();
  });

  it('preserves the gross retail subtotal in the order create request', async () => {
    const toolbar = render(<div />).container;
    render(<OrderFlow forceRetailMode retailScanTarget={toolbar} showFab={false} restoreDraftOnMount={false} />);
    fireEvent.click(screen.getByRole('button', { name: 'dashboard.scanProduct' }));
    await screen.findByRole('textbox', { name: 'Scan barcode' });
    const productId = '10000000-0000-4000-8000-000000000001';
    await act(async () => {
      await h.state.menuProps.onOrderComplete({
        items: [{ name: "Case", id: productId, retail_product_id: productId, price: 14.90, quantity: 1 }],
        subtotal: 14.90, total: 13.41, discountAmount: 1.49, discountPercentage: 10,
        paymentData: { method: 'cash', amount: 13.41, cashReceived: 20, change: 6.59 },
      });
    });
    expect(h.store.createOrder).toHaveBeenLastCalledWith(expect.objectContaining({
      subtotal: 14.90, discount_amount: 1.49, total_amount: 13.41,
      initialPayment: expect.objectContaining({ amount: 13.41 }),
    }));
  });

  it('offers new service sales an occupied folio and forwards its pin with the service and appointment identities', async () => {
    h.state.hotelEnabled = true;
    setStoreCurrencyFromSettings({'terminal.branch_id':'branch-1','restaurant.store_currency_branch_id':'branch-1',
      'restaurant.store_currency_available':true,'restaurant.store_currency_source':'branch_country','restaurant.currency':'EUR'});
    const item = serviceSaleLine({ id:'10000000-0000-4000-8000-000000000001', name:'Massage',
      price:25, vatCategoryCode:'gr_standard_24', priceIncludesVat:false, fiscalDocumentProfile:'service' } as any,
      { id:'20000000-0000-4000-8000-000000000001', totalPrice:25 } as any);
    expect(item).toMatchObject({price:31,totalPrice:31,price_includes_vat:true});
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{items:[item],customer:{id:'',name:'Spa Guest',phone:''}}} />);
    await screen.findByRole('option', {name:'201 · Spa Guest'});
    fireEvent.change(screen.getByRole('combobox'), {target:{value:'room-spa'}});
    fireEvent.click(screen.getByRole('button', {name:'hotelDeskService.useRoom'}));
    await screen.findByTestId('menu-complete');
    expect(h.state.menuProps.roomChargeContext).toMatchObject({roomId:'room-spa',activeFolioId:'folio-spa',currency:'EUR'});
    expect(h.state.menuProps.initialCartItems).toEqual([item]);
    const context = h.state.menuProps.roomChargeContext;
    h.store.createOrder.mockResolvedValueOnce({success:true,orderId:'spa-order',orderNumber:'43',roomCharge:{applied:true}} as any);
    await act(async () => {
      await h.state.menuProps.onOrderComplete({items:[item],total:31,paymentData:{method:'room_charge',amount:31,
        room_id:context.roomId,folio_id:context.activeFolioId,currency:context.currency,roomCharge:context}});
    });
    expect(h.store.createOrder).toHaveBeenCalledWith(expect.objectContaining({room_id:'room-spa',folio_id:'folio-spa',payment_method:'room_charge',
      total_amount:31,items:expect.arrayContaining([expect.objectContaining({service_id:item.service_id,appointment_id:item.appointment_id,
        price:31,price_includes_vat:true})])}));
    expect(h.native.recordPayment).not.toHaveBeenCalled();
  });

  it('opens a service cart directly when hotel modules are absent', async () => {
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{items:[],customer:{id:'',name:'Guest',phone:''}}} />);
    await screen.findByTestId('menu-complete');
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(h.state.menuProps.roomChargeContext).toBeNull();
  });

  it('routes a stylist tip of a walk-in service sale to the payment with the stylist id', async () => {
    const maria = { id: '5a1f0000-0000-4000-8000-000000000001', name: 'Maria' };
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any,
      undefined, undefined, undefined, maria);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    const cash = (staffId: string) => ({ method: 'cash', amount: 55, cashReceived: 55, change: 0,
      transactionId: `CASH-${staffId}`, idempotencyKey: `idem-${staffId}`,
      tipAmount: 5, tipRecipientRole: 'staff', tipRecipientStaffId: staffId });
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ items: [item], total: 50, paymentData: cash(maria.id) });
    });
    expect(h.store.createOrder).toHaveBeenCalledWith(expect.objectContaining({
      tip_amount: 5,
      items: expect.arrayContaining([expect.objectContaining({ service_id: item.service_id, staff_id: maria.id })]),
      initialPayment: expect.objectContaining({ method: 'cash', amount: 55, tipAmount: 5,
        tipRecipientRole: 'staff', tipRecipientStaffId: maria.id, tipRecipientStaffShiftId: undefined }),
    }));
  });

  /**
   * Salon simulation #75 (29/11/2026): with the split window now surviving the order refresh, nothing told
   * the salon host that the sale had ended: its split path returns before the menu's close. The host ends
   * the sale (and settles its checkout claim) only when the split is settled, never while it is open.
   */
  it('ends a service sale for its host when its split is settled, not before', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 12.5,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    const onSalonClose = vi.fn();
    h.state.orderId = 'salon-split-order';
    render(<OrderFlow restoreDraftOnMount={false} onSalonClose={onSalonClose}
      salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ items: [item], total: 12.5, paymentData: { method: 'pending', status: 'pending', amount: 0 } });
    });
    expect(await screen.findByTestId('split-payment-modal')).toBeTruthy();
    expect(onSalonClose).not.toHaveBeenCalled();
    h.state.ordinaryBooked = { id: 'split-portions', ref: 'CASH-split' };
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'close split' })); });
    await waitFor(() => expect(screen.queryByTestId('split-payment-modal')).toBeNull());
    await waitFor(() => expect(onSalonClose).toHaveBeenCalledTimes(1));
    // #78: the split-paid service sale ends completed too.
    expect(h.store.updateOrderStatusDetailed).toHaveBeenCalledWith('salon-split-order', 'completed');
  });

  /**
   * Salon simulation #75 (29/11/2026): «Διαχωρισμός» on a service sale saved an unpaid order before any money was
   * taken (founder rule: nothing is recorded before a payment). The sale now splits on its cart, as the main screen
   * and Android do: nothing is written until the first portion is paid, and that portion saves the order with it.
   */
  it('splits a service sale on its cart: nothing is saved until its first portion is paid', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 25,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    expect(typeof h.state.menuProps.onSplitCheckout).toBe('function');
    const submission = { items: [item], total: 25, clientRequestId: 'salon-cart-1',
      paymentData: { method: 'pending', status: 'pending', amount: 0 } };
    const commit = vi.fn(async (firstPayment: Record<string, unknown>) => h.state.menuProps.onOrderComplete({
      ...submission, paymentData: { ...submission.paymentData, splitFirstPortion: firstPayment } }));
    const backOut = vi.fn(async () => {});
    await act(async () => { h.state.menuProps.onSplitCheckout({ submission, commit, backOut }); });
    expect((await screen.findByTestId('split-payment-modal')).getAttribute('data-order-id')).toBe('');
    expect(h.store.createOrder).not.toHaveBeenCalled();
    expect(h.state.splitProps.draft?.reference).toBe('salon-cart-1');

    h.state.orderId = 'salon-cart-order';
    let created: string | undefined;
    await act(async () => {
      created = await h.state.splitProps.draft.createOrder({ method: 'cash', amount: 10, discountAmount: 0, cashReceived: 10,
        changeGiven: 0, paymentOrigin: 'manual', terminalApproved: false });
    });
    expect(created).toBe('salon-cart-order');
    expect(h.store.createOrder).toHaveBeenCalledTimes(1);
    expect(h.store.createOrder).toHaveBeenCalledWith(expect.objectContaining({ clientRequestId: 'salon-cart-1',
      total_amount: 25, initialPayment: expect.objectContaining({ method: 'cash', amount: 10 }) }));
    await waitFor(() => expect(screen.getByTestId('split-payment-modal').getAttribute('data-order-id')).toBe('salon-cart-order'));
  });

  /** Salon simulation #80 (29/11/2026): the split's tip reaches one payment with its stylist, never an «Adjustment» line. */
  it('hands a split service sale its tip and stylist, and lines without an adjustment', async () => {
    const athina = { id: '5a1f0000-0000-4000-8000-000000000002', name: 'Athina' };
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any,
      undefined, undefined, undefined, athina);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => { h.state.menuProps.onSplitCheckout({ submission: { items: [item], total: 50, clientRequestId: 'salon-cart-tip',
      paymentData: { method: 'pending', status: 'pending', amount: 0, tipAmount: 5, tipRecipientRole: 'staff', tipRecipientStaffId: athina.id } },
      commit: vi.fn(), backOut: vi.fn() }); });
    await screen.findByTestId('split-payment-modal');
    expect(h.state.splitProps.orderTotal).toBe(55);
    expect(h.state.splitProps.tip).toMatchObject({ amount: 5, recipientRole: 'staff', recipientStaffId: athina.id });
    expect(h.state.splitProps.items.map((line: { name: string }) => line.name)).toEqual(['Haircut']);
    expect(h.state.splitProps.items.reduce((sum: number, line: { totalPrice: number }) => sum + line.totalPrice, 0)).toBe(50);
  });

  /** Seen live 29/11 04:27: a split on the cart ended the sale but left the paid service sale pending on the till. */
  it('completes a service sale split on its cart once the split is settled, and ends the sale', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 18,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    const onSalonClose = vi.fn();
    render(<OrderFlow restoreDraftOnMount={false} onSalonClose={onSalonClose}
      salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    const submission = { items: [item], total: 18, clientRequestId: 'salon-cart-3', paymentData: { method: 'pending', status: 'pending', amount: 0 } };
    const commit = vi.fn(async (firstPayment: Record<string, unknown>) => h.state.menuProps.onOrderComplete({
      ...submission, paymentData: { ...submission.paymentData, splitFirstPortion: firstPayment } }));
    await act(async () => { h.state.menuProps.onSplitCheckout({ submission, commit, backOut: vi.fn() }); });
    await screen.findByTestId('split-payment-modal');
    h.state.orderId = 'salon-cart-order-3';
    await act(async () => { await h.state.splitProps.draft.createOrder({ method: 'cash', amount: 9, discountAmount: 0, cashReceived: 9,
      changeGiven: 0, paymentOrigin: 'manual', terminalApproved: false }); });
    await act(async () => { await h.state.splitProps.onSplitComplete({ mode: 'by-amount', portions: [], receiptMode: 'combined',
      paymentIds: ['p1', 'p2'], paymentStatus: 'paid', remainingAmount: 0, recordedAmount: 18 }); });
    h.state.ordinaryBooked = { id: 'split-portions', ref: 'CASH-split' };
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'close split' })); });
    await waitFor(() => expect(screen.queryByTestId('split-payment-modal')).toBeNull());
    await waitFor(() => expect(onSalonClose).toHaveBeenCalledTimes(1));
    expect(h.store.updateOrderStatusDetailed).toHaveBeenCalledWith('salon-cart-order-3', 'completed');
  });

  /**
   * Seen live 29/11 05:38 (evidence salon-80/06-sampler.txt): the split window closes itself through the `onClose`
   * it held when Confirm was pressed, before the first portion saved the order. That close read the cart split with
   * no order, took the «nothing saved» way out, and the paid sale was never completed nor ended.
   */
  it('completes the sale when the split closes through the close it held before the order was saved', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 18,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    const onSalonClose = vi.fn();
    render(<OrderFlow restoreDraftOnMount={false} onSalonClose={onSalonClose}
      salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    const submission = { items: [item], total: 18, clientRequestId: 'salon-cart-4', paymentData: { method: 'pending', status: 'pending', amount: 0 } };
    const commit = vi.fn(async (firstPayment: Record<string, unknown>) => h.state.menuProps.onOrderComplete({
      ...submission, paymentData: { ...submission.paymentData, splitFirstPortion: firstPayment } }));
    await act(async () => { h.state.menuProps.onSplitCheckout({ submission, commit, backOut: vi.fn() }); });
    await screen.findByTestId('split-payment-modal');
    const closeHeldAtConfirm = h.state.splitProps.onClose;
    h.state.orderId = 'salon-cart-order-4';
    await act(async () => { await h.state.splitProps.draft.createOrder({ method: 'cash', amount: 15, discountAmount: 0, cashReceived: 15,
      changeGiven: 0, paymentOrigin: 'manual', terminalApproved: false }); });
    await act(async () => { await h.state.splitProps.onSplitComplete({ mode: 'by-items', portions: [], receiptMode: 'combined',
      paymentIds: ['p1', 'p2'], paymentStatus: 'paid', remainingAmount: 0, recordedAmount: 18 }); });
    h.state.ordinaryBooked = { id: 'split-portions', ref: 'CASH-split' };
    await act(async () => { await closeHeldAtConfirm(); });
    await waitFor(() => expect(screen.queryByTestId('split-payment-modal')).toBeNull());
    await waitFor(() => expect(onSalonClose).toHaveBeenCalledTimes(1));
    expect(h.store.updateOrderStatusDetailed).toHaveBeenCalledWith('salon-cart-order-4', 'completed');
  });

  /**
   * Salon simulation #76 (29/11/2026): a service sale could not link a saved customer (only optional name and phone),
   * so a walk-in or an online booking never earned or redeemed points. The sale's customer button reaches the same
   * customer search (and «new customer» from it) as any order, and the sale is saved with that customer.
   */
  it('links a saved customer to a service sale from its customer button', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 15,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Walk-in', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    expect(typeof h.state.menuProps.onPickSavedCustomer).toBe('function');
    await act(async () => { h.state.menuProps.onPickSavedCustomer(); });
    await waitFor(() => expect(h.state.customerSearchProps?.isOpen).toBe(true));
    expect(typeof h.state.customerSearchProps.onAddNewCustomer).toBe('function');
    const anna = { id: '7f71c08c-8ef1-4b0c-ab7b-fa3e1d17c1e0', name: 'Anna', phone: '6945550030', addresses: [] };
    await act(async () => { h.state.customerSearchProps.onCustomerSelected(anna); });
    await waitFor(() => expect(h.state.menuProps.selectedCustomer?.id).toBe(anna.id));
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ items: [item], total: 15, paymentData: { method: 'cash', amount: 15, cashReceived: 15, change: 0,
        transactionId: 'CASH-76', idempotencyKey: 'idem-76' } });
    });
    expect(h.store.createOrder).toHaveBeenCalledWith(expect.objectContaining({ customer_id: anna.id }));
  });

  it('backs out of a service sale split that took nothing: no order, and the sale goes back to its payment window', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 25,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    const onSalonClose = vi.fn();
    render(<OrderFlow restoreDraftOnMount={false} onSalonClose={onSalonClose}
      salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    const backOut = vi.fn(async () => {});
    await act(async () => { h.state.menuProps.onSplitCheckout({ submission: { items: [item], total: 25, clientRequestId: 'salon-cart-2',
      paymentData: { method: 'pending', status: 'pending', amount: 0 } }, commit: vi.fn(), backOut }); });
    await screen.findByTestId('split-payment-modal');
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'close split' })); });
    await waitFor(() => expect(screen.queryByTestId('split-payment-modal')).toBeNull());
    expect(backOut).toHaveBeenCalledTimes(1);
    expect(h.store.createOrder).not.toHaveBeenCalled();
    expect(onSalonClose).not.toHaveBeenCalled();
  });

  /**
   * Salon simulation #78 (29/11/2026): a service sale paid in full stayed in the active orders as a pickup with
   * a running timer until someone pressed «Παραδόθηκε», and earned no loyalty points. A paid sale of services
   * (and retail products) ends as «Παραδόθηκε» does for a pickup: completed. Anything for the kitchen keeps its
   * own completion.
   */
  it('completes a service sale once it is paid in full', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    h.state.orderId = 'paid-service-sale';
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ items: [item], total: 50, paymentData: { method: 'cash', amount: 50,
        cashReceived: 50, change: 0, transactionId: 'CASH-paid', idempotencyKey: 'idem-paid' } });
    });
    await waitFor(() => expect(h.store.updateOrderStatusDetailed).toHaveBeenCalledWith('paid-service-sale', 'completed'));
  });

  it('leaves a sale with a kitchen line to its own completion', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    const dish = { id: 'dish-line', menu_item_id: '20000000-0000-4000-8000-000000000002', name: 'Μουσακάς', quantity: 1, price: 11, totalPrice: 11 };
    h.state.orderId = 'mixed-sale';
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ items: [item, dish], total: 61, paymentData: { method: 'cash', amount: 61,
        cashReceived: 61, change: 0, transactionId: 'CASH-mixed', idempotencyKey: 'idem-mixed' } });
    });
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 30)); });
    expect(h.store.updateOrderStatusDetailed).not.toHaveBeenCalled();
  });

  it('omits a coupon that gave no discount from the order and redemption', async () => {
    h.state.orderId = 'salon-order';
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ ...h.orderData(), items: [item], subtotal: 50, total: 50,
        coupon_id: 'c', coupon_discount_amount: 0, paymentData: { method: 'cash', amount: 50 } });
    });
    expect(h.store.createOrder.mock.calls.at(-1)?.[0]).not.toHaveProperty('coupon_id');
    expect(redeemOrQueue).not.toHaveBeenCalled();
  });

  it('records and queues a salon coupon under the saved sale reference', async () => {
    h.state.orderId = 'salon-order';
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ ...h.orderData(), clientRequestId: 'service-sale', items: [item],
        subtotal: 50, total: 43, coupon_id: 'c', coupon_code: 'SAVE', coupon_discount_amount: 5,
        discountAmount: 2, total_discount_amount: 7, paymentData: { method: 'cash', amount: 43 } });
    });
    expect(h.store.createOrder.mock.calls.at(-1)?.[0]).toMatchObject({ coupon_id: 'c', coupon_code: null,
      coupon_discount_amount: 5, discount_amount: 7, manual_discount_mode: 'fixed', manual_discount_value: 2 });
    expect(redeemOrQueue).toHaveBeenCalledWith({ couponId: 'c', couponCode: 'SAVE', orderId: 'service-sale', discountAmount: 5 });
  });

  it('sends an offer on a service as a fixed discount even without a coupon', async () => {
    h.state.orderId = 'offer-order';
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ ...h.orderData(), items: [item], total: 45,
        discountAmount: 0, total_discount_amount: 5, paymentData: { method: 'cash', amount: 45 } });
    });
    expect(h.store.createOrder.mock.calls.at(-1)?.[0]).toMatchObject({
      subtotal: 50, discount_amount: 5, manual_discount_mode: 'fixed', manual_discount_value: 5 });
    expect(redeemOrQueue).not.toHaveBeenCalled();
  });

  it('never names a tip staff member the lines do not carry', async () => {
    const item = serviceSaleLine({ id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 50,
      vatCategoryCode: 'gr_standard_24', priceIncludesVat: true, fiscalDocumentProfile: 'service' } as any);
    render(<OrderFlow restoreDraftOnMount={false} salonSale={{ items: [item], customer: { id: '', name: 'Guest', phone: '' } }} />);
    await screen.findByTestId('menu-complete');
    await act(async () => {
      await h.state.menuProps.onOrderComplete({ items: [item], total: 50, paymentData: { method: 'cash', amount: 55,
        cashReceived: 55, change: 0, transactionId: 'CASH-x', idempotencyKey: 'idem-x',
        tipAmount: 5, tipRecipientRole: 'staff', tipRecipientStaffId: 'not-on-the-ticket' } });
    });
    const created = h.store.createOrder.mock.calls.at(-1)?.[0] as any;
    expect(created.initialPayment).toMatchObject({ tipAmount: 5 });
    expect(created.initialPayment.tipRecipientRole).toBe('staff');
    expect(created.initialPayment.tipRecipientStaffId).toBeUndefined();
  });

  it('restores the service draft original folio without selecting the room next guest', async () => {
    h.state.hotelEnabled = true;
    const roomChargeContext = {roomId:'room-spa',activeFolioId:'original-folio',currency:'EUR'};
    h.state.checkoutDraft = {phase:'editing',checkoutRequestId:'spa-draft',cartItems:[{service_id:'service-1'}],
      context:{salonMode:true,orderType:'pickup',roomChargeContext,selectedCustomer:{id:'',name:'Original Guest',phone:''}}};
    render(<OrderFlow />);
    await screen.findByTestId('menu-complete');
    expect(h.state.menuProps.roomChargeContext).toEqual(roomChargeContext);
    expect(screen.queryByRole('combobox')).toBeNull();
  });

  it.each([false, true])('keeps the current delivery verdict only for an unchanged destination (changed=%s)', async changed => {
    const point = { lat: 40.61, lng: 22.96 };
    const address = { id: 'address-owned', street_address: 'Test Street 5', city: 'Test City', postal_code: '55133', latitude: point.lat, longitude: point.lng, floor_number: '1' };
    const customer = { id: 'customer-owned', name: 'Test', phone: '6900000000', selected_address_id: address.id, addresses: [address] };
    const zone = { success: true, isValid: true, validation_status: 'in_zone', coordinates: point, zone: { id: 'zone-owned', deliveryFee: 2.5, minimumOrderAmount: 7 } };
    h.state.checkoutDraft = { phase: 'editing', checkoutRequestId: 'address-editor', cartItems: [{ id: 'cart-line' }],
      context: { orderType: 'delivery', selectedCustomer: customer, selectedAddress: address, deliveryZoneInfo: zone } };
    h.state.returnedCustomer = { ...customer, delivery_destination_unchanged: !changed,
      addresses: [{ ...address, floor_number: '2', ...(changed ? { street_address: 'Different Street 9', latitude: 40.65 } : {}) }] };
    render(<OrderFlow />);
    fireEvent.click(await screen.findByTestId('edit-address'));
    fireEvent.click(await screen.findByTestId('save-address-edit'));
    await waitFor(() => expect(screen.queryByTestId('save-address-edit')).toBeNull());
    if (changed) {
      expect(h.state.menuProps.deliveryZoneInfo).not.toEqual(zone);

    } else {
      expect(h.state.menuProps.deliveryZoneInfo).toEqual(zone);
      expect(h.state.menuProps.deliveryZoneInfo.zone.deliveryFee).toBe(2.5);
      expect(h.state.menuProps.selectedAddress.floor_number).toBe('2');

    }
    expect(h.state.menuProps.selectedCustomer).not.toHaveProperty('delivery_destination_unchanged');
    expect(h.state.checkoutDraft.cartItems).toEqual([{ id: 'cart-line' }]);
    expect(h.store.createOrder).not.toHaveBeenCalled();
    expect(h.native.recordPayment).not.toHaveBeenCalled();
  });

  // field incident #19 (02/11/2026): a stored correction reopened on every new order.
  // An edit draft now returns only through its own order's edit; the till, not
  // the screen, names who collects its money (edit-money-drawer-owner.test.ts).
  it('never reopens a stored delivery edit by itself', async () => {
    targetOrder('cashier-delivery-edit');
    h.state.checkoutDraft = { draftId: 'delivery-edit', checkoutRequestId: 'delivery-edit-event', phase: 'editing', cartItems: [{}],
      context: { orderType: 'delivery', editMode: true, editOrderId: 'cashier-delivery-edit' } };
    render(<OrderFlow />);
    await screen.findByTestId('new-order');
    await act(async () => { await Promise.resolve(); });
    expect(screen.queryByTestId('edit-complete')).toBeNull();
    expect(h.bridge.orders.previewEditSettlement).not.toHaveBeenCalled();
    expect(h.bridge.orders.applyEditSettlement).not.toHaveBeenCalled();
  });

  it('attributes an upfront delivery receipt to the collecting cashier without assigning courier custody', async () => {
    targetOrder('cashier-paid-delivery');
    const address = { id: 'address-owned', street_address: 'Street 5', city: 'City', postal_code: '55133', latitude: 40.61, longitude: 22.96 };
    h.state.checkoutDraft = { draftId: 'cashier-delivery', checkoutRequestId: 'cashier-delivery-create', phase: 'editing', cartItems: [{}],
      context: { orderType: 'delivery', editMode: false, selectedAddress: address,
        selectedCustomer: { id: 'customer-1', name: 'Person', phone: '123', addresses: [address] } } };
    render(<OrderFlow />);
    await screen.findByTestId('menu-complete');
    await act(async () => { await h.state.menuProps.onOrderComplete({ ...h.orderData(), clientRequestId: 'cashier-delivery-create', address,
      deliveryFee: 0, deliveryZoneInfo: { zone: { id: 'zone-1', name: 'Zone', estimatedTime: 15 } },
      paymentData: { method: 'cash', amount: 12.5, currency: 'EUR', cashReceived: 12.5, change: 0 } }); });
    expect(h.store.createOrder).toHaveBeenCalledWith(expect.objectContaining({
      initialPayment: expect.objectContaining({ method: 'cash', collectedBy: 'cashier_drawer', staffId: '30000000-0000-4000-8000-000000000001',
        staffShiftId: '50000000-0000-4000-8000-000000000001' }),
    }));
  });

  it('delegates bootstrap restoration without disabling an explicitly opened flow', async () => {
    h.state.checkoutDraft = { draftId: 'original-draft', checkoutRequestId: 'original-frozen-cash', phase: 'checkout_pending', cartItems: [{}],
      context: { orderType: 'pickup', editMode: false } };
    const original = JSON.stringify(h.state.checkoutDraft);
    render(<OrderFlow restoreDraftOnMount={false} />);
    await settle();
    expect(screen.queryByTestId('menu-complete')).toBeNull();
    fireEvent.click(screen.getByTestId('new-order'));
    fireEvent.click(await screen.findByRole('button', { name: /orderFlow.pickupOrder/ }));
    await screen.findByTestId('menu-complete');
    expect(JSON.stringify(h.state.checkoutDraft)).toBe(original);
    expect(h.store.createOrder).not.toHaveBeenCalled();
  });

  it('never restores a stored edit into the order flow; the next checkout gets its own identity', async () => {
    targetOrder('flow-after-edit');
    const request = { orderId: 'old-paid-order', client_event_id: 'restored-edit-event', expected_version: 3,
      expected_local_version: 1, items: [], action: { type: 'none' } };
    h.state.checkoutDraft = { draftId: 'edit-draft', checkoutRequestId: 'restored-edit-event', phase: 'editing', cartItems: [{}],
      context: { editMode: true, editOrderId: 'old-paid-order', orderType: 'pickup' },
      submission: { ...request, action: 'edit_settlement', settlementAction: request.action, settlementRequest: request } };
    render(<OrderFlow />);
    await settle();
    expect(screen.queryByTestId('edit-complete')).toBeNull();
    expect(h.bridge.orders.applyEditSettlement).not.toHaveBeenCalled();
    // The real menu sets the stored edit aside when it opens for a new order
    // (MenuModal.money-settings.test.tsx); this host mock only models its result.
    h.state.checkoutDraft = null;
    h.state.menuCreateId = 'flow-new-create';
    const calls = h.store.createOrder.mock.calls.length;
    await openOutstanding();
    expect(h.store.createOrder).toHaveBeenCalledTimes(calls + 1);
    expect(h.store.createOrder.mock.calls.at(-1)?.[0]).toMatchObject({ clientRequestId: 'flow-new-create' });
  });

  it('discards an unsubmitted restored cart before starting the next checkout', async () => {
    targetOrder('flow-after-discard');
    h.state.checkoutDraft = { draftId: 'editable-draft', checkoutRequestId: 'discarded-create', phase: 'editing', cartItems: [{}],
      context: { orderType: 'pickup', editMode: false } };
    render(<OrderFlow />);
    fireEvent.click(await screen.findByTestId('menu-close'));
    h.state.menuCreateId = 'flow-after-discard-create';
    const calls = h.store.createOrder.mock.calls.length;
    await openOutstanding();
    expect(h.store.createOrder).toHaveBeenCalledTimes(calls + 1);
    expect(h.store.createOrder.mock.calls.at(-1)?.[0]).toMatchObject({ clientRequestId: 'flow-after-discard-create' });
  });

  it('releases the original create only after recovery proves its saved order', async () => {
    targetOrder('flow-after-saved-recovery');
    h.state.checkoutDraft = { draftId: 'original-draft', checkoutRequestId: 'saved-create', phase: 'checkout_pending', cartItems: [{}],
      context: { orderType: 'pickup', editMode: false } };
    render(<OrderFlow />);
    fireEvent.click(await screen.findByTestId('menu-recover-saved'));
    await waitFor(() => expect(screen.queryByTestId('menu-complete')).toBeNull());
    expect(h.bridge.orders.getById).toHaveBeenCalledWith('original-saved-order');
    h.state.menuCreateId = 'after-proven-saved-create';
    const calls = h.store.createOrder.mock.calls.length;
    await openOutstanding();
    expect(h.store.createOrder).toHaveBeenCalledTimes(calls + 1);
    expect(h.store.createOrder.mock.calls.at(-1)?.[0]).toMatchObject({ clientRequestId: 'after-proven-saved-create' });
  });

  it('retains the original identity when saved-order recovery cannot verify its target', async () => {
    targetOrder('flow-failed-recovery');
    h.state.checkoutDraft = { draftId: 'original-draft', checkoutRequestId: 'protected-create', phase: 'checkout_pending', cartItems: [{}],
      context: { orderType: 'pickup', editMode: false } };
    h.bridge.orders.getById.mockRejectedValueOnce(new Error('original order unavailable'));
    render(<OrderFlow />);
    fireEvent.click(await screen.findByTestId('menu-recover-saved'));
    await waitFor(() => expect(h.state.recoveryError).toContain('original order unavailable'));
    expect(h.state.checkoutDraft.checkoutRequestId).toBe('protected-create');
    h.state.menuCreateId = 'different-create';
    const calls = h.store.createOrder.mock.calls.length;
    const errors = h.toast.error.mock.calls.length;
    fireEvent.click(screen.getByTestId('menu-complete'));
    await waitFor(() => expect(h.toast.error.mock.calls.length).toBe(errors + 1));
    expect(h.store.createOrder).toHaveBeenCalledTimes(calls);
    h.state.menuCreateId = 'protected-create';
    fireEvent.click(screen.getByTestId('menu-complete'));
    await waitFor(() => expect(h.store.createOrder).toHaveBeenCalledTimes(calls + 1));
    expect(h.store.createOrder).toHaveBeenLastCalledWith(expect.objectContaining({ clientRequestId: 'protected-create' }));
  });

  it('keeps the booked receipt reachable when Close beats the ledger reread, then reopens the same Tender', async () => {
    const orderId = targetOrder('flow-gift-close-race');
    render(<OrderFlow />);
    await openOutstanding();
    const refresh = await openTenderOverBookedGift();
    expect(await screen.findByRole('button', { name: 'Issue receipt' })).toBeInTheDocument();

    // Close while the reread is still pending: no split, only the receipt entry.
    closeModal();
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();
    expect(within(recoveryBanner()).getByRole('button', { name: 'Check again' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /gift card/i })).toBeNull();

    // The old reread lands for a closed target and changes nothing.
    await act(async () => {
      refresh.resolve();
      await refresh.promise;
    });
    await settle();
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();
    expect(recoveryBanner()).toBeInTheDocument();

    // Reentry opens the same order's own Tender at zero with only its receipt step.
    fireEvent.click(within(recoveryBanner()).getByRole('button', { name: 'Check again' }));
    expect(await screen.findByRole('button', { name: 'Issue receipt' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Cash/ })).toBeNull();
    expect(h.native.reconcileOrder).toHaveBeenCalled();
    expect(h.native.reconcileOrder.mock.calls.every(([payload]) => payload.orderId === orderId)).toBe(true);
    expect(h.native.fiscalFinalize).not.toHaveBeenCalled();

    // The receipt step runs once, for the original order only.
    fireEvent.click(screen.getByRole('button', { name: 'Issue receipt' }));
    await waitFor(() => expect(h.native.fiscalFinalize).toHaveBeenCalledTimes(1));
    expect(JSON.stringify(h.native.fiscalFinalize.mock.calls[0])).toContain(orderId);
    await settle();
    expect(h.native.fiscalFinalize).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();
    expectOnlyTheOriginalImport();
  });

  it('keeps the receipt reachable when the late reread fails and invents no success', async () => {
    targetOrder('flow-gift-late-failure');
    render(<OrderFlow />);
    await openOutstanding();
    const refresh = await openTenderOverBookedGift();
    await screen.findByRole('button', { name: 'Issue receipt' });
    const successToasts = paymentSuccessToasts();

    closeModal();
    h.state.ledger = 'fail';
    await act(async () => {
      refresh.reject(new Error('refresh failed'));
      await refresh.promise.catch(() => undefined);
    });
    await settle();

    expect(recoveryBanner()).toBeInTheDocument();
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();
    expect(h.toast.error).not.toHaveBeenCalled();
    expect(paymentSuccessToasts()).toBe(successToasts);

    h.state.ledger = 'normal';
    fireEvent.click(within(recoveryBanner()).getByRole('button', { name: 'Check again' }));
    expect(await screen.findByRole('button', { name: 'Issue receipt' })).toBeInTheDocument();
    expectOnlyTheOriginalImport();
  });

  it('ends a completed gift receipt with no reentry, split or receipt action', async () => {
    targetOrder('flow-gift-no-action');
    h.state.fiscalNext = 'none';
    render(<OrderFlow />);
    await openOutstanding();
    const refresh = await openTenderOverBookedGift();
    await waitFor(() => expect(h.native.fiscalReadiness).toHaveBeenCalled());
    await settle();
    expect(screen.queryByRole('button', { name: 'Issue receipt' })).toBeNull();

    if (screen.queryAllByRole('button', { name: 'Close' }).length > 0) closeModal();
    expect(screen.queryByTestId('gift-receipt-recovery')).toBeNull();
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();

    await act(async () => {
      refresh.resolve();
      await refresh.promise;
    });
    await settle();
    expect(screen.queryByTestId('gift-receipt-recovery')).toBeNull();
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();
    expect(h.native.fiscalFinalize).not.toHaveBeenCalled();
    expectOnlyTheOriginalImport();
  });

  it('lets a late ordinary result settle its owner but never touch a newer scope', async () => {
    const orderId = targetOrder('flow-ordinary-late-refresh');
    const view = render(<OrderFlow />);
    await openOutstanding();
    h.state.holdRefreshOn = 'record';
    const refresh = h.hold<void>();
    h.state.refresh = refresh;

    fireEvent.click(cardOption());
    await waitFor(() => expect(refresh.taken).toBe(true));
    expect(h.native.recordPayment).toHaveBeenCalledTimes(1);

    // A newer scope takes the screen while the original's final refresh is pending.
    h.identity.current = { branchId: 'branch-1', organizationId: 'org-1', terminalId: 'term-2' };
    view.rerender(<OrderFlow className="newer-scope" />);
    await act(async () => {
      refresh.resolve();
      await refresh.promise;
    });
    await settle();

    expect(retainedOrdinaryOwner(SCOPE, orderId)).toBeNull();
    expect(cardOption()).toBeInTheDocument();
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();
    expect(h.native.recordPayment).toHaveBeenCalledTimes(1);
    expect(h.native.fiscalPrint).not.toHaveBeenCalled();
    expect(h.native.printReceipt).not.toHaveBeenCalled();
    expect(h.printPrompt.askForPaymentPrint).not.toHaveBeenCalled();
    expect(h.toast.error).not.toHaveBeenCalled();
  });

  it('drops a failed continuation after unmount: no toast, no write, and its unsent claim ends', async () => {
    const orderId = targetOrder('flow-ordinary-unmount');
    const consoleError = vi.spyOn(console, 'error').mockImplementation(() => undefined);
    const view = render(<OrderFlow />);
    await openOutstanding();
    const ask = h.hold<boolean>();
    h.state.askPrint = ask;

    fireEvent.click(cardOption());
    await waitFor(() => expect(ask.taken).toBe(true));
    view.unmount();
    await act(async () => {
      ask.reject(new Error('prompt unavailable'));
      await ask.promise.catch(() => undefined);
    });
    await settle();

    expect(h.toast.error).not.toHaveBeenCalled();
    expect(h.native.recordPayment).not.toHaveBeenCalled();
    const claim = claimOrdinaryCollectionOwner(SCOPE, orderId);
    expect(claim.claimed).toBe(true);
    if (claim.claimed) releaseOrdinaryOwnerBeforeSend(claim.owner);
    consoleError.mockRestore();
  });

  it('keeps a retained unknown collection quiet across its 3 s snapshot-only retries', async () => {
    const orderId = targetOrder('flow-ordinary-unknown');
    render(<OrderFlow />);
    await openOutstanding();
    h.state.recordPayment = 'lost';
    const errorsBefore = h.toast.error.mock.calls.length;
    const successBefore = paymentSuccessToasts();

    vi.useFakeTimers();
    fireEvent.click(cardOption());
    await act(async () => {
      await vi.advanceTimersByTimeAsync(500);
    });
    expect(h.native.recordPayment).toHaveBeenCalledTimes(1);
    expect(h.toast.error.mock.calls.length - errorsBefore).toBe(1);
    expect(retainedOrdinaryOwner(SCOPE, orderId)).not.toBeNull();

    // Unreadable, empty and nonmatching canonical ledgers all stay quiet.
    for (const ledger of ['fail', 'normal', 'nonmatching'] as const) {
      h.state.ledger = ledger;
      const reads = h.native.getSettlementSnapshot.mock.calls.length;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(3_000);
      });
      expect(h.native.getSettlementSnapshot.mock.calls.length).toBeGreaterThan(reads);
    }

    expect(h.native.recordPayment).toHaveBeenCalledTimes(1);
    expect(h.toast.error.mock.calls.length - errorsBefore).toBe(1);
    expect(paymentSuccessToasts()).toBe(successBefore);
    expect(retainedOrdinaryOwner(SCOPE, orderId)).not.toBeNull();
    expect(screen.queryByTestId('split-payment-modal')).toBeNull();
  });
});


describe('OrderFlow table draft restart contract', () => {
  afterEach(() => { cleanup(); h.state.checkoutDraft = null; });
  it('restores table UUID/session/context and creates the same original dine-in order without a payment claim', async () => {
    h.state.orderId = 'restored-table-order';
    h.state.checkoutDraft = { phase: 'editing', checkoutRequestId: 'original-table-checkout', cartItems: h.orderData().items,
      context: { orderType: 'dine-in', selectedTable: { id: 'table-uuid', tableNumber: '8', tableSessionId: 'check-uuid' },
        tableNumber: '8', selectedCustomer: { id: 'table-customer', name: 'Table 8', phone: '', addresses: [] } } };
    h.identity.current = { branchId: 'branch-1', organizationId: 'org-1', terminalId: 'term-1' };
    render(<OrderFlow />);
    const complete = await screen.findByTestId('menu-complete');
    expect(complete).toHaveAttribute('data-order-type', 'dine-in');
    expect(complete).toHaveAttribute('data-table-id', 'table-uuid');
    fireEvent.click(complete);
    await waitFor(() => expect(h.store.createOrder).toHaveBeenCalled());
    expect(h.store.createOrder.mock.calls.at(-1)?.[0]).toMatchObject({ clientRequestId: 'original-table-checkout',
      orderType: 'dine-in', order_type: 'dine-in', table_id: 'table-uuid', table_session_id: 'check-uuid',
      payment_method: null, paymentStatus: 'pending' });
  });
});
