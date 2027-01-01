import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => {
  const listeners = new Map<string, Set<(value: unknown) => void>>();
  return {
    listeners,
    emitCompatEvent: vi.fn(),
    bridge: {
      sync: { getStatus: vi.fn() },
      settings: { isConfigured: vi.fn(), updateTerminalCredentials: vi.fn() },
      terminalConfig: { syncFromAdmin: vi.fn(), getSettings: vi.fn(), getFullConfig: vi.fn() },
    },
    setLanguage: vi.fn().mockResolvedValue(undefined),
    t: (key: string, options?: string | { defaultValue?: string }) =>
      typeof options === 'string' ? options : options?.defaultValue ?? key,
    toast: { error: vi.fn(), success: vi.fn(), custom: vi.fn(), dismiss: vi.fn() },
  };
});

vi.mock('../../lib', () => ({
  emitCompatEvent: mocks.emitCompatEvent,
  getBridge: () => mocks.bridge,
  isBrowser: () => false,
  onEvent: (name: string, listener: (value: unknown) => void) => {
    if (!mocks.listeners.has(name)) mocks.listeners.set(name, new Set());
    mocks.listeners.get(name)!.add(listener);
  },
  offEvent: (name: string, listener: (value: unknown) => void) => mocks.listeners.get(name)?.delete(listener),
}));
vi.mock('../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', setLanguage: mocks.setLanguage, t: mocks.t }),
}));
vi.mock('../contexts/theme-context', () => ({ ThemeProvider: ({ children }: React.PropsWithChildren) => children }));
vi.mock('../components/FullscreenAwareLayout', () => ({ default: ({ children }: React.PropsWithChildren) => children }));
vi.mock('../components/ui/PageLoadMotion', () => ({ default: ({ children }: React.PropsWithChildren) => children }));
vi.mock('../components/error/ErrorBoundary', () => ({ ErrorBoundary: ({ children }: React.PropsWithChildren) => children }));
vi.mock('../components/recovery/RecoveryPanel', () => ({ default: () => null }));
vi.mock('../../config/environment', () => ({ updateAdminUrlFromSettings: async () => undefined }));
vi.mock('../../shared/supabase-config', () => ({ setSupabaseContext: vi.fn() }));
vi.mock('../lib/secure-session-cache', () => ({
  getSecureSessionSync: () => null, clearSecureSession: async () => undefined,
}));
vi.mock('react-hot-toast', () => ({ Toaster: () => null, toast: mocks.toast }));

// AppContent is outside this integration boundary. Do not initialize its native
// background services or mount operational screens in an onboarding test.
vi.mock('../contexts/shift-context', () => ({}));
vi.mock('../contexts/module-context', () => ({}));
vi.mock('../contexts/barcode-scanner-context', () => ({}));
vi.mock('../pages/LoginPage', () => ({}));
vi.mock('../components/SyncNotificationManager', () => ({}));
vi.mock('../components/CaptureNotificationManager', () => ({}));
vi.mock('../components/SyncStatusIndicator', () => ({}));
vi.mock('../components/callerid/CallerIdCustomerSearchModalHost', () => ({}));
vi.mock('../components/ui/DeferredModal', () => ({ DeferredModal: () => null }));
vi.mock('../components/ShiftManager', () => ({ ShiftManager: () => null }));
vi.mock('../hooks/useCashierDayGate', () => ({
  useCashierDayGate: () => ({ isBlocked: true, isResolving: false }),
}));
vi.mock('../hooks/useFeatures', () => ({ useFeatures: () => ({ isMobileWaiter: false }) }));
vi.mock('../hooks/useEndOfDayStatus', () => ({ useEndOfDayStatus: () => ({ endOfDayStatus: {} }) }));
vi.mock('../components/PortaledToaster', () => ({}));
vi.mock('../services/ActivityTracker', () => ({}));
vi.mock('../components/AnimatedBackground', () => ({}));
vi.mock('../components/ThemeToggle', () => ({}));
vi.mock('../components/UpdateDialog', () => ({}));
vi.mock('../hooks/useBlockerRegistration', () => ({}));
vi.mock('../hooks/useFreezeWatchdog', () => ({}));
vi.mock('../hooks/useMenuVersionPolling', () => ({}));
vi.mock('../hooks/useAppEvents', () => ({}));
vi.mock('../hooks/useCallerIdNotifications', () => ({}));
vi.mock('../hooks/useAutoUpdater', () => ({}));
vi.mock('../hooks/useWindowState', () => ({}));
vi.mock('../services/RealtimeManager', () => ({}));
vi.mock('../services/RealtimeAuthService', () => ({}));
vi.mock('../services/DesktopRealtimeLifecycleCoordinator', () => ({}));
vi.mock('../services/terminal-realtime-client', () => ({}));
vi.mock('../services/ParitySyncCoordinator', () => ({}));
vi.mock('../hooks/useOrderStore', () => ({}));

