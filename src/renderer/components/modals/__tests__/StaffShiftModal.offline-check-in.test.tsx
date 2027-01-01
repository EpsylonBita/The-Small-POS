/**
 * The desktop's staff check-in without a connection (founder decision
 * 13/10/2026, Android parity with PR #356). The native verify asks the server
 * first; only when it cannot be reached does the till check the PIN itself
 * and answer `source: 'offline'`. Then every role opens (founder, 15/10/2026),
 * a gift-card store's cashier opens an ordinary drawer flagged for the
 * server's review (founder, 21/10/2026, Ω7), and the renderer never handles a
 * PIN hash or writes the staff directory cache.
 */
import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const fixture = vi.hoisted(() => ({
  scope: { organizationId: '10000000-0000-4000-8000-000000000001', branchId: '20000000-0000-4000-8000-000000000001', terminalId: 'register-public-01' },
  staffId: '30000000-0000-4000-8000-000000000001',
  getStatus: vi.fn(), setStaff: vi.fn(), setActiveShiftImmediate: vi.fn(), refreshActiveShift: vi.fn(), onClose: vi.fn(),
  toast: vi.fn(),
  currentShift: null as any,
  operator: null as { staffId: string; signedInAt?: string } | null,
  t: (key: string, fallback?: string | { defaultValue?: string }) => typeof fallback === 'string' ? fallback : fallback?.defaultValue ?? key,
  bridge: {
    terminalConfig: { getTerminalId: vi.fn(), getBranchId: vi.fn(), getOrganizationId: vi.fn(), getSetting: vi.fn() },
    settings: { get: vi.fn(), updateLocal: vi.fn() },
    staffAuth: { refreshDirectory: vi.fn(), verifyCheckInPin: vi.fn() }, staffSchedule: { list: vi.fn() },
    shifts: { getActive: vi.fn(), getActiveForBranch: vi.fn(), getCheckInEligibility: vi.fn(), getActiveCashierByTerminal: vi.fn(), getActiveCashierByTerminalLoose: vi.fn(), open: vi.fn(), getById: vi.fn(), canLendAuthority: vi.fn() },
    repairs: { publishShiftActor: vi.fn() },
    shiftFinancialOpening: { begin: vi.fn(), status: vi.fn(), authorize: vi.fn(), clearAuthorization: vi.fn() },
    modules: { getCached: vi.fn() },
    secureSession: { set: vi.fn(), clear: vi.fn() },
  },
}));
vi.mock('react-hot-toast', async (original) => {
  const actual = await original<typeof import('react-hot-toast')>();
  const toast = Object.assign(fixture.toast, { error: vi.fn(), success: vi.fn(), dismiss: vi.fn(), loading: vi.fn() });
  return { ...actual, toast, default: toast };
});
vi.mock('react-i18next', async (original) => ({ ...(await original<typeof import('react-i18next')>()), useTranslation: () => ({ t: fixture.t }) }));
vi.mock('../../../contexts/i18n-context', () => ({ useI18n: () => ({ language: 'en', setLanguage: vi.fn(), t: fixture.t }) }));
vi.mock('../../../contexts/shift-context', () => ({ useShift: () => ({ staff: { ...fixture.scope, ...(
  fixture.operator ?? { staffId: fixture.currentShift?.staff_id || 'admin-user' }
) }, activeShift: fixture.currentShift, isShiftActive: Boolean(fixture.currentShift),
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
  LiquidGlassModal: ({ isOpen, children, footer, onClose, titleAccessory }: any) => isOpen ? <div><button aria-label="Dismiss modal" onClick={onClose} />{titleAccessory}{children}{footer}</div> : null }));

import { StaffShiftModal } from '../StaffShiftModal';
import { setBridge, resetBridge } from '../../../../lib/ipc-adapter';
import { actingStaffId } from '../../../contexts/shift-actor';
import { clearRepairShiftActor, renewRepairShiftActor } from '../../../features/repairs/shift-actor';

const bridge = fixture.bridge;
const props = { isOpen: true, onClose: fixture.onClose, mode: 'checkin' as const };
const roleRow = (name: string) => ({ role_id: `${name}-role`, role_name: name, role_display_name: name, is_primary: true });
const member = (roles: string[]) => ({ id: fixture.staffId, name: 'Alice', first_name: 'Alice', last_name: '',
  role_name: roles[0], roles: roles.map(roleRow), can_login_pos: true, has_pin: true, is_active: true });
const unreadable = { ok: false, kind: 'unavailable', status: null, code: 'GIFT_CARD_UNAVAILABLE' };
const giftCardsStore = { success: true, modules: { modules: [{ module_id: 'gift_cards' }, { module_id: 'tables' }] } };
const ordinaryStore = { success: true, modules: { modules: [{ module_id: 'tables' }] } };
const ON_TILL = { success: true, staffId: fixture.staffId, source: 'offline', offlineCheckIn: true };
const HOSTED = { success: true, staffId: fixture.staffId, source: 'server' };
const OPENED_AT = '2026-01-02T10:00:00.000Z';

async function submitPin() {
  fireEvent.click(await screen.findByRole('button', { name: 'login.pinKeyboard' }));
  const digit = await screen.findByRole('button', { name: '1', exact: true });
  for (let count = 0; count < 4; count += 1) fireEvent.click(digit);
}
async function enterPin() {
  fireEvent.click(await screen.findByRole('button', { name: /Alice/ }));
  await submitPin();
}
async function chooseRole(helper: string) {
  fireEvent.click(await screen.findByRole('button', { name: new RegExp(`modals.staffShift.${helper}`) }));
}
async function cash(value = '5000') {
  const section = await screen.findByTestId('staff-cash-section');
  fireEvent.change(within(section).getByRole('textbox'), { target: { value } });
  fireEvent.click(screen.getByRole('button', { name: 'modals.staffShift.startShift' }));
}

describe('StaffShiftModal check-in without a connection', () => {
  beforeEach(() => {
    vi.resetAllMocks();
    fixture.currentShift = null;
    fixture.operator = null;
    setBridge(bridge as any);
    bridge.terminalConfig.getOrganizationId.mockResolvedValue(fixture.scope.organizationId);
    bridge.terminalConfig.getBranchId.mockResolvedValue(fixture.scope.branchId);
    bridge.terminalConfig.getTerminalId.mockResolvedValue(fixture.scope.terminalId);
    bridge.settings.updateLocal.mockResolvedValue({ success: true });
    bridge.staffAuth.refreshDirectory.mockResolvedValue({ success: true, currentTerminalId: fixture.scope.terminalId, staff: [] });
    bridge.shifts.getActive.mockResolvedValue(null);
    bridge.shifts.getActiveForBranch.mockResolvedValue([]);
    bridge.shifts.canLendAuthority.mockResolvedValue(false);
    bridge.shifts.getCheckInEligibility.mockResolvedValue({ requiresCashierFirst: false });
    bridge.shifts.getActiveCashierByTerminal.mockResolvedValue({ id: 'cashier-shift' });
    bridge.shiftFinancialOpening.status.mockResolvedValue({ success: true, openings: [] });
    bridge.modules.getCached.mockResolvedValue(ordinaryStore);
    fixture.getStatus.mockResolvedValue(unreadable);
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue(ON_TILL);
  });
  afterEach(() => { cleanup(); resetBridge(); localStorage.clear(); clearRepairShiftActor(); });

  const staff = (roles: string[]) => {
    const members = [member(roles)];
    bridge.settings.get.mockResolvedValue(JSON.stringify({ branch_id: fixture.scope.branchId, staff: members }));
    bridge.staffSchedule.list.mockResolvedValue({ success: true, data: { staff: members } });
  };

  const openMarkedShift = (role = 'cashier') => {
    staff([role]);
    const held = { id: 'already-open', staff_id: fixture.staffId, status: 'active', role_type: role,
      branch_id: fixture.scope.branchId, terminal_id: fixture.scope.terminalId, check_in_time: OPENED_AT,
      organization_id: fixture.scope.organizationId, notes: '[OPENED_BY_SUPPORT]' };
    bridge.shifts.getActiveForBranch.mockResolvedValue([held]);
    bridge.shifts.getActive.mockResolvedValue({ success: true, data: held });
    return held;
  };

  it.each([
    { name: 'marked shift stays unsigned when its own PIN is refused', marked: true, accepted: false },
    { name: 'marked shift names its cashier after the existing own-PIN check-in', marked: true, accepted: true },
    { name: 'unmarked shift opens its usual checkout without a check-in PIN', marked: false, accepted: false },
  ])('$name', async ({ marked, accepted }) => {
    staff(['cashier']);
    const held = { id: 'already-open', staff_id: fixture.staffId, status: 'active', role_type: 'cashier',
      branch_id: fixture.scope.branchId, terminal_id: fixture.scope.terminalId,
      organization_id: fixture.scope.organizationId, notes: marked ? '[OPENED_BY_SUPPORT]' : null, check_in_time: OPENED_AT };
    fixture.currentShift = held;
    bridge.shifts.getActiveForBranch.mockResolvedValue([held]);
    bridge.shifts.getActive.mockResolvedValue({ success: true, data: held });
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue(accepted ? ON_TILL : { success: false, reasonCode: 'invalid_pin' });
    render(<StaffShiftModal {...props} />);
    if (!marked) {
      await screen.findByTestId('checkin-active-shifts');
      fireEvent.click(await screen.findByRole('button', { name: /Alice/ }));
      await screen.findByTestId('staff-checkout-shell');
      expect(bridge.staffAuth.verifyCheckInPin).not.toHaveBeenCalled();
      return;
    }
    await enterPin();
    await waitFor(() => expect(bridge.staffAuth.verifyCheckInPin).toHaveBeenCalledWith({
      staffId: fixture.staffId, branchId: fixture.scope.branchId, pin: '1111',
    }));
    if (accepted) {
      await waitFor(() => expect(fixture.onClose).toHaveBeenCalled());
      const operator = fixture.setStaff.mock.lastCall?.[0];
      expect(operator).toMatchObject({ staffId: fixture.staffId, signedInAt: expect.any(String) });
      expect(actingStaffId(operator, held)).toBe(fixture.staffId);
      expect(await bridge.shifts.canLendAuthority(held.id)).toBe(false);
      expect(fixture.setActiveShiftImmediate).toHaveBeenCalledWith(held);
    } else {
      expect(await screen.findByText('modals.staffShift.invalidPIN')).toBeTruthy();
      expect(fixture.setStaff).not.toHaveBeenCalled();
    }
    expect(bridge.shifts.open).not.toHaveBeenCalled();
  });

  it('still opens checkout without a PIN from the marked staff PIN step', async () => {
    staff(['cashier']);
    const held = { id: 'already-open', staff_id: fixture.staffId, status: 'active', role_type: 'cashier',
      branch_id: fixture.scope.branchId, terminal_id: fixture.scope.terminalId, notes: '[OPENED_BY_SUPPORT]' };
    fixture.currentShift = held;
    bridge.shifts.getActiveForBranch.mockResolvedValue([held]);
    const view = render(<StaffShiftModal {...props} />);
    const active = await view.findByTestId('checkin-active-shifts');
    fireEvent.click(await within(active).findByRole('button', { name: /Alice/ }));
    fireEvent.click(await view.findByRole('button', { name: 'modals.staffShift.checkOut' }));
    expect(await view.findByTestId('staff-checkout-shell')).toBeTruthy();
    expect(bridge.staffAuth.verifyCheckInPin).not.toHaveBeenCalled();
  });

  it('continues B using B’s row when the screen still holds A’s checked-out shift', async () => {
    const held = openMarkedShift();
    fixture.currentShift = { ...held, id: 'old-shift', staff_id: 'person-a', notes: null };
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue(HOSTED);
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await waitFor(() => expect(fixture.setActiveShiftImmediate).toHaveBeenCalledWith(held));
    expect(bridge.shifts.canLendAuthority).toHaveBeenCalledWith(held.id);
    expect(fixture.setStaff).toHaveBeenCalledWith(expect.objectContaining({ staffId: fixture.staffId, signedInAt: expect.any(String) }));
    expect(bridge.shifts.open).not.toHaveBeenCalled();
  });

  it('offers continue after Repairs checks in the person and then sends the named operator to checkout', async () => {
    const held = openMarkedShift();
    fixture.operator = { staffId: 'admin-user' };
    bridge.staffAuth.verifyCheckInPin.mockImplementation(async () => {
      bridge.shifts.canLendAuthority.mockResolvedValue(true);
      return HOSTED;
    });
    bridge.repairs.publishShiftActor.mockResolvedValue({ published: true, session: {
      sessionId: '30000000-0000-4000-8000-000000000002', staffId: fixture.staffId, ...fixture.scope,
    } });
    expect(await renewRepairShiftActor(bridge, {
      staffId: fixture.staffId, branchId: fixture.scope.branchId, pin: '1111',
    })).toBe('renewed');
    expect(actingStaffId(fixture.operator, held)).toBeNull();
    expect(fixture.setStaff).not.toHaveBeenCalled();
    const view = render(<StaffShiftModal {...props} />);
    await enterPin();
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledOnce());
    fixture.operator = fixture.setStaff.mock.lastCall?.[0];
    expect(actingStaffId(fixture.operator, held)).toBe(fixture.staffId);
    view.unmount();
    render(<StaffShiftModal {...props} />);
    fireEvent.click(await screen.findByRole('button', { name: /Alice/ }));
    expect(await screen.findByTestId('staff-checkout-shell')).toBeTruthy();
    expect(bridge.staffAuth.verifyCheckInPin).toHaveBeenCalledTimes(2);
  });

  it.each([false, true])('checks in a marked driver without replacing the cashier operator (cashier marked: %s)', async marked => {
    const held = openMarkedShift('driver');
    const cashier = { ...held, id: 'current-cashier', staff_id: 'cashier-1', role_type: 'cashier',
      notes: marked ? '[OPENED_BY_SUPPORT]' : null };
    fixture.currentShift = cashier;
    bridge.shifts.getActiveCashierByTerminal.mockResolvedValue(cashier);
    bridge.staffAuth.verifyCheckInPin.mockImplementation(async () => {
      bridge.shifts.canLendAuthority.mockResolvedValue(true);
      return HOSTED;
    });
    const view = render(<StaffShiftModal {...props} />);
    await enterPin();
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledOnce());
    expect(bridge.staffAuth.verifyCheckInPin).toHaveBeenCalledOnce();
    expect(fixture.setStaff).not.toHaveBeenCalled();
    expect(fixture.setActiveShiftImmediate).not.toHaveBeenCalled();
    view.unmount();
    render(<StaffShiftModal {...props} />);
    fireEvent.click(await screen.findByRole('button', { name: /Alice/ }));
    expect(await screen.findByTestId('staff-checkout-shell')).toBeTruthy();
  });

  it('keeps a cashier operator that only the terminal lookup finds when a marked driver continues', async () => {
    const held = openMarkedShift('driver');
    const cashier = { ...held, id: 'current-cashier', staff_id: 'cashier-1', role_type: 'cashier', notes: null };
    fixture.currentShift = cashier;
    bridge.shifts.getActiveCashierByTerminal.mockResolvedValue(null);
    bridge.shifts.getActiveCashierByTerminalLoose.mockResolvedValue(cashier);
    bridge.staffAuth.verifyCheckInPin.mockImplementation(async () => {
      bridge.shifts.canLendAuthority.mockResolvedValue(true);
      return HOSTED;
    });
    const view = render(<StaffShiftModal {...props} />);
    await enterPin();
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledOnce());
    expect(bridge.shifts.getActiveCashierByTerminalLoose).toHaveBeenCalled();
    expect(fixture.setStaff).not.toHaveBeenCalled();
    expect(fixture.setActiveShiftImmediate).not.toHaveBeenCalled();
    view.unmount();
    render(<StaffShiftModal {...props} />);
    fireEvent.click(await screen.findByRole('button', { name: /Alice/ }));
    expect(await screen.findByTestId('staff-checkout-shell')).toBeTruthy();
  });

  it('requires a fresh operator PIN even with hosted evidence when the saved operator predates the opening', async () => {
    const held = openMarkedShift();
    fixture.operator = { staffId: fixture.staffId, signedInAt: '2026-01-02T09:59:59.999Z' };
    bridge.shifts.canLendAuthority.mockResolvedValue(true);
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue(HOSTED);
    expect(actingStaffId(fixture.operator, held)).toBeNull();
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledOnce());
    expect(actingStaffId(fixture.setStaff.mock.lastCall?.[0], held)).toBe(fixture.staffId);
  });

  it('keeps Back available and shows the existing error if an accepted PIN finds a changed shift', async () => {
    openMarkedShift();
    bridge.shifts.getActive.mockResolvedValue({ success: true, data: { id: 'other-shift' } });
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue(HOSTED);
    render(<StaffShiftModal {...props} />);
    fireEvent.click(await screen.findByRole('button', { name: /Alice/ }));
    expect(await screen.findByRole('button', { name: 'modals.staffShift.checkOut' })).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'common.actions.back' }));
    expect(await screen.findByTestId('checkin-active-shifts')).toBeTruthy();
    expect(bridge.staffAuth.verifyCheckInPin).not.toHaveBeenCalled();
    await enterPin();
    expect(await screen.findByText('modals.staffShift.verifyPinFailed')).toBeTruthy();
    expect(fixture.setStaff).not.toHaveBeenCalled();
    expect(bridge.shifts.open).not.toHaveBeenCalled();
  });

  it.each(['strict', 'loose'] as const)('a driver check-in keeps the active cashier through the %s lookup', async lookup => {
    staff(['driver']);
    const cashier = { id: 'cashier-shift', staff_id: 'cashier-1', role_type: 'cashier', status: 'active',
      branch_id: fixture.scope.branchId, terminal_id: fixture.scope.terminalId };
    fixture.currentShift = cashier;
    bridge.shifts.getActiveCashierByTerminal.mockResolvedValue(lookup === 'strict' ? { success: true, data: cashier } : null);
    bridge.shifts.getActiveCashierByTerminalLoose.mockResolvedValue(cashier);
    bridge.shifts.open.mockResolvedValue({ success: true, shiftId: 'driver-shift' });
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('driverRoleHelper');
    fireEvent.click(await screen.findByRole('button', { name: 'modals.staffShift.startShift' }));
    // Founder 02/11/2026: the window closes at once, with no success banner.
    await waitFor(() => expect(fixture.onClose).toHaveBeenCalledOnce());
    expect(screen.queryByText('modals.staffShift.shiftStarted')).toBeNull();
    expect(bridge.shifts.open).toHaveBeenCalledWith(expect.objectContaining({ staffId: fixture.staffId, roleType: 'driver' }));
    expect(fixture.setStaff).not.toHaveBeenCalled();
    expect(fixture.setActiveShiftImmediate).not.toHaveBeenCalled();
    expect(fixture.refreshActiveShift).not.toHaveBeenCalled();
  });

  it('a cashier check-in becomes current when nobody owns the drawer', async () => {
    staff(['cashier']);
    bridge.shifts.getActiveCashierByTerminal.mockResolvedValue(null);
    bridge.shifts.getActiveCashierByTerminalLoose.mockResolvedValue(null);
    bridge.shifts.open.mockResolvedValue({ success: true, shiftId: 'cashier-new' });
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('cashierRoleHelper');
    await waitFor(() => expect(screen.queryByText('modals.staffShift.financialOpeningChecking')).toBeNull());
    await cash();
    await waitFor(() => expect(fixture.setActiveShiftImmediate).toHaveBeenCalledWith(expect.objectContaining({ id: 'cashier-new', role_type: 'cashier' })));
    expect(fixture.setStaff).toHaveBeenCalledWith(expect.objectContaining({ staffId: fixture.staffId, role: 'cashier', signedInAt: expect.any(String) }));
    expect(fixture.refreshActiveShift).toHaveBeenCalledWith(fixture.staffId);
  });

  it.each(['already active', 'reply lost'] as const)('resumes the same cashier without another opening (%s)', async stage => {
    staff(['cashier']);
    const held = {
      id: 'existing', status: 'active', role_type: 'cashier', staff_id: fixture.staffId,
      branch_id: fixture.scope.branchId, terminal_id: fixture.scope.terminalId,
      organization_id: fixture.scope.organizationId, opening_cash_amount: 17,
    };
    bridge.shifts.getActiveCashierByTerminal.mockResolvedValue(held);
    if (stage === 'reply lost') {
      bridge.shifts.getActiveCashierByTerminal.mockResolvedValueOnce(null);
      bridge.shifts.open.mockRejectedValue(new Error('IPC reply lost'));
    }
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('cashierRoleHelper');
    await waitFor(() => expect(screen.queryByText('modals.staffShift.financialOpeningChecking')).toBeNull());
    await cash();
    await waitFor(() => expect(fixture.setActiveShiftImmediate).toHaveBeenCalledWith(held));
    expect(fixture.onClose).toHaveBeenCalledOnce();
    expect(bridge.shifts.open).toHaveBeenCalledTimes(stage === 'reply lost' ? 1 : 0);
  });

  it('never writes the staff directory cache: only the native directory refresh does', async () => {
    staff(['cashier']);
    render(<StaffShiftModal {...props} />);
    await screen.findByRole('button', { name: /Alice/ });
    await waitFor(() => expect(bridge.staffAuth.refreshDirectory).toHaveBeenCalled());
    await waitFor(() => expect(bridge.staffSchedule.list).toHaveBeenCalled());
    expect(bridge.settings.updateLocal).not.toHaveBeenCalledWith(expect.objectContaining({ category: 'staff_auth_cache' }));
  });

  it('opens a kitchen shift when this till checked the PIN: every role checks in offline', async () => {
    // Before 15/10/2026 only a cashier, manager or driver opened this way.
    staff(['kitchen', 'server']);
    bridge.shifts.open.mockResolvedValue({ success: true, shiftId: 'kitchen-offline', offlineCheckIn: true });
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('kitchenRoleHelper');
    await waitFor(() => expect(bridge.shifts.open).toHaveBeenCalledWith(expect.objectContaining({ roleType: 'kitchen' })));
    await waitFor(() => expect(fixture.toast).toHaveBeenCalledWith(
      'Checked in without a connection. The server checks this check-in once the connection is back.',
      expect.anything(),
    ));
    expect(screen.queryByText(/only a cashier, manager or driver/)).toBeNull();
  });

  it('lets the server decide a role when it checked the PIN', async () => {
    staff(['kitchen']);
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue({ success: true, staffId: fixture.staffId, source: 'server' });
    bridge.shifts.open.mockResolvedValue({ success: true, shiftId: 'kitchen-shift' });
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('kitchenRoleHelper');
    await waitFor(() => expect(bridge.shifts.open).toHaveBeenCalledWith(expect.objectContaining({ roleType: 'kitchen' })));
  });

  const GIFT_ORDINARY = 'An ordinary drawer was opened. Gift cards wait for the connection, and the server reviews this opening.';

  it.each([
    ['checked on this till', ON_TILL, { offlineCheckIn: true }, `Checked in without a connection. ${GIFT_ORDINARY}`],
    ['checked by the server, which then went away', { success: true, staffId: fixture.staffId, source: 'server' }, {}, GIFT_ORDINARY],
  ])('opens a gift-card store cashier an ordinary drawer for review without the server (%s)', async (_case, answer, marker, told) => {
    // Ω7 (founder, 21/10/2026): before, this opening was refused, and after a
    // Z nobody could open the next day without the connection.
    staff(['cashier']);
    bridge.modules.getCached.mockResolvedValue(giftCardsStore);
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue(answer);
    bridge.shifts.open.mockResolvedValue({ success: true, shiftId: 'gift-ordinary', ordinaryOpeningOffline: true, ...marker });
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('cashierRoleHelper');
    await waitFor(() => expect(screen.queryByText('modals.staffShift.financialOpeningChecking')).toBeNull());
    expect(screen.queryByText(/opening the drawer needs the server/)).toBeNull();
    await cash();
    await waitFor(() => expect(bridge.shifts.open).toHaveBeenCalledWith(expect.objectContaining({
      roleType: 'cashier', openingCash: 50, ordinaryOpeningOffline: true,
    })));
    expect(bridge.shiftFinancialOpening.begin).not.toHaveBeenCalled();
    await waitFor(() => expect(fixture.toast).toHaveBeenCalledWith(told, expect.anything()));
  });

  it('opens an ordinary drawer offline outside a gift-card store and tells the cashier', async () => {
    staff(['cashier']);
    bridge.shifts.open.mockResolvedValue({ success: true, shiftId: 'offline-shift', offlineCheckIn: true });
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('cashierRoleHelper');
    await waitFor(() => expect(screen.queryByText('modals.staffShift.financialOpeningChecking')).toBeNull());
    await cash();
    await waitFor(() => expect(bridge.shifts.open).toHaveBeenCalledWith(expect.objectContaining({ roleType: 'cashier', openingCash: 50 })));
    expect(bridge.shifts.open.mock.calls[0][0]).not.toHaveProperty('ordinaryOpeningOffline');
    await waitFor(() => expect(fixture.toast).toHaveBeenCalledWith(
      'Checked in without a connection. The server checks this check-in once the connection is back.',
      expect.anything(),
    ));
  });

  it("words the native offline opening refusals in the store's language", async () => {
    staff(['cashier']);
    bridge.shifts.open.mockRejectedValue('OFFLINE_CHECK_IN_WAITER_TERMINAL');
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await chooseRole('cashierRoleHelper');
    await waitFor(() => expect(screen.queryByText('modals.staffShift.financialOpeningChecking')).toBeNull());
    await cash();
    await screen.findByText('A waiter phone checks staff in through the server. Try again once the connection is back.');
  });

  it.each([
    ['offline_pin_locked', 'Too many wrong PINs. Try again in 15 minutes, or once the connection is back.'],
    ['offline_waiter_terminal', 'A waiter phone checks staff in through the server. Try again once the connection is back.'],
    ['staff_not_available_offline', "This till holds no PIN for this person, so they can't check in without a connection."],
    ['pin_locked', 'This PIN is locked for now. Try again later.'],
    ['terminal_auth_invalid', 'modals.staffShift.terminalAuthInvalid'],
    ['server_refused', 'modals.staffShift.verifyPinFailed'],
  ])('words the %s refusal instead of showing native text', async (reasonCode, message) => {
    staff(['cashier']);
    bridge.staffAuth.verifyCheckInPin.mockResolvedValue({
      success: false, reasonCode, source: ['pin_locked', 'terminal_auth_invalid', 'server_refused'].includes(reasonCode) ? 'server' : 'offline', error: 'NATIVE_TEXT',
    });
    render(<StaffShiftModal {...props} />);
    await enterPin();
    await screen.findByText(message);
    expect(screen.queryByText('NATIVE_TEXT')).toBeNull();
  });
});
