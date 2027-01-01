import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import i18next from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import en from '../../../../locales/en.json';
import { CashierGateContext } from '../../../contexts/cashier-gate-context';
import { PHONE_SHIFT_STAFF_OPEN_EVENT } from '../../../hooks/usePhoneShiftNotices';
import ZReportModal from '../ZReportModal';

const mocks = vi.hoisted(() => {
  const getById = vi.fn();
  return {
    activeShift: undefined as { id: string } | undefined,
    canExecute: true,
    bridge: {
      reports: { generateZReport: vi.fn(), submitZReport: vi.fn() },
      orders: { getById: getById as typeof getById | undefined },
      sync: { getNetworkStatus: vi.fn(), getUnsyncedFinancialSummary: vi.fn() },
      shifts: { unitReadiness: vi.fn(async () => ({
        success: true, data: { success: true, open_shifts: [], closed_shifts: [], pending_returns: [], terminals: [] },
      })) },
    },
    getById,
    close: vi.fn(),
    processQueue: vi.fn(),
  };
});

vi.mock('../../../../lib', () => ({
  getBridge: () => mocks.bridge,
  onEvent: vi.fn(),
  offEvent: vi.fn(),
}));
vi.mock('../../../contexts/shift-context', () => ({
  useShift: () => ({ activeShift: mocks.activeShift }),
}));
vi.mock('../../../hooks/useFeatures', () => ({
  useFeatures: () => ({
    isFeatureEnabled: () => mocks.canExecute,
    isMainTerminal: false,
    isMobileWaiter: !mocks.canExecute,
    loading: false,
  }),
}));
vi.mock('../../../services/SyncQueueBridge', () => ({
  getSyncQueueBridge: () => ({ processQueue: mocks.processQueue }),
}));
vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ children, header, isOpen }: React.PropsWithChildren<{ header: React.ReactNode; isOpen: boolean }>) =>
    isOpen ? <div>{header}{children}</div> : null,
  POSGlassButton: ({ children, onClick, disabled }: React.PropsWithChildren<{ onClick?: () => void; disabled?: boolean }>) =>
    <button type="button" onClick={onClick} disabled={disabled}>{children}</button>,
}));
vi.mock('../OrderDetailsModal', () => ({
  default: ({ orderId }: { orderId: string }) => <div role="dialog" aria-label={`Order ${orderId}`} />,
}));

const blocker = {
  orderId: 'the-order',
  orderNumber: 'POS-20261127-09876',
  displayOrderNumber: '00001',
  tableNumber: 'B01',
  currency: 'CHF',
  totalAmount: 18.5,
  settledAmount: 0,
  paymentStatus: 'pending',
  paymentMethod: 'pending',
  reasonCode: 'no_persisted_payment',
  reasonText: 'No payment recorded',
  suggestedFix: 'Check the payments',
};

const report = (changes: Record<string, unknown> = {}) => ({
  success: true,
  data: {
    date: '2026-11-26',
    currency: 'CHF',
    sales: { totalSales: 0, cashSales: 0, cardSales: 0, totalOrders: 0 },
    cashDrawer: { totalVariance: 0, unreconciledCount: 0 },
    expenses: { total: 0, items: [], pendingCount: 0 },
    staffReports: [],
    ...changes,
  },
});

const i18n = i18next.createInstance();
beforeEach(async () => {
  await i18n.init({ lng: 'en', resources: { en: { translation: en } } });
  mocks.activeShift = undefined;
  mocks.canExecute = true;
  mocks.bridge.orders.getById = mocks.getById;
  mocks.bridge.reports.generateZReport.mockResolvedValue(report());
  mocks.bridge.sync.getNetworkStatus.mockResolvedValue({ isOnline: true });
  mocks.bridge.sync.getUnsyncedFinancialSummary.mockResolvedValue({ totalUnsynced: 0, closeoutPending: 0 });
});
afterEach(cleanup);

function renderModal(gated = false) {
  return render(
    <I18nextProvider i18n={i18n}>
      <CashierGateContext.Provider value={gated}>
        <ZReportModal isOpen onClose={mocks.close} branchId="branch" date="2026-11-26" />
      </CashierGateContext.Provider>
    </I18nextProvider>,
  );
}

const primary = () => document.querySelector<HTMLButtonElement>('[data-z-report-primary-action] button')!;
const resolve = () => screen.findByRole('button', { name: en.modals.zReport.resolveBlockers });

