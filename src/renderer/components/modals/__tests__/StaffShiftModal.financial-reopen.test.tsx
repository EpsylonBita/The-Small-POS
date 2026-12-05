/**
 * Salon simulation #90 (29/11/2026): on the Windows till a gift-card cashier closed her shift (close confirmed),
 * and a new «Έναρξη βάρδιας» in the same app session offered «Έλεγχος αρχικού ανοίγματος» with the closed shift's
 * opening (read-only amount); only a reload made it a normal opening. The modal kept that opening's key after the
 * check-in had used it, and a keyed status returns an opening whatever its state. Harness: the one of
 * StaffShiftModal.financial-opening.test.tsx (that suite is red for unrelated reasons), plus jsdom's missing
 * scrollIntoView.
 */
import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ShiftFinancialOpeningView } from '../../../../lib/ipc-contracts';

const fixture = vi.hoisted(() => ({
  scope: { organizationId: '10000000-0000-4000-8000-000000000001', branchId: '20000000-0000-4000-8000-000000000001', terminalId: 'register-public-01' },
  staffId: '30000000-0000-4000-8000-000000000001',
  sessionStaff: {} as any,
  getStatus: vi.fn(), setStaff: vi.fn(), setActiveShiftImmediate: vi.fn(), refreshActiveShift: vi.fn(), onClose: vi.fn(),
  t: (key: string, fallback?: string | { defaultValue?: string }) => typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key,
  bridge: {
    terminalConfig: { getTerminalId: vi.fn(), getBranchId: vi.fn(), getOrganizationId: vi.fn() },
    settings: { get: vi.fn(), updateLocal: vi.fn() },
    staffAuth: { refreshDirectory: vi.fn(), verifyCheckInPin: vi.fn() }, staffSchedule: { list: vi.fn() },
    shifts: { getActive: vi.fn(), getActiveForBranch: vi.fn(), getCheckInEligibility: vi.fn(), getActiveCashierByTerminal: vi.fn(), open: vi.fn(), getById: vi.fn() },
    shiftFinancialOpening: { begin: vi.fn(), status: vi.fn(), authorize: vi.fn(), clearAuthorization: vi.fn() },
    secureSession: { set: vi.fn(), clear: vi.fn() },
  },
}));
vi.mock('react-i18next', async (original) => ({ ...(await original<typeof import('react-i18next')>()), useTranslation: () => ({ t: fixture.t }) }));
vi.mock('../../../contexts/i18n-context', () => ({ useI18n: () => ({ language: 'en', setLanguage: vi.fn(), t: fixture.t }) }));
vi.mock('../../../contexts/shift-context', () => ({ useShift: () => ({ staff: fixture.sessionStaff, activeShift: null, isShiftActive: false,
  setStaff: fixture.setStaff, setActiveShiftImmediate: fixture.setActiveShiftImmediate, refreshActiveShift: fixture.refreshActiveShift }) }));
vi.mock('../../../hooks/useTerminalSettings', () => {
  const useTerminalSettings = () => ({ settings: {}, loading: false, error: null, refresh: vi.fn(),
    getSetting: (_category: string, key: string) => ({ organization_id: fixture.scope.organizationId, branch_id: fixture.scope.branchId, terminal_id: fixture.scope.terminalId })[key] });
  return { default: useTerminalSettings, useTerminalSettings };
});
vi.mock('../../../services/terminal-credentials', () => ({ getCachedTerminalCredentials: () => ({ ...fixture.scope, apiKey: '' }) }));
vi.mock('../../../services/GiftCardsApiService', () => ({ GiftCardsApiService: class { getStatus = fixture.getStatus; } }));
vi.mock('../../../utils/api-helpers', () => ({ posApiGet: vi.fn(async () => ({ success: false })) }));
vi.mock('../../../utils/fiscal-integration-entitlement', async (original) => ({ ...(await original<typeof import('../../../utils/fiscal-integration-entitlement')>()), loadFiscalOrderReportingEntitlement: vi.fn(async () => false) }));
vi.mock('../../../../lib', async (original) => ({ ...(await original<typeof import('../../../../lib')>()), getBridge: () => fixture.bridge }));
vi.mock('../../ui/pos-glass-components', async (original) => ({ ...(await original<typeof import('../../ui/pos-glass-components')>()),
  LiquidGlassModal: ({ isOpen, children, footer, onClose }: any) => isOpen ? <div><button aria-label="Dismiss modal" onClick={onClose} />{children}{footer}</div> : null }));

