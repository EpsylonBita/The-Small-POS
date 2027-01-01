import { beforeEach, expect, it, vi } from 'vitest';
const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
import { CHANNEL_MAP, TauriBridge } from '../ipc-adapter';

beforeEach(() => { invoke.mockReset(); });

it('keeps readiness on the Z request and reads outstanding closeout items locally', async () => {
  const bridge = new TauriBridge();
  await bridge.sync.getNetworkStatus();
  expect(invoke).toHaveBeenLastCalledWith('sync_get_network_status', undefined);
  await bridge.sync.getNetworkStatus('closeout');
  expect(invoke).toHaveBeenLastCalledWith('sync_get_network_status', { arg0: 'closeout' });
  invoke.mockResolvedValueOnce({ totalUnsynced: 0, closeoutPending: 1 });
  expect(await bridge.sync.getUnsyncedFinancialSummary()).toEqual({ totalUnsynced: 0, closeoutPending: 1 });
  expect(invoke).toHaveBeenLastCalledWith('sync_get_unsynced_financial_summary', undefined);
  expect(invoke).toHaveBeenCalledTimes(3);
});

// The Z export reads the stored Zs (founder, 14/10/2026) through the two
// existing native commands `zreport_list` / `zreport_get` (lib.rs).
it('lists the stored Zs through zreport_list, the last 30 days without a filter', async () => {
  const response = { success: true, reports: [{ id: 'zr-1' }], count: 1 };
  invoke.mockResolvedValue(response);
  const bridge = new TauriBridge();

  expect(await bridge.reports.listZReports()).toEqual(response);
  expect(invoke).toHaveBeenLastCalledWith('zreport_list', undefined);

  await bridge.reports.listZReports({ startDate: '2026-10-01', endDate: '2026-10-14' });
  expect(invoke).toHaveBeenLastCalledWith('zreport_list', { arg0: { startDate: '2026-10-01', endDate: '2026-10-14' } });
  expect(CHANNEL_MAP['zreport:list']).toBe('reports.listZReports');
});

it('reads one stored Z by id through zreport_get and keeps a refusal a refusal', async () => {
  invoke.mockResolvedValueOnce({ success: true, report: { id: 'zr-7' } });
  const bridge = new TauriBridge();

  expect(await bridge.reports.getZReport({ zReportId: 'zr-7' })).toEqual({ success: true, report: { id: 'zr-7' } });
  expect(invoke).toHaveBeenLastCalledWith('zreport_get', { arg0: { zReportId: 'zr-7' } });
  expect(CHANNEL_MAP['zreport:get']).toBe('reports.getZReport');

  invoke.mockRejectedValueOnce('Z-report not found: zr-missing');
  await expect(bridge.reports.getZReport({ zReportId: 'zr-missing' })).rejects.toBe('Z-report not found: zr-missing');
});