import { GlobalCashierGate } from '../components/GlobalCashierGate';
import { ConfigGuard } from '../App';
import { clearTerminalCredentialCache } from '../services/terminal-credentials';
import { cardProviderState, clearCardProviderMark } from '../services/cardProviderMark';

const emit = (name: string, data: unknown) => mocks.listeners.get(name)?.forEach((listener) => listener(data));
const identity = { terminal_id: 'TEST-TERMINAL', branch_id: 'fixture-branch', organization_id: 'fixture-org' };
const validCode = btoa(JSON.stringify({ key: 'fixture-api-key', url: 'https://admin.example', tid: identity.terminal_id }));

beforeEach(() => {
  localStorage.clear();
  clearTerminalCredentialCache();
  mocks.listeners.clear();
  mocks.bridge.sync.getStatus.mockReset();
  vi.clearAllMocks();
  mocks.bridge.settings.isConfigured.mockReset().mockResolvedValue({ configured: false });
  mocks.bridge.settings.updateTerminalCredentials.mockReset().mockImplementation(async () => {
    emit('terminal-credentials-updated', identity);
    emit('terminal-config-updated', identity);
    return { success: true };
  });
  mocks.bridge.terminalConfig.syncFromAdmin.mockReset().mockResolvedValue({ success: true });
  mocks.bridge.terminalConfig.getSettings.mockReset().mockResolvedValue({});
  mocks.bridge.terminalConfig.getFullConfig.mockReset().mockResolvedValue(identity);
  vi.spyOn(console, 'log').mockImplementation(() => {});
  vi.spyOn(console, 'warn').mockImplementation(() => {});
});
afterEach(cleanup);

async function mountAuthNotice() {
  mocks.bridge.settings.isConfigured.mockResolvedValue({ configured: true });
  render(<ConfigGuard><div>Operational POS</div></ConfigGuard>);
  await screen.findByText('Operational POS');
  act(() => emit('terminal-auth-paused', { errorCode: 'terminal_auth_paused' }));
  const [notice, options] = mocks.toast.custom.mock.lastCall!;
  expect(options).toMatchObject({ id: 'terminal-auth-paused', duration: Infinity });
  mocks.bridge.terminalConfig.syncFromAdmin.mockClear();
  const route = vi.fn();
  window.addEventListener('pos:recovery-route', route);
  const view = render(notice({ id: options.id, visible: true }));
  return {
    route,
    refresh: screen.getByRole('button', { name: 'system.remoteAuthPausedRefresh' }),
    settings: screen.getByRole('button', { name: 'system.remoteAuthPausedSettings' }),
    unmount() {
      window.removeEventListener('pos:recovery-route', route);
      view.unmount();
    },
  };
}

it('returns to sales on verified recovery of an interrupted clear without a second refresh', async () => {
  await openOnboarding();
  act(() => emit('terminal-credentials-updated', identity));
  expect(screen.queryByText('Operational POS')).not.toBeInTheDocument();
  act(() => emit('terminal-credentials-updated', { recoveredInterruptedClear: true }));
  expect(screen.queryByText('Operational POS')).not.toBeInTheDocument();
  act(() => emit('terminal-credentials-updated', { ...identity, success: true, recoveredInterruptedClear: true }));
  expect(await screen.findByText('Operational POS')).toBeInTheDocument();
  expect(mocks.bridge.terminalConfig.syncFromAdmin).not.toHaveBeenCalled();
});

const expectedRoute = { screen: 'connectionSettings', params: { section: 'connection' } };

it('keeps the till open and explains that sales are saved while sync is paused', async () => {
  const notice = await mountAuthNotice();
  expect(screen.getByText('Operational POS')).toBeInTheDocument();
  expect(screen.getByText('sync.healthModal.problems.terminalNotAuthorized')).toBeInTheDocument();
  notice.unmount();
});