import { StaffShiftModal } from '../StaffShiftModal';
import { FINANCIAL_OPENING_CONFIRM_WAIT_MS } from '../financialOpeningTiming';
import { parseOpeningCents } from '../../../lib/financial-opening';
import { getSecureSessionSync, setSecureSession, __resetForTesting } from '../../../lib/secure-session-cache';
import { setBridge, resetBridge } from '../../../../lib/ipc-adapter';
import { configureSlowRunnerWaits, SLOW_RUNNER_TEST_TIMEOUT_MS } from '../../../test/slow-runner';

configureSlowRunnerWaits();
if (!(Element.prototype as any).scrollIntoView) (Element.prototype as any).scrollIntoView = () => {};

const bridge = fixture.bridge;
const props = { isOpen: true, onClose: fixture.onClose, mode: 'checkin' as const };
const role = { role_id: 'cashier-role', role_name: 'cashier', role_display_name: 'Cashier', is_primary: true };
const member = (id = fixture.staffId, name = 'Cashier Alice') => ({ id, name, first_name: name, last_name: '', role_name: 'cashier', roles: [role], can_login_pos: true, has_pin: true, is_active: true });
const capability = (currency: string | null = 'CHF') => ({ ok: true, data: { enabled: true, moduleEnabled: true, terminalEnabled: true, configured: true, unavailable: false, currency } });
function opening(patch: Partial<ShiftFinancialOpeningView> = {}): ShiftFinancialOpeningView {
  return { openingKey: '40000000-0000-4000-8000-000000000001', shiftId: '50000000-0000-4000-8000-000000000001',
    drawerId: '60000000-0000-4000-8000-000000000001', staffId: fixture.staffId, ...fixture.scope,
    openingCents: 1250, currency: 'CHF', businessDate: '2026-09-29', checkedInAt: '2026-09-29T08:10:11.000Z',
    isDayStart: true, calculationVersion: 2, state: 'pending', usable: false,
    hostedAuthorization: { state: 'authorized', expiresAt: '2026-09-29T16:10:11.000Z' }, lastPendingCode: null, drawer: null, ...patch };
}
function shift(original: ShiftFinancialOpeningView) {
  return { id: original.shiftId, staff_id: original.staffId, staff_name: 'Cashier Alice', branch_id: original.branchId,
    terminal_id: original.terminalId, role_type: 'cashier', check_in_time: original.checkedInAt, opening_cash_amount: original.openingCents / 100,
    status: 'active', total_orders_count: 0, total_sales_amount: 0, total_cash_sales: 0, total_card_sales: 0,
    created_at: original.checkedInAt, updated_at: original.checkedInAt };
}
function deferred<T = any>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((yes) => { resolve = yes; });
  return { promise, resolve };
}
let nativeOriginal: ShiftFinancialOpeningView | undefined;
let mainSession: Record<string, string>;
async function enterCash(name = 'Cashier Alice') {
  fireEvent.click(await screen.findByRole('button', { name: new RegExp(name) }));
  const digit = await screen.findByRole('button', { name: '1', exact: true });
  for (let count = 0; count < 4; count += 1) fireEvent.click(digit);
  fireEvent.click(screen.getByRole('button', { name: 'modals.staffShift.continue' }));
  fireEvent.click(await screen.findByRole('button', { name: /cashier.*modals.staffShift.cashierRoleHelper/i }));
  await screen.findByTestId('staff-cash-section');
  await waitFor(() => expect(screen.queryByText('modals.staffShift.financialOpeningChecking')).toBeNull());
}
function cash(value = '1250') {
  const input = within(screen.getByTestId('staff-cash-section')).getByRole('textbox');
  fireEvent.change(input, { target: { value } });
  return input;
}
function submit() { fireEvent.click(screen.getByRole('button', { name: 'modals.staffShift.startShift' })); }
function resume() { fireEvent.click(screen.getByRole('button', { name: 'modals.staffShift.financialOpeningResume' })); }
function unpublished() {
  expect(bridge.shifts.open).not.toHaveBeenCalled();
  expect(fixture.setStaff).not.toHaveBeenCalled();
  expect(fixture.setActiveShiftImmediate).not.toHaveBeenCalled();
  expect(fixture.refreshActiveShift).not.toHaveBeenCalled();
}

