import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import ReportsPage from '../ReportsPage';

const state = vi.hoisted(() => ({
  reports: {
    getTodayStatistics: vi.fn(),
    getSalesTrend: vi.fn(),
    getTopItems: vi.fn(),
    getHourlySales: vi.fn(),
    getPaymentMethodBreakdown: vi.fn(),
    getOrderTypeBreakdown: vi.fn(),
  },
  staff: { organizationId: 'org', terminalId: 'terminal', branchId: 'one' },
  t: (key: string) => key,
  csv: vi.fn(),
  error: vi.fn(),
}));
vi.mock('../../../lib', () => ({ getBridge: () => ({ reports: state.reports }) }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: state.t }) }));
vi.mock('react-hot-toast', () => ({ toast: { error: state.error } }));
vi.mock('../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'dark' }) }));
vi.mock('../../contexts/shift-context', () => ({ useShift: () => ({ staff: state.staff }) }));
vi.mock('../../hooks/useEndOfDayStatus', () => ({
  useEndOfDayStatus: () => ({ endOfDayStatus: { pendingReportDate: '2026-09-01' }, isPendingLocalSubmit: true }),
}));
vi.mock('../../utils/format', () => ({ formatCurrency: (amount: number) => 'money-' + amount, formatDate: String }));
vi.mock('../../utils/reportExport', () => ({ exportArrayToCSV: state.csv }));
vi.mock('../../components/ui/DeferredModal', () => ({ DeferredModal: ({ children }: any) => (
  <React.Suspense fallback={null}>{children}</React.Suspense>
) }));
vi.mock('../../components/modals/ZReportModal', () => ({
  default: ({ branchId, date, lockDate }: any) => <p>{branchId}-{date}-{String(lockDate)}</p>,
}));

const deferred = () => {
  let resolve!: (value: unknown) => void;
  const promise = new Promise(yes => { resolve = yes; });
  return { promise, resolve };
};
const daily = { success: true, totalOrders: 4, completedOrders: 3, totalSales: 30, averageOrderValue: 7.5 };
const exportButton = () => screen.getByRole('button', { name: 'reports.actions.exportCSV' });

describe('Reports page loading', () => {
  beforeEach(() => {
    vi.stubGlobal('ResizeObserver', class {
      observe() {}
      unobserve() {}
      disconnect() {}
    });
    state.staff.branchId = 'one';
    state.reports.getTodayStatistics.mockReset().mockResolvedValue(daily);
    state.reports.getTopItems.mockReset().mockResolvedValue({ data: [] });
    state.reports.getHourlySales.mockReset().mockResolvedValue({ data: [] });
    state.reports.getPaymentMethodBreakdown.mockReset().mockResolvedValue({
      data: { cash: { count: 1, total: 4 }, card: { count: 3, total: 26 } },
    });
    state.reports.getOrderTypeBreakdown.mockReset().mockResolvedValue({
      data: { delivery: { count: 2, total: 18 }, instore: { count: 2, total: 12 } },
    });
  });
  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it('shows daily KPIs before the slow optional queries and exports only the open day', async () => {
    const items = deferred();
    state.reports.getTopItems.mockReturnValueOnce(items.promise);
    render(<ReportsPage />);
    expect(await screen.findByText('money-7.5')).toBeTruthy();
    expect(screen.getByText('75%')).toBeTruthy();
    expect(screen.queryByText('money-0')).toBeNull();
    expect(state.reports.getHourlySales).not.toHaveBeenCalled();
    await act(async () => { items.resolve({ data: [] }); });
    expect(screen.getByText('reports.period.sinceLastZ')).toBeTruthy();
    expect(state.reports.getSalesTrend).not.toHaveBeenCalled();
    fireEvent.click(exportButton());
    expect(state.csv).toHaveBeenCalledWith([{
      'reports.table.date': 'reports.period.sinceLastZ', 'reports.table.orders': 4,
      'reports.table.revenue': 30, 'reports.table.avgOrder': 7.5,
    }], 'sales-report.csv');
  });

  it('fences the previous branch even if a previous detail query is still pending', async () => {
    const old = deferred();
    state.reports.getTopItems.mockReturnValueOnce(old.promise);
    const view = render(<ReportsPage />);
    await screen.findByText('money-30');
    state.staff.branchId = 'two';
    state.reports.getTodayStatistics.mockResolvedValueOnce({ data: { ...daily, totalSales: 44 } });
    view.rerender(<ReportsPage />);
    expect(screen.queryByText('money-30')).toBeNull();
    await screen.findByText('money-44');
    await act(async () => { old.resolve({ data: [] }); });
    expect(state.reports.getHourlySales).toHaveBeenCalledTimes(1);
    expect(state.reports.getHourlySales).toHaveBeenCalledWith({ branchId: 'two' });
  });

  it('survives missing optional commands, refreshes on demand and retains the pending Z date', async () => {
    state.reports.getHourlySales.mockRejectedValueOnce(new Error('unsupported'));
    state.reports.getPaymentMethodBreakdown.mockResolvedValueOnce({ success: false });
    render(<ReportsPage />);
    await screen.findByText('money-18');
    expect(screen.queryByText('money-0')).toBeNull();
    const refresh = screen.getByRole('button', { name: 'reports.actions.refresh' });
    await waitFor(() => expect(refresh).toBeEnabled());
    fireEvent.click(refresh);
    expect(await screen.findByText('money-26')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'reports.actions.generateZReport' }));
    expect(await screen.findByText('one-2026-09-01-true')).toBeTruthy();
  });

  it('never sends an unscoped report read', () => {
    state.staff.branchId = ' ';
    render(<ReportsPage />);
    expect(screen.getByRole('alert')).toBeTruthy();
    expect(state.reports.getTodayStatistics).not.toHaveBeenCalled();
    expect(state.reports.getSalesTrend).not.toHaveBeenCalled();
  });

  it('replaces the daily data after midnight while retaining the open Z form', async () => {
    vi.setSystemTime(new Date(2026, 8, 1, 23, 59));
    const view = render(<ReportsPage />);
    await screen.findByText('money-30');
    fireEvent.click(screen.getByRole('button', { name: 'reports.actions.generateZReport' }));
    const form = await screen.findByText('one-2026-09-01-true');
    vi.setSystemTime(new Date(2026, 8, 2, 0, 1));
    state.reports.getTodayStatistics.mockResolvedValueOnce({ ...daily, totalSales: 42 });
    view.rerender(<ReportsPage />);
    expect(screen.queryByText('money-30')).toBeNull();
    await screen.findByText('money-42');
    expect(screen.getByText('one-2026-09-01-true')).toBe(form);
  });
});