it.each([
  [{ success: true }, { remoteAuthPaused: false }],
  [{ data: { success: true } }, { data: { remoteAuthPaused: false } }],
])('confirms a resumed terminal before announcing success for %j', async (reply, status) => {
  const notice = await mountAuthNotice();
  mocks.bridge.terminalConfig.syncFromAdmin.mockResolvedValue(reply);
  let resolve!: (answer: unknown) => void;
  mocks.bridge.sync.getStatus.mockReturnValue(new Promise(done => { resolve = done; }));
  fireEvent.click(notice.refresh);
  fireEvent.click(notice.refresh);
  expect(notice.refresh).toBeDisabled();
  expect(notice.settings).toBeEnabled();
  await waitFor(() => expect(mocks.bridge.sync.getStatus).toHaveBeenCalledTimes(1));
  expect(mocks.bridge.terminalConfig.syncFromAdmin).toHaveBeenCalledTimes(1);
  expect(mocks.toast.success).not.toHaveBeenCalled();
  await act(async () => resolve(status));
  expect(mocks.emitCompatEvent).toHaveBeenCalledWith('terminal-auth-resumed', { remoteAuthPaused: false });
  expect(mocks.emitCompatEvent).not.toHaveBeenCalledWith('sync:status', expect.anything());
  expect(mocks.toast.success).toHaveBeenCalledWith('system.remoteAuthPausedRefreshSuccess');
  expect(mocks.toast.dismiss).toHaveBeenCalledWith('terminal-auth-paused');
  expect(notice.route).not.toHaveBeenCalled();
  notice.unmount();
});

it.each([
  [undefined, undefined],
  [{ success: false, data: { success: true } }, undefined],
  [{ success: true, data: { success: false } }, undefined],
  [{ success: true }, {}],
  [{ success: true }, { remoteAuthPaused: true }],
  [{ success: true }, { success: false, remoteAuthPaused: false }],
])('routes an unconfirmed refresh to the code field for %j and %j', async (reply, status) => {
  const notice = await mountAuthNotice();
  mocks.bridge.terminalConfig.syncFromAdmin.mockResolvedValue(reply);
  mocks.bridge.sync.getStatus.mockResolvedValue(status);
  fireEvent.click(notice.refresh);
  await waitFor(() => expect(notice.route).toHaveBeenCalledTimes(1));
  expect(notice.route.mock.calls[0][0].detail).toEqual(expectedRoute);
  expect(mocks.toast.error).toHaveBeenCalledWith('system.remoteAuthPausedRefreshFailed');
  expect(mocks.toast.success).not.toHaveBeenCalled();
  notice.unmount();
});

it.each([new Error('network offline'), 'Cannot reach admin dashboard at https://admin.example'])(
  'keeps sync recovery usable on a locked day after %s', async error => {
    const otherAction = vi.fn();
    render(<GlobalCashierGate><button onClick={otherAction}>Other action</button></GlobalCashierGate>);
    const notice = await mountAuthNotice();
    fireEvent.click(screen.getByText('Other action'));
    expect(otherAction).not.toHaveBeenCalled();
    mocks.bridge.terminalConfig.syncFromAdmin.mockRejectedValueOnce(error);
    expect(fireEvent.pointerDown(notice.refresh)).toBe(true);
    fireEvent.click(notice.refresh);
    await screen.findByText('system.remoteAuthPausedOffline');
    expect(notice.refresh).toBeEnabled();
    expect(notice.route).not.toHaveBeenCalled();
    fireEvent.click(notice.settings);
    expect(notice.route.mock.calls[0][0].detail).toEqual(expectedRoute);
    expect(mocks.bridge.terminalConfig.syncFromAdmin).toHaveBeenCalledTimes(1);
    notice.unmount();
  },
);

it.each(['settings', 'close', 'terminal-credentials-updated'])(
  'ignores late refresh replies after %s', async action => {
    const notice = await mountAuthNotice();
    let resolve!: (answer: unknown) => void;
    mocks.bridge.terminalConfig.syncFromAdmin.mockReturnValueOnce(new Promise(done => { resolve = done; }));
    fireEvent.click(notice.refresh);
    if (action === 'settings') fireEvent.click(notice.settings);
    else if (action === 'close') fireEvent.click(screen.getByRole('button', { name: 'common.actions.close' }));
    else act(() => emit(action, identity));
    await act(async () => resolve({ success: false }));
    expect(mocks.toast.dismiss).toHaveBeenCalledWith('terminal-auth-paused');
    expect(notice.route).toHaveBeenCalledTimes(action === 'settings' ? 1 : 0);
    expect(mocks.toast.error).not.toHaveBeenCalledWith('system.remoteAuthPausedRefreshFailed');
    expect(mocks.toast.success).not.toHaveBeenCalled();
    notice.unmount();
  },
);