describe('StaffShiftModal gift-card cashier reopens in the same session (#90)', { timeout: SLOW_RUNNER_TEST_TIMEOUT_MS }, () => {
  beforeEach(async () => {
    vi.resetAllMocks(); nativeOriginal = undefined;
    fixture.scope.organizationId = '10000000-0000-4000-8000-000000000001';
    fixture.scope.branchId = '20000000-0000-4000-8000-000000000001'; fixture.scope.terminalId = 'register-public-01';
    fixture.sessionStaff = { staffId: '70000000-0000-4000-8000-000000000001', ...fixture.scope };
    mainSession = { ...fixture.scope, staffId: fixture.sessionStaff.staffId, sessionId: 'main-login-session' };
    setBridge(bridge as any);
    __resetForTesting();
    await setSecureSession(mainSession);
    bridge.secureSession.set.mockClear();
    bridge.terminalConfig.getOrganizationId.mockImplementation(async () => fixture.scope.organizationId);
    bridge.terminalConfig.getBranchId.mockImplementation(async () => fixture.scope.branchId);
    bridge.terminalConfig.getTerminalId.mockImplementation(async () => fixture.scope.terminalId);
    const members = [member(), member('30000000-0000-4000-8000-000000000002', 'Cashier Bob')];
    bridge.settings.get.mockResolvedValue(JSON.stringify({ branch_id: fixture.scope.branchId, staff: members }));
    bridge.settings.updateLocal.mockResolvedValue({ success: true });
    bridge.staffSchedule.list.mockResolvedValue({ success: true, data: { staff: members } });
    bridge.staffAuth.refreshDirectory.mockResolvedValue({ success: true, currentTerminalId: fixture.scope.terminalId, staff: [] });
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue({ success: true });
    bridge.shifts.getActive.mockResolvedValue(null); bridge.shifts.getActiveForBranch.mockResolvedValue([]);
    bridge.shifts.getCheckInEligibility.mockResolvedValue({ requiresCashierFirst: false });
    bridge.shifts.getActiveCashierByTerminal.mockResolvedValue({ id: 'ordinary-cashier' });
    fixture.getStatus.mockResolvedValue(capability());
    bridge.shiftFinancialOpening.status.mockImplementation(async () => ({ success: true, openings: nativeOriginal ? [nativeOriginal] : [] }));
    bridge.shiftFinancialOpening.begin.mockImplementation(async (input) => {
      nativeOriginal = opening({ openingKey: input.openingKey, openingCents: input.openingCents, currency: input.currency });
      return { success: true, opening: nativeOriginal };
    });
    bridge.shiftFinancialOpening.authorize.mockImplementation(async () => {
      nativeOriginal = { ...nativeOriginal!, hostedAuthorization: { state: 'authorized', expiresAt: null } };
      return { success: true, opening: nativeOriginal };
    });
    bridge.shiftFinancialOpening.clearAuthorization.mockImplementation(async () => {
      if (nativeOriginal) nativeOriginal = { ...nativeOriginal, hostedAuthorization: { state: 'required', expiresAt: null } };
      return { success: true };
    });
    bridge.shifts.getById.mockImplementation(async () => nativeOriginal ? { success: true, data: shift(nativeOriginal) } : null);
  });
  afterEach(() => {
    cleanup();
    expect(getSecureSessionSync()).toEqual(mainSession);
    expect(bridge.secureSession.set).not.toHaveBeenCalled();
    expect(bridge.secureSession.clear).not.toHaveBeenCalled();
    __resetForTesting(); resetBridge(); localStorage.clear();
  });

  it('opens a fresh original after the first shift used its opening', async () => {
    // Native side: a keyed status returns that opening whatever its state; a keyless one lists only open
    // openings (gift_financial_opening.rs, status_in → load_open_intents_for_scope). Once the check-in used it,
    // the opening is no longer open.
    let used = false;
    bridge.shiftFinancialOpening.status.mockImplementation(async (input?: { openingKey?: string }) => ({ success: true,
      openings: nativeOriginal && (input?.openingKey === nativeOriginal.openingKey || !used) ? [nativeOriginal] : [] }));
    bridge.shiftFinancialOpening.begin.mockImplementation(async (input) => {
      nativeOriginal = opening({ openingKey: input.openingKey, openingCents: input.openingCents, currency: input.currency,
        state: 'confirmed_usable', usable: true });
      return { success: true, opening: nativeOriginal };
    });
    const view = render(<StaffShiftModal {...props} />); await enterCash(); cash(); submit();
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledTimes(1));
    const first = nativeOriginal!.openingKey;
    used = true;

    // The shift ends; later in the same session the same cashier starts again, with the same modal mounted.
    view.rerender(<StaffShiftModal {...props} isOpen={false} />);
    bridge.shiftFinancialOpening.status.mockClear();
    view.rerender(<StaffShiftModal {...props} />); await enterCash();
    await waitFor(() => expect(bridge.shiftFinancialOpening.status).toHaveBeenCalled());
    // Asked without the old key, so the used opening is not offered again.
    expect(bridge.shiftFinancialOpening.status.mock.calls.every(([input]) => !input?.openingKey)).toBe(true);
    expect(screen.queryByRole('button', { name: 'modals.staffShift.financialOpeningResume' })).toBeNull();
    const input = within(screen.getByTestId('staff-cash-section')).getByRole('textbox');
    expect(input).not.toHaveAttribute('readonly');
    cash('2000'); submit();
    await waitFor(() => expect(bridge.shiftFinancialOpening.begin).toHaveBeenCalledTimes(2));
    expect(bridge.shiftFinancialOpening.begin.mock.calls[1][0]).toEqual(expect.objectContaining({ openingCents: 2000 }));
    expect(bridge.shiftFinancialOpening.begin.mock.calls[1][0].openingKey).not.toEqual(first);
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledTimes(2));
  });

  it('still keeps the key of an opening whose reply was lost (unchanged)', async () => {
    bridge.shiftFinancialOpening.begin.mockImplementation(async (input) => {
      nativeOriginal = opening({ openingKey: input.openingKey }); throw new Error('lost IPC reply');
    });
    const view = render(<StaffShiftModal {...props} />); await enterCash(); cash(); submit();
    await screen.findByText('modals.staffShift.financialOpeningUnknown'); const key = nativeOriginal!.openingKey;
    view.rerender(<StaffShiftModal {...props} isOpen={false} />);
    bridge.shiftFinancialOpening.status.mockClear();
    view.rerender(<StaffShiftModal {...props} />); await enterCash();
    await waitFor(() => expect(bridge.shiftFinancialOpening.status).toHaveBeenCalledWith({ openingKey: key }));
    await screen.findByRole('button', { name: 'modals.staffShift.financialOpeningResume' });
  });

  // Salon #90, second part (Windows till, 30/11 00:08): every opening stopped at «Εκκρεμεί η επιβεβαίωση» with
  // «Έλεγχος αρχικού ανοίγματος», although the sync native begin schedules confirmed it a moment later.
  it('opens with one press when the sync confirms the new opening a moment later', async () => {
    let polls = 0;
    bridge.shiftFinancialOpening.status.mockImplementation(async (input?: { openingKey?: string }) => {
      if (input?.openingKey && nativeOriginal && nativeOriginal.state === 'pending' && ++polls >= 2) {
        nativeOriginal = { ...nativeOriginal, state: 'confirmed_usable', usable: true };
      }
      return { success: true, openings: nativeOriginal ? [nativeOriginal] : [] };
    });
    render(<StaffShiftModal {...props} />); await enterCash(); cash('2000'); submit();
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledTimes(1), { timeout: 6000 });
    expect(bridge.shiftFinancialOpening.begin).toHaveBeenCalledTimes(1);
    expect(screen.queryByText('modals.staffShift.financialOpeningPending')).toBeNull();
    expect(fixture.setActiveShiftImmediate).toHaveBeenCalledTimes(1);
  });

  it('still pending after the wait, it says so as before', async () => {
    render(<StaffShiftModal {...props} />); await enterCash(); cash('2000'); submit();
    expect(await screen.findAllByText('modals.staffShift.financialOpeningPending', {}, { timeout: FINANCIAL_OPENING_CONFIRM_WAIT_MS + 4000 })).not.toHaveLength(0);
    expect(fixture.onClose).not.toHaveBeenCalled();
    expect(bridge.shiftFinancialOpening.begin).toHaveBeenCalledTimes(1);
    expect(fixture.setActiveShiftImmediate).not.toHaveBeenCalled();
  });
});
