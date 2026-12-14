import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import ZReportModal from '../ZReportModal';
import { goldenCase, storedRowFromGolden } from '../../../utils/__tests__/zReportExportKit';

// «Υπηρεσίες» (founder 29/11/2026): a sale of services is its own order type. The Z window's Orders tab
// offers its own type chip, only on a day that has such sales, so every other Z keeps its chips.

const mocks = vi.hoisted(() => {
  const translate = (key: string, fallbackOrOptions?: unknown): string => {
    const options = fallbackOrOptions && typeof fallbackOrOptions === 'object'
      ? (fallbackOrOptions as Record<string, unknown>)
      : {};
    const template = typeof fallbackOrOptions === 'string'
      ? fallbackOrOptions
      : typeof options.defaultValue === 'string'
        ? options.defaultValue
        : key;
    return template.replace(/\{\{(\w+)\}\}/g, (_match, name: string) => String(options[name] ?? ''));
  };
  return {
    translate,
    bridge: {
      reports: {
        generateZReport: vi.fn(),
        printZReport: vi.fn(),
        submitZReport: vi.fn(),
        resolvePaymentBlocker: vi.fn(),
        listZReports: vi.fn(),
        getZReport: vi.fn(),
      },
      auth: { logout: vi.fn(async () => ({ success: true })) },
    },
  };
});

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: mocks.translate, i18n: { language: 'en', changeLanguage: vi.fn() } }),
  initReactI18next: { type: '3rdParty', init: () => undefined },
  Trans: ({ children }: { children?: unknown }) => children,
}));
vi.mock('../../../../lib', () => ({
  getBridge: () => mocks.bridge,
  onEvent: vi.fn(),
  offEvent: vi.fn(),
}));
vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', setLanguage: vi.fn(), t: mocks.translate }),
}));
vi.mock('../../../hooks/useBlockerRegistration', () => ({ useBlockerRegistration: () => undefined }));
vi.mock('../../../contexts/shift-context', () => ({ useShift: () => ({ clearShift: vi.fn() }) }));
vi.mock('../../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'dark', theme: 'dark' }) }));
vi.mock('../../../hooks/useFeatures', () => ({
  useFeatures: () => ({
    isFeatureEnabled: () => true,
    isMainTerminal: true,
    isMobileWaiter: false,
    loading: false,
    parentTerminalId: null,
  }),
}));
vi.mock('../../../utils/session-utils', () => ({ clearBusinessDayStorage: vi.fn() }));

const takeaway = goldenCase('desktop-takeaway-chf');
const storedRow = storedRowFromGolden(takeaway);
const baseOrder = takeaway.data.dayOrders[0];
const withOrders = (orders: Array<Record<string, unknown>>) => ({
  ...takeaway.data, terminalId: 'terminal-zh-01', terminalName: 'Kasse 1', dayOrders: orders,
});

beforeEach(() => {
  mocks.bridge.reports.generateZReport.mockReset();
  mocks.bridge.reports.listZReports.mockReset().mockResolvedValue({ success: true, reports: [storedRow], count: 1 });
  mocks.bridge.reports.getZReport.mockReset().mockResolvedValue({ success: true, report: storedRow });
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const openOrdersTab = async (report: unknown) => {
  mocks.bridge.reports.generateZReport.mockResolvedValue({ success: true, data: report });
  render(<ZReportModal isOpen onClose={vi.fn()} branchId="branch-zh" />);
  await waitFor(() => expect(mocks.bridge.reports.generateZReport).toHaveBeenCalled());
  fireEvent.click(await screen.findByRole('button', { name: /^modals\.zReport\.orders/ }));
};

describe('ZReportModal «Υπηρεσίες» order-type chip', () => {
  it('offers «Υπηρεσίες» on a day with service sales and shows only those under it', async () => {
    await openOrdersTab(withOrders([
      { ...baseOrder, id: 'o-pickup', orderNumber: 'ORD-PICKUP-1', orderType: 'pickup' },
      { ...baseOrder, id: 'o-service', orderNumber: 'ORD-SERVICE-2', orderType: 'service' },
    ]));
    const chip = await screen.findByRole('button', { name: 'modals.zReport.orderTypes.services' });
    // Each row names its order by the order-card number (formatGridOrderNumber): «#01» and «#02».
    expect(screen.getByText('#01')).toBeInTheDocument();
    fireEvent.click(chip);
    expect(screen.getByText('#02')).toBeInTheDocument();
    expect(screen.queryByText('#01')).toBeNull();
    // «Παραλαβή» does not count a sale of services.
    fireEvent.click(screen.getByRole('button', { name: 'modals.zReport.filters.pickup' }));
    expect(screen.getByText('#01')).toBeInTheDocument();
    expect(screen.queryByText('#02')).toBeNull();
  });

  it('keeps tender and type filters independent and exposes the visible order count', async () => {
    await openOrdersTab(withOrders([
      { ...baseOrder, id: 'pickup-cash', orderNumber: 'PICKUP-1', orderType: 'pickup', paymentMethod: 'cash' },
      { ...baseOrder, id: 'pickup-card', orderNumber: 'PICKUP-2', orderType: 'pickup', paymentMethod: 'card' },
      { ...baseOrder, id: 'table-card', orderNumber: 'TABLE-3', orderType: 'dine-in', paymentMethod: 'card' },
    ]));
    const table = await screen.findByRole('table', { name: 'modals.zReport.orderDetails' });
    expect(within(table).getAllByRole('columnheader')).toHaveLength(6);
    expect(within(table).getAllByRole('rowheader')).toHaveLength(3);
    const types = screen.getByRole('group', { name: 'modals.zReport.type' });
    const payments = screen.getByRole('group', { name: 'modals.zReport.payment' });
    const pickup = within(types).getByRole('button', { name: 'modals.zReport.filters.pickup' });
    const card = within(payments).getByRole('button', { name: 'modals.zReport.filters.card' });
    fireEvent.click(pickup);
    expect(screen.getByText('2 / 3')).toBeInTheDocument();
    fireEvent.click(card);
    expect(pickup).toHaveAttribute('aria-pressed', 'true');
    expect(card).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('1 / 3')).toBeInTheDocument();
    expect(within(table).getAllByRole('rowheader')).toHaveLength(1);
    expect(within(table).getByRole('rowheader')).toHaveTextContent('#02');
    fireEvent.click(within(payments).getByRole('button', { name: 'modals.zReport.filters.platform' }));
    expect(screen.getByText('0 / 3')).toBeInTheDocument();
    expect(screen.getByText('modals.zReport.noOrdersMatchFilter')).toBeInTheDocument();
  });

  it('keeps the chips of a day without service sales unchanged', async () => {
    await openOrdersTab(withOrders([{ ...baseOrder, id: 'o-pickup', orderNumber: 'ORD-PICKUP-1', orderType: 'pickup' }]));
    await screen.findByRole('button', { name: 'modals.zReport.filters.pickup' });
    expect(screen.queryByRole('button', { name: 'modals.zReport.orderTypes.services' })).toBeNull();
  });
});
