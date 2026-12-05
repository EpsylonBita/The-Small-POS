import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import i18next from 'i18next';
import { I18nextProvider } from 'react-i18next';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

// Hotel simulation #59 (28/11/2026): the four orders charged to guest rooms (39,50 EUR) read as a
// red «Difference» in the Z's reconciliation, as if the money were missing. They are paid at
// checkout; the reconciliation now names them on their own line and does not colour them.

const mock = vi.hoisted(() => {
  const generateZReport = vi.fn();
  const submitZReport = vi.fn();
  const applyEditSettlement = vi.fn();
  const confirmPrivilegedAction = vi.fn();
  const bridge = {
    reports: {
      generateZReport,
      submitZReport,
      printZReport: vi.fn(),
      resolvePaymentBlocker: vi.fn(),
    },
    payments: { saveUnsavedPayments: vi.fn(), resolveUnsavedPayment: vi.fn(), resolveSetAsidePayment: vi.fn() },
    orders: { applyEditSettlement },
    auth: { logout: vi.fn(), confirmPrivilegedAction },
  };
  return {
    bridge,
    generateZReport,
    submitZReport,
    applyEditSettlement,
    confirmPrivilegedAction,
    clearShift: vi.fn(),
    features: {
      isFeatureEnabled: () => true,
      isMainTerminal: true,
      isMobileWaiter: false,
      loading: false,
      parentTerminalId: null,
    },
  };
});

vi.mock('../../../../lib', () => ({
  getBridge: () => mock.bridge,
  onEvent: vi.fn(),
  offEvent: vi.fn(),
}));
vi.mock('../../../contexts/shift-context', () => ({
  useShift: () => ({
    clearShift: mock.clearShift,
    staff: { databaseStaffId: 'staff-manager-1' },
    activeShift: { id: 'shift-1', staff_id: 'staff-manager-1' },
  }),
}));
vi.mock('../../../contexts/theme-context', () => ({
  useTheme: () => ({ resolvedTheme: 'light' }),
}));
vi.mock('../../../hooks/useFeatures', () => ({
  useFeatures: () => mock.features,
}));
vi.mock('../../../services/SyncQueueBridge', () => ({
  getSyncQueueBridge: () => ({ retryModule: vi.fn(), processQueue: vi.fn() }),
}));
vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ children, header, isOpen, title }: any) =>
    isOpen ? (
      <div>
        {typeof title === 'string' && title ? <h2>{title}</h2> : null}
        {header}
        {children}
      </div>
    ) : null,
  POSGlassButton: ({ children, onClick, disabled }: any) => (
    <button type="button" onClick={onClick} disabled={disabled}>
      {children}
    </button>
  ),
  POSGlassInput: (props: any) => <input {...props} />,
}));

import { localeBundles } from '../../../../locales/bundles';
import ZReportModal from '../ZReportModal';

const LOCALES = { en: localeBundles.en, el: localeBundles.el, sq: localeBundles.sq } as const;
type Lng = keyof typeof LOCALES;

const createI18n = async (lng: Lng) => {
  const instance = i18next.createInstance();
  await instance.init({
    lng,
    fallbackLng: 'en',
    resources: Object.fromEntries(
      Object.entries(LOCALES).map(([code, translation]) => [code, { translation }]),
    ),
    interpolation: { escapeValue: false },
  });
  return instance;
};

const report = {
  success: true,
  data: {
    date: '2026-11-28',
    sales: { totalOrders: 8, totalSales: 272.9, cashSales: 133.4, cardSales: 100 },
    cashDrawer: { totalVariance: 0, totalCashDrops: 0, unreconciledCount: 0, openingTotal: 100, driverCashGiven: 0, driverCashReturned: 0 },
    expenses: { total: 0, items: [], pendingCount: 0 },
    staffReports: [],
    integrity: {
      orderTurnover: 272.9,
      paymentCoverage: 233.4,
      difference: 39.5,
      explainedDifference: 39.5,
      unexplainedDifference: 0,
      chargedToRoom: { orders: 4, amount: 39.5 },
      uncoveredAmount: 0,
      excessAmount: 0,
      blockingFindings: 0,
      warningFindings: 0,
      findingsByReason: [],
      findings: [],
      reconciled: true,
    },
  },
};

describe('ZReportModal room charges in the reconciliation', { timeout: 20_000 }, () => {
  beforeEach(() => mock.generateZReport.mockReset());
  afterEach(() => cleanup());

  it('names the orders charged to rooms and does not show them as a gap', async () => {
    mock.generateZReport.mockResolvedValue(report);
    const i18n = await createI18n('el');
    render(
      <I18nextProvider i18n={i18n}>
        <ZReportModal isOpen onClose={() => {}} branchId="branch-1" date="2026-11-28" />
      </I18nextProvider>,
    );
    const line = await screen.findByText(/χρεώθηκαν σε δωμάτια/);
    expect(line.textContent).toMatch(/39[.,]50/);
    const difference = screen.getByText(i18n.t('modals.zReport.reconciliationDifference')).parentElement!;
    expect(difference.innerHTML).not.toContain('text-rose-500');
  });

  it('shows repair settlements and line discounts and adds every recorded drawer term', async () => {
    mock.generateZReport.mockResolvedValue({
      ...report,
      data: {
        ...report.data,
        currency: 'EUR',
        sales: { ...report.data.sales, discountsTotal: 2.98, byType: { repair: { count: 1, total: 129 } } },
        cashDrawer: { ...report.data.cashDrawer, cashSales: 186.38, totalRefunds: 13.41, expected: 267.97 },
        expenses: { ...report.data.expenses, total: 5 },
        tenderReconciliation: {
          version: 1,
          lines: [{ tender: 'card', receivedCents: 1990, refundedCents: 0, keptCents: 1990 }],
        },
      },
    });
    const i18n = await createI18n('en');
    render(
      <I18nextProvider i18n={i18n}>
        <ZReportModal isOpen onClose={() => {}} branchId="branch-1" date="2026-11-28" />
      </I18nextProvider>,
    );
    fireEvent.click(await screen.findByRole('button', { name: i18n.t('modals.zReport.clarity.tabMoney') }));
    expect(await screen.findByText(i18n.t('modals.zReport.repairSettlements'))).toBeTruthy();
    expect(screen.getByText(i18n.t('modals.zReport.salesDiscounts')).parentElement?.textContent).toMatch(/2[.,]98/);
    const equation = screen.getByText(i18n.t('modals.zReport.moneyReconciliation')).closest('section')!;
    expect(within(equation).getByText(i18n.t('modals.zReport.cashRefunds')).parentElement?.textContent).toMatch(/13[.,]41/);
    expect(equation.textContent).toMatch(/267[.,]97/);
    const card = screen.getByTestId('z-tender-card');
    const refunded = within(card).getByText(i18n.t('modals.zReport.tenderReconciliation.refunded')).nextElementSibling;
    expect(refunded?.classList).toContain('text-gray-600');
  });
});