describe('Z report primary blocker action', () => {
  it.each(['pending', 'completed'])('opens the %s unpaid order using its ID', async (orderStatus) => {
    mocks.bridge.reports.generateZReport.mockResolvedValue(report({
      integrity: { findings: [{ ...blocker, orderStatus }] },
    }));
    renderModal();
    const button = await resolve();
    expect(button).toBeEnabled();
    expect(button).not.toHaveClass('cursor-not-allowed', 'opacity-70');
    const row = screen.getByText('#00001 · B01', { exact: false }).parentElement!;
    expect(row).toHaveTextContent(/#00001 · B01 · CHF\s*18\.50/);
    fireEvent.click(button);
    expect(await screen.findByRole('dialog', { name: 'Order the-order' })).toBeInTheDocument();
    expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
  });

  it('opens the existing record-only confirmation for an already collected card sale', async () => {
    mocks.activeShift = { id: 'cashier-shift' };
    mocks.bridge.reports.generateZReport.mockResolvedValue(report({
      integrity: { findings: [{
        ...blocker, reasonCode: 'partial_card_payment', paymentMethod: 'card', settledAmount: 10,
      }] },
    }));
    renderModal();
    fireEvent.click(await resolve());
    expect(await screen.findByRole('button', { name: en.modals.zReport.recordConfirmAction })).toBeInTheDocument();
    expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
  });

  it.each([
    ['an open shift', { staffReports: [{ staffId: 'cashier', staffName: 'Cashier', shiftStatus: 'active' }] }],
    ['an unreconciled drawer', { cashDrawer: { totalVariance: 0, unreconciledCount: 1 } }],
  ])('opens staff shift management for %s', async (_name, changes) => {
    const openStaff = vi.fn();
    window.addEventListener(PHONE_SHIFT_STAFF_OPEN_EVENT, openStaff);
    try {
      mocks.bridge.reports.generateZReport.mockResolvedValue(report(changes));
      renderModal();
      const action = 'staffReports' in changes
        ? await screen.findByRole('button', { name: en.modals.staffShift.manageActiveShift })
        : await resolve();
      if ('staffReports' in changes) {
        expect(action).toBe(primary());
        await waitFor(() => expect(document.querySelector('[data-z-blocker-row="staff"]')).toBeNull());
        expect(screen.getAllByText(i18n.t('modals.zReport.allStaffCheckoutSubtitle', { count: 1 }))).toHaveLength(1);
      }
      fireEvent.click(action);
      expect(openStaff).toHaveBeenCalledOnce();
      expect(mocks.close).toHaveBeenCalledOnce();
      expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener(PHONE_SHIFT_STAFF_OPEN_EVENT, openStaff);
    }
  });

  it('keeps separate staff and payment actions when both need attention', async () => {
    mocks.bridge.reports.generateZReport.mockResolvedValue(report({
      staffReports: [{ staffId: 'cashier', staffName: 'Cashier', shiftStatus: 'active' }],
      integrity: { findings: [{ ...blocker, orderStatus: 'pending' }] },
    }));
    renderModal();
    expect(await resolve()).toBe(primary());
    expect(document.querySelector('[data-z-blocker-row="staff"] button')).toBeTruthy();
    expect(screen.queryByRole('button', { name: en.modals.staffShift.manageActiveShift })).toBeNull();
    expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
  });

  it('opens cashier check-in for an order while the day gate blocks access', async () => {
    const checkIn = vi.fn();
    window.addEventListener(PHONE_SHIFT_STAFF_OPEN_EVENT, checkIn);
    try {
      mocks.bridge.reports.generateZReport.mockResolvedValue(report({ integrity: { findings: [blocker] } }));
      renderModal(true);
      fireEvent.click(await resolve());
      expect(checkIn).toHaveBeenCalledOnce();
      expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
    } finally {
      window.removeEventListener(PHONE_SHIFT_STAFF_OPEN_EVENT, checkIn);
    }
  });

  it.each([
    ['needs the cashier to check in', 'no_persisted_payment', en.modals.zReport.nextStep.startCashierShift],
    ['has a held correction', 'edit_settlement_not_saved', en.modals.zReport.nextStep.edit_settlement_not_saved],
    // The till sends no method for a paid order without payment rows, so this
    // is never a card record: the cashier gets the next step, nothing is recorded.
    ['is paid without a payment row', 'missing_local_payment_row', en.modals.zReport.nextStep.paid_orders_without_payment],
  ])('scrolls and focuses the first blocker and gives a next step when it %s', async (_name, reasonCode, nextStep) => {
    mocks.bridge.orders.getById = undefined;
    mocks.bridge.reports.generateZReport.mockResolvedValue(report({ integrity: { findings: [{ ...blocker, reasonCode }] } }));
    const scrollIntoView = vi.fn();
    const previous = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'scrollIntoView');
    Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', { configurable: true, value: scrollIntoView });
    try {
      renderModal();
      const button = await resolve();
      fireEvent.click(screen.getByRole('button', { name: en.modals.zReport.clarity.tabMoney }));
      fireEvent.click(button);
      expect(await screen.findByText(nextStep)).toHaveAttribute('role', 'status');
      expect(document.querySelector('[data-z-payment-blocker]')).toHaveFocus();
      expect(scrollIntoView).toHaveBeenCalledOnce();
      expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
    } finally {
      if (previous) Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', previous);
      else Reflect.deleteProperty(HTMLElement.prototype, 'scrollIntoView');
    }
  });

  it.each([true, false])('handles a native sync refusal with online = %s', async (online) => {
    mocks.bridge.sync.getNetworkStatus.mockResolvedValue({ isOnline: online });
    mocks.bridge.reports.submitZReport.mockResolvedValue({
      success: false, errorCode: 'SYNC_CLOSEOUT_BLOCKED', stageCode: 'pre_z_report_sync', syncItemCount: 1,
    });
    let finish!: (value: unknown) => void;
    mocks.processQueue.mockReturnValue(new Promise((resolveQueue) => { finish = resolveQueue; }));
    renderModal();
    const commit = await screen.findByRole('button', { name: en.modals.zReport.commitZReport });
    await waitFor(() => expect(commit).toBeEnabled());
    fireEvent.click(commit);
    const button = await resolve();
    expect(mocks.bridge.reports.submitZReport).toHaveBeenCalledOnce();
    expect(button).toBe(primary());
    expect(button).toBeEnabled();
    mocks.bridge.reports.submitZReport.mockClear();
    fireEvent.click(button);
    if (online) {
      expect(mocks.processQueue).toHaveBeenCalledOnce();
      expect(await screen.findByText(en.modals.zReport.nextStep.sending)).toBeVisible();
      fireEvent.click(button);
      expect(mocks.processQueue).toHaveBeenCalledOnce();
      await act(async () => { finish({ success: true, failed: 0, conflicts: 0, processed: 1 }); });
      await waitFor(() => expect(primary()).toHaveTextContent(en.modals.zReport.commitZReport));
    } else {
      expect(await screen.findByText(en.modals.zReport.nextStep.restoreConnection)).toBeVisible();
      expect(mocks.processQueue).not.toHaveBeenCalled();
    }
    expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
  });

  it.each([0, 1])('keeps a leased Z blocked after a successful pass processing %i rows', async (processed) => {
    mocks.bridge.reports.submitZReport.mockResolvedValue({
      success: false, errorCode: 'SYNC_CLOSEOUT_BLOCKED', stageCode: 'pre_z_report_sync', syncItemCount: 1,
    });
    mocks.processQueue.mockResolvedValue({ success: true, failed: 0, conflicts: 0, processed });
    mocks.bridge.sync.getUnsyncedFinancialSummary.mockResolvedValue({ totalUnsynced: 0, closeoutPending: 1 });
    renderModal();
    const commit = await screen.findByRole('button', { name: en.modals.zReport.commitZReport });
    await waitFor(() => expect(commit).toBeEnabled());
    fireEvent.click(commit);
    fireEvent.click(await resolve());
    expect(await screen.findByText(en.modals.zReport.nextStep.syncRemaining)).toBeVisible();
    expect(primary()).toHaveTextContent(en.modals.zReport.resolveBlockers);
    expect(screen.queryByText(en.modals.zReport.nextStep.syncFinished)).toBeNull();
    expect(mocks.bridge.reports.generateZReport).toHaveBeenCalledOnce();

    mocks.bridge.sync.getUnsyncedFinancialSummary.mockResolvedValue({ totalUnsynced: 0, closeoutPending: 0 });
    let refresh!: (result: unknown) => void;
    mocks.bridge.reports.generateZReport.mockReturnValueOnce(new Promise((done) => { refresh = done; }));
    fireEvent.click(primary());
    await waitFor(() => expect(mocks.bridge.reports.generateZReport).toHaveBeenCalledTimes(2));
    expect(screen.queryByText(en.modals.zReport.nextStep.syncFinished)).toBeNull();
    await act(async () => { refresh(report()); });
    expect(await screen.findByText(en.modals.zReport.nextStep.syncFinished)).toBeVisible();
    expect(primary()).toHaveTextContent(en.modals.zReport.commitZReport);
    expect(mocks.bridge.reports.submitZReport).toHaveBeenCalledOnce();
  });

  it.each([
    [{ repairReplayPending: true }, en.repairs.money.replayPending],
    [{ repairHandChecks: [{ operationId: 'op', takenAt: '2026-11-26T09:10:00Z' }] }, en.repairs.money.handCheck.action],
  ] as const)('does not announce sending finished when the refreshed Z still needs repair evidence (%j)', async (repair, instruction) => {
    mocks.bridge.reports.submitZReport.mockResolvedValue({
      success: false, errorCode: 'SYNC_CLOSEOUT_BLOCKED', stageCode: 'pre_z_report_sync', syncItemCount: 1,
    });
    mocks.processQueue.mockResolvedValue({ success: true, failed: 0, conflicts: 0, processed: 1 });
    renderModal();
    await waitFor(() => expect(primary()).toBeEnabled());
    fireEvent.click(primary());
    mocks.bridge.reports.generateZReport.mockResolvedValueOnce(report(repair));
    fireEvent.click(await resolve());
    expect(await screen.findByText(instruction)).toBeVisible();
    expect(screen.queryByText(en.modals.zReport.nextStep.syncFinished)).toBeNull();
    expect(primary()).toBeDisabled();
  });

  it('does not announce a refresh that failed after the backlog cleared', async () => {
    mocks.bridge.reports.submitZReport.mockResolvedValue({
      success: false, errorCode: 'SYNC_CLOSEOUT_BLOCKED', stageCode: 'post_z_report_sync', syncItemCount: 1,
    });
    mocks.processQueue.mockResolvedValue({ success: true, failed: 0, conflicts: 0, processed: 1 });
    renderModal();
    const commit = await screen.findByRole('button', { name: en.modals.zReport.commitZReport });
    await waitFor(() => expect(commit).toBeEnabled());
    fireEvent.click(commit);
    mocks.bridge.reports.generateZReport.mockResolvedValueOnce({ success: false });
    fireEvent.click(await resolve());
    await waitFor(() => expect(mocks.bridge.reports.generateZReport).toHaveBeenCalledTimes(2));
    expect(screen.queryByText(en.modals.zReport.nextStep.syncFinished)).toBeNull();
    expect(primary()).toHaveTextContent(en.modals.zReport.resolveBlockers);
  });

  it('keeps the primary action disabled while loading', () => {
    mocks.bridge.reports.generateZReport.mockReturnValue(new Promise(() => {}));
    renderModal();
    expect(primary()).toBeDisabled();
    fireEvent.click(primary());
    expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
  });

  it('keeps a locked terminal disabled even with blockers present', async () => {
    mocks.canExecute = false;
    mocks.bridge.reports.generateZReport.mockResolvedValue(report({ integrity: { findings: [blocker] } }));
    renderModal();
    await screen.findByText('#00001 · B01', { exact: false });
    expect(primary()).toBeDisabled();
    expect(primary()).toHaveTextContent(en.modals.zReport.commitZReport);
    fireEvent.click(primary());
    expect(mocks.bridge.reports.submitZReport).not.toHaveBeenCalled();
  });

  it('shows zero money in the cash flow in the zero grey, a balanced variance included', async () => {
    mocks.bridge.reports.generateZReport.mockResolvedValue(report({
      drawers: [{ drawerId: 'drawer', closedAt: '2026-11-26T22:00:00Z' }],
    }));
    renderModal();
    await waitFor(() => expect(primary()).toBeEnabled());
    const cashFlow = within(document.querySelector<HTMLElement>('[data-z-report-cash-flow]')!);
    // One zero grey on both tills (founder 26/11); the drawer variance follows #523's released Z.
    expect(cashFlow.getByText(en.modals.zReport.cashSales).nextElementSibling).toHaveClass('text-gray-600');
    expect(cashFlow.getByText(en.modals.zReport.variance).nextElementSibling).toHaveClass('text-gray-600');
  });
});