it('dismisses on confirmed background recovery and detaches its listeners', async () => {
  const notice = await mountAuthNotice();
  act(() => emit('sync:status', { isOnline: true }));
  expect(mocks.toast.dismiss).not.toHaveBeenCalled();
  act(() => emit('sync:status', { remoteAuthPaused: false }));
  expect(mocks.toast.dismiss).toHaveBeenCalledWith('terminal-auth-paused');
  notice.unmount();
  expect(mocks.listeners.get('sync:status')?.size).toBe(0);
});

async function openOnboarding() {
  render(<ConfigGuard><div>Operational POS</div></ConfigGuard>);
  // The real onboarding screen is lazy-loaded. A cold full-suite transform
  // can exceed Testing Library's 1s default without an application failure.
  fireEvent.click(await screen.findByRole('button', { name: 'English' }, { timeout: 5000 }));
  const input = await screen.findByRole('textbox');
  fireEvent.change(input, { target: { value: validCode } });
  return input;
}

it('does not let native credential/config events mark an unfinished setup complete', async () => {
  mocks.bridge.terminalConfig.syncFromAdmin.mockRejectedValue('Network unavailable');
  await openOnboarding();
  fireEvent.click(screen.getByRole('button', { name: 'Connect & Sync' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Network unavailable');
  expect(screen.queryByText('Operational POS')).not.toBeInTheDocument();
  expect(localStorage.getItem('pos-terminal-configured')).toBeNull();

  mocks.bridge.terminalConfig.syncFromAdmin.mockResolvedValue({ success: true });
  fireEvent.click(screen.getByRole('button', { name: 'Connect & Sync' }));
  await screen.findByRole('heading', { name: 'Your terminal is ready' });
  expect(localStorage.getItem('pos-terminal-configured')).toBe('1');
});

it.each(['credentials', 'sync'])('keeps onboarding mounted when the %s stage emits an auth pause before failing', async (stage) => {
  const target = stage === 'credentials'
    ? mocks.bridge.settings.updateTerminalCredentials : mocks.bridge.terminalConfig.syncFromAdmin;
  target.mockImplementation(async () => {
    emit('terminal-auth-paused', { source: 'onboarding', errorCode: 'terminal_auth_paused' });
    throw 'Terminal access is paused';
  });
  await openOnboarding();
  fireEvent.click(screen.getByRole('button', { name: 'Connect & Sync' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Terminal access is paused');
  expect(screen.getByRole('button', { name: 'Connect & Sync' })).toBeEnabled();
  expect(screen.queryByText('Operational POS')).not.toBeInTheDocument();
  expect(localStorage.getItem('pos-terminal-configured')).toBeNull();
  expect(mocks.toast.custom).not.toHaveBeenCalled();
});

it('preserves auth-pause recovery for a configured POS', async () => {
  mocks.bridge.settings.isConfigured.mockResolvedValue({ configured: true });
  render(<ConfigGuard><div>Operational POS</div></ConfigGuard>);
  await screen.findByText('Operational POS');
  act(() => emit('terminal-auth-paused', { errorCode: 'terminal_auth_paused' }));
  expect(screen.getByText('Operational POS')).toBeInTheDocument();
  expect(mocks.toast.custom).toHaveBeenCalledTimes(1);
  expect(localStorage.getItem('pos-terminal-configured')).toBe('1');
});

// The stored card answer loads on its own. A till must open, for cash and card
// alike, while that read is still held; until it arrives the mark is unknown.
it('opens a configured POS while the stored card mark read is held, then applies the answer', async () => {
  clearCardProviderMark();
  let answer!: (value: unknown) => void;
  const getDeviceAdmission = vi.fn(() => new Promise(resolve => { answer = resolve; }));
  const bridge = mocks.bridge as typeof mocks.bridge & { ecr?: unknown };
  bridge.ecr = { getDeviceAdmission };
  mocks.bridge.settings.isConfigured.mockResolvedValue({ configured: true });
  try {
    render(<ConfigGuard><div>Operational POS</div></ConfigGuard>);
    await screen.findByText('Operational POS');
    expect(getDeviceAdmission).toHaveBeenCalledTimes(1);
    expect(getDeviceAdmission).toHaveBeenCalledWith();
    expect(cardProviderState()).toBe('unknown');

    await waitFor(() => expect(mocks.bridge.terminalConfig.getFullConfig).toHaveBeenCalled());
    await act(async () => {
      answer({ success: true, cardTerminal: {
        admitted: true, fetchedAt: '2026-11-19T10:00:00Z',
        organizationId: identity.organization_id, branchId: identity.branch_id, terminalId: identity.terminal_id,
      } });
    });
    await waitFor(() => expect(cardProviderState()).toBe('connected'));
  } finally {
    delete bridge.ecr;
    clearCardProviderMark();
  }
});
