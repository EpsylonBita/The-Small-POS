import { CustomerDisplayProvider } from './pages/CustomerDisplayOwner';
import { KitchenDisplayProvider } from './pages/KitchenDisplayOwner';
import { LocalPreparationScopeSync } from './hooks/useLocalPreparation';
import React, { lazy, Suspense, useState, useEffect, useMemo, useCallback, useRef } from "react";
import { HashRouter } from "react-router-dom";
import { listen } from '@tauri-apps/api/event';
import { MotionConfig, motion } from "framer-motion";
import { Toaster, toast } from "react-hot-toast";
import { AlertTriangle } from "lucide-react";
import { ThemeProvider } from "./contexts/theme-context";
import { ShiftProvider, useShift } from "./contexts/shift-context";
import { I18nProvider, useI18n } from "./contexts/i18n-context";
import { I18nextProvider } from 'react-i18next';
import displayI18n from '../lib/i18n';
import { ModuleProvider } from "./contexts/module-context";
import { BarcodeScannerProvider } from "./contexts/barcode-scanner-context";
import { openRecoveryOrderPayment } from './services/OrderPaymentRoute';
import LoginPage, {
  LOGIN_RETURN_COVER_S,
  LOGIN_RETURN_TOTAL_S,
  LOGIN_TILL_REVEAL_DELAY_S,
  LOGIN_TILL_REVEAL_S,
} from "./pages/LoginPage";
import { resolveExternalDisplayKind } from "./utils/externalDisplayKind";
import { ErrorBoundary } from "./components/error/ErrorBoundary";
import { SyncNotificationManager } from "./components/SyncNotificationManager";
import { OrderNoticeHost } from './components/recovery/OrderNoticeHost';
import { AiReceptionistInboxHost } from './components/notices/AiReceptionistInboxHost';
import { CaptureNotificationManager } from "./components/CaptureNotificationManager";
import { CancellationNoticeManager } from "./components/notices/CancellationNoticeManager";
import { DriverReturnNoticeManager } from "./components/notices/DriverReturnNoticeManager";
import { DriverAcceptanceNoticeManager } from "./components/notices/DriverAcceptanceNoticeManager";
import { WaiterServiceRequestManager } from "./components/notices/WaiterServiceRequestManager";
import { PhoneShiftNoticeManager } from "./components/notices/PhoneShiftNoticeManager";
import { IncomingOrderAlertManager } from "./components/notices/IncomingOrderAlertManager";
import { AppRoutes } from "./AppRoutes";
import { GlobalCashierGate } from './components/GlobalCashierGate';
import { CashierRecovery } from './contexts/cashier-gate-context';
import { UtilityRail } from "./components/UtilityRail";
import { SupportSessionProvider } from './hooks/useSupportSession';
import { SupportBanner } from './components/support/SupportBanner';
import { SupportInteractionHost } from './components/support/SupportOnsiteSheet';
import { SupportRestoreNotice } from './components/support/SupportRestoreNotice';
import { CallerIdCustomerSearchModalHost } from "./components/callerid/CallerIdCustomerSearchModalHost";
import { RecentCallsHost } from "./components/callerid/RecentCalls";
import { recordCallerIdOrderStarted } from "./services/caller-id-call-record";
import { DeferredModal } from "./components/ui/DeferredModal";
import { openTillHealth, type TillHealthHeadline } from "./components/recovery/till-health-model";
import PageLoadMotion from "./components/ui/PageLoadMotion";
import PortaledToaster from "./components/PortaledToaster";

import { ActivityTracker } from "./services/ActivityTracker";
import {
  hydrateSecureSession,
  getSecureSessionSync,
  setSecureSession,
  clearSecureSession,
  expireSecureSession,
} from "./lib/secure-session-cache";
import AnimatedBackground from "./components/AnimatedBackground";
import ThemeToggle from "./components/ThemeToggle";
import FullscreenAwareLayout from "./components/FullscreenAwareLayout";
import { UpdateDialog, type UpdateStatus } from "./components/UpdateDialog";
import type {
  AppFrameUpdate,
  AppFrameUpdateStatus,
} from "./components/AppWindowFrame";
import { useBlockerRegistration } from "./hooks/useBlockerRegistration";
import { useFreezeWatchdog } from "./hooks/useFreezeWatchdog";
import { useMenuVersionPolling } from "./hooks/useMenuVersionPolling";
import { useTerminalSettings } from './hooks/useTerminalSettings';
import { useAppEvents } from "./hooks/useAppEvents";
import { invalidateFinancialOpening } from "./lib/financial-opening";
import {
  useCallerIdNotifications,
  type CallerIdCustomerSearchRequest,
} from "./hooks/useCallerIdNotifications";
import { useAutoUpdater } from "./hooks/useAutoUpdater";
import { useWindowState } from "./hooks/useWindowState";
import { environment, updateAdminUrlFromSettings } from "../config/environment";
import {
  SUPABASE_RUNTIME_KEY_EVENT,
  applyRuntimeSupabaseKey,
  currentSupabasePublicCredentials,
} from "./services/supabase-runtime-key";
import { setSupabaseContext } from "../shared/supabase-config";
import { emitCompatEvent, getBridge, isBrowser, offEvent, onEvent } from "../lib";
import {
  getCachedTerminalCredentials,
  clearTerminalCredentialCache,
  refreshTerminalCredentialCache,
  updateTerminalCredentialCache,
} from "./services/terminal-credentials";
import { clearStoredAppointmentClaims } from "./services/appointment-checkout-claims";
import { startCardProviderMark } from './services/cardProviderMark';
import { DesktopRealtimeManager } from "./services/RealtimeManager";
import { RealtimeAuthService } from "./services/RealtimeAuthService";
import { SupportDoorbell } from './services/support/SupportDoorbell';
import { DesktopRealtimeLifecycleCoordinator } from "./services/DesktopRealtimeLifecycleCoordinator";
import {
  createTerminalRealtimeSession,
  type TerminalRealtimeSession,
} from "./services/terminal-realtime-client";
import {
  emitParityQueueStatus,
  PARITY_QUEUE_STATUS_EVENT,
  PARITY_SYNC_STATUS_EVENT,
  REALTIME_STATUS_EVENT,
  type ParitySyncSnapshot,
  runParitySyncCycle,
  startScheduledParityRetry,
} from "./services/ParitySyncCoordinator";
import { getServerReachable, subscribeServerReachability } from "./services/server-reachability";
import { MissedPlatformOrdersNoticeManager } from "./components/notices/MissedPlatformOrdersNoticeManager";
import { useOrderStore } from "./hooks/useOrderStore";
import {
  resolveTerminalAuthPausePresentation,
  resolveTerminalResetPresentation,
} from "./utils/terminal-lifecycle";
import { loginPinSlotForRole, rememberLoginPinLength } from "./utils/loginPinLength";

// Route code stays local in the Tauri bundle but is evaluated only when used.
// Background listeners remain outside these Suspense boundaries.
const CustomerDisplayPage = lazy(() => import('./pages/CustomerDisplayPage'));
const KitchenDisplayPage = lazy(() => import('./pages/KitchenDisplayPage'));
const OnboardingPage = lazy(() => import('./pages/OnboardingPage'));
const loadConnectionSettingsModal = () => import('./components/modals/ConnectionSettingsModal');
const ConnectionSettingsModal = lazy(loadConnectionSettingsModal);

function PageLoading() {
  const { t } = useI18n();
  return <div role="status" className="flex h-full items-center justify-center p-8">{t('app.loading')}</div>;
}

const INVALID_SESSION_IDENTITY_VALUES = new Set([
  '',
  'default-branch',
  'default-terminal',
  'default-organization',
  'default-org',
]);

const STARTUP_IPC_TIMEOUT_MS = 4000;
const STARTUP_CONFIG_SYNC_TIMEOUT_MS = 2500;
const AUTH_LOGIN_TIMEOUT_MS = 30_000;
// The sign-in screen's exit (card fades, logo glides to the middle) never holds the till longer than this.
const LOGIN_LEAVE_MAX_MS = 1600;
const CONFIGURED_TERMINAL_HINT_KEY = 'pos-terminal-configured';
const PARITY_QUEUE_REFRESH_INTERVAL_MS = 15_000;
const TOAST_CONTAINER_STYLE: React.CSSProperties = { zIndex: 2147483647 };
// Notification toasts are neutral frosted glass in both themes (founder,
// 11/11/2026); the colours live in glassmorphism.css (--toast-glass*).
const TOAST_OPTIONS = {
  duration: 3000,
  style: {
    background: 'var(--toast-glass)',
    color: 'var(--toast-glass-text)',
    border: '1px solid var(--toast-glass-border)',
    borderRadius: '14px',
    boxShadow: 'var(--toast-glass-shadow)',
    backdropFilter: 'blur(24px) grayscale(1)',
    WebkitBackdropFilter: 'blur(24px) grayscale(1)',
  },
  success: { iconTheme: { primary: '#10B981', secondary: 'white' } },
  error: { iconTheme: { primary: '#EF4444', secondary: 'white' } },
} as const;

type ConnectionSettingsSection = 'recovery' | 'printing' | null;
function normalizeSessionIdentityValue(value: unknown): string | undefined {
  if (typeof value !== 'string') {
    return undefined;
  }
  const trimmed = value.trim();
  if (!trimmed) {
    return undefined;
  }
  if (INVALID_SESSION_IDENTITY_VALUES.has(trimmed.toLowerCase())) {
    return undefined;
  }
  return trimmed;
}

function getConfiguredTerminalHint(): boolean {
  try {
    return localStorage.getItem(CONFIGURED_TERMINAL_HINT_KEY) === '1';
  } catch {
    return false;
  }
}

function setConfiguredTerminalHint(configured: boolean): void {
  try {
    if (configured) {
      localStorage.setItem(CONFIGURED_TERMINAL_HINT_KEY, '1');
    } else {
      localStorage.removeItem(CONFIGURED_TERMINAL_HINT_KEY);
    }
  } catch {
    // Ignore storage failures in restricted contexts.
  }
}

function inferConfiguredTerminalFallback(): boolean {
  const cached = getCachedTerminalCredentials();
  try {
    return (
      getConfiguredTerminalHint() ||
      Boolean(getSecureSessionSync()) ||
      Boolean(localStorage.getItem('admin_dashboard_url')) ||
      Boolean(cached.terminalId || cached.branchId || cached.organizationId)
    );
  } catch {
    return Boolean(
      getConfiguredTerminalHint() ||
        cached.terminalId ||
        cached.branchId ||
        cached.organizationId,
    );
  }
}

async function withStartupTimeout<T>(
  promise: Promise<T>,
  label: string,
  timeoutMs: number = STARTUP_IPC_TIMEOUT_MS,
): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<T>((_, reject) => {
        timer = setTimeout(() => {
          reject(new Error(`${label} timed out after ${timeoutMs}ms`));
        }, timeoutMs);
      }),
    ]);
  } finally {
    if (timer) {
      clearTimeout(timer);
    }
  }
}

async function resolveSessionOrganizationId(userData: any): Promise<string | undefined> {
  const userOrganizationId = normalizeSessionIdentityValue(userData?.organizationId);
  if (userOrganizationId) {
    return userOrganizationId;
  }

  const cached = getCachedTerminalCredentials();
  const cachedOrganizationId = normalizeSessionIdentityValue(cached.organizationId);
  if (cachedOrganizationId) {
    return cachedOrganizationId;
  }

  try {
    const refreshed = await withStartupTimeout(
      refreshTerminalCredentialCache(),
      'refreshTerminalCredentialCache',
    );
    const refreshedOrganizationId = normalizeSessionIdentityValue(refreshed.organizationId);
    if (refreshedOrganizationId) {
      return refreshedOrganizationId;
    }
  } catch (error) {
    console.warn('[App] Failed to refresh terminal identity for session shaping:', error);
  }

  return undefined;
}

async function enrichSessionUserWithOrganization(userData: any): Promise<any> {
  if (!userData || typeof userData !== 'object') {
    return userData;
  }

  const cachedIdentity = await refreshTerminalCredentialCache().catch(() => getCachedTerminalCredentials());
  const terminalId =
    normalizeSessionIdentityValue(userData.terminalId) ??
    normalizeSessionIdentityValue(cachedIdentity.terminalId);
  const branchId =
    normalizeSessionIdentityValue(userData.branchId) ??
    normalizeSessionIdentityValue(cachedIdentity.branchId);
  const organizationId =
    (await resolveSessionOrganizationId(userData)) ??
    normalizeSessionIdentityValue(userData.organizationId) ??
    normalizeSessionIdentityValue(cachedIdentity.organizationId);

  updateTerminalCredentialCache({
    terminalId: terminalId ?? '',
    branchId: branchId ?? '',
    organizationId: organizationId ?? '',
  });
  return {
    ...userData,
    terminalId: terminalId ?? userData.terminalId ?? '',
    branchId: branchId ?? userData.branchId ?? '',
    organizationId: organizationId ?? userData.organizationId,
  };
}

export function ConfigGuard({ children }: { children: React.ReactNode }) {
  const { t } = useI18n();
  const bridge = getBridge();
  const [isConfigured, setIsConfigured] = useState<boolean | null>(null);
  const configuredState = useRef<boolean | null>(null);
  const updateConfiguredState = useCallback((configured: boolean) => {
    // Native lifecycle events can arrive in the same React batch as a reset.
    configuredState.current = configured;
    setIsConfigured(configured);
  }, []);

  // The card provider mark loads on its own; nothing here waits for it.
  useEffect(() => startCardProviderMark(), []);

  // Check configuration status on startup and sync credentials to in-memory cache
  useEffect(() => {
    const checkConfiguration = async () => {
      if (isBrowser()) {
        // Non-native environment (dev), assume configured
        updateConfiguredState(true);
        return;
      }
      try {
        // Yield to the event loop so React can flush the initial render
        // before we start invoking Tauri IPC commands.
        await new Promise(resolve => setTimeout(resolve, 0));
        
        // Update admin URL from stored settings (for API calls)
        await withStartupTimeout(
          updateAdminUrlFromSettings(),
          'updateAdminUrlFromSettings',
          STARTUP_CONFIG_SYNC_TIMEOUT_MS,
        ).catch((error) => {
          console.warn('[ConfigGuard] Admin URL refresh skipped:', error);
        });

        console.log('[ConfigGuard] Calling settings:is-configured...');
        const result: any = await withStartupTimeout(
          bridge.settings.isConfigured(),
          'settings.isConfigured',
        );
        console.log('[ConfigGuard] settings:is-configured result:', JSON.stringify(result));
        
        // Handle both direct response and handleIPCError wrapped response
        // Direct: { configured: boolean, reason: string }
        // Wrapped: { success: boolean, data: { configured: boolean, reason: string } }
        const configData = result?.data ?? result;
        const isConfiguredValue = configData?.configured ?? false;
        const reason = configData?.reason ?? 'Unknown';
        
        console.log('[ConfigGuard] Parsed: configured=%s, reason=%s', isConfiguredValue, reason);
        setConfiguredTerminalHint(Boolean(isConfiguredValue));
        updateConfiguredState(isConfiguredValue);
        console.log('[ConfigGuard] isConfigured set to:', isConfiguredValue);

        // If not configured, ensure we clear any stale session data
        if (!isConfiguredValue) {
          console.log('Terminal not configured, clearing stale session data');
          invalidateFinancialOpening();
          void clearSecureSession();
          clearTerminalCredentialCache();
          clearStoredAppointmentClaims();
        } else {
          // If configured, sync terminal identity from the main process to the
          // in-memory cache. Native admin fetches handle POS authentication.
          try {
            const [settings, config] = await Promise.all([
              withStartupTimeout(
                bridge.terminalConfig.getSettings(),
                'terminalConfig.getSettings',
                STARTUP_CONFIG_SYNC_TIMEOUT_MS,
              ).catch(() => null),
              withStartupTimeout(
                bridge.terminalConfig.getFullConfig(),
                'terminalConfig.getFullConfig',
                STARTUP_CONFIG_SYNC_TIMEOUT_MS,
              ).catch(() => null),
            ]);

            const terminalId =
              config?.terminal_id ||
              settings?.['terminal.terminal_id'] ||
              settings?.terminal?.terminal_id;
            const branchId =
              config?.branch_id ||
              settings?.['terminal.branch_id'] ||
              settings?.terminal?.branch_id;
            const organizationId =
              config?.organization_id ||
              settings?.['terminal.organization_id'] ||
              settings?.terminal?.organization_id;

            console.log('[ConfigGuard] Resolved credentials:', {
              terminalId: terminalId || '(not found)',
              branchId: branchId || '(not found)',
              organizationId: organizationId || '(not found)',
            });

            if (terminalId) {
              updateTerminalCredentialCache({ terminalId });
            }
            if (branchId) {
              updateTerminalCredentialCache({ branchId });
            }
            if (organizationId) {
              updateTerminalCredentialCache({ organizationId });
            }
            setSupabaseContext({
              terminalId: terminalId || undefined,
              organizationId: organizationId || undefined,
              branchId: branchId || undefined,
              clientType: 'desktop',
            });
          } catch (syncErr) {
            console.warn('[ConfigGuard] Failed to sync terminal credentials cache:', syncErr);
          }
        }
      } catch (err) {
        console.error('Failed to check configuration:', err);
        const fallbackConfigured = inferConfiguredTerminalFallback();
        console.warn('[ConfigGuard] Falling back to cached configured hint:', {
          fallbackConfigured,
        });
        setConfiguredTerminalHint(fallbackConfigured);
        updateConfiguredState(fallbackConfigured);
      }
    };

    checkConfiguration();
  }, [bridge.settings, bridge.terminalConfig, updateConfiguredState]);

  // Listen for app:reset event (remote wipe / terminal deleted)
  useEffect(() => {
    const handleReset = (data: any) => {
      invalidateFinancialOpening();
      const reason = data?.reason || 'unknown';
      console.log('App reset triggered:', reason);

      const presentation = resolveTerminalResetPresentation(reason, t as never);

      // Clear all local storage
      void clearSecureSession();
      localStorage.removeItem("staff");
      localStorage.removeItem("activeShift");
      localStorage.removeItem("last_known_terminal_id");
      localStorage.removeItem("terminal_id");
      localStorage.removeItem("branch_id");
      localStorage.removeItem("organization_id");
      localStorage.removeItem("admin_dashboard_url");
      clearTerminalCredentialCache();
      // A stored appointment claim belongs to the identity just reset.
      clearStoredAppointmentClaims();
      setConfiguredTerminalHint(false);

      updateConfiguredState(false);

      toast.error(presentation.message, {
        duration: 8000,
        icon: <AlertTriangle className="w-4 h-4 text-yellow-500" />,
      });
    };

    onEvent('app:reset', handleReset);

    return () => {
      offEvent('app:reset', handleReset);
    };
  }, [t, updateConfiguredState]);

  useEffect(() => {
    const handleTerminalAuthPaused = (data: any) => {
      // Paused terminal auth always ends dedicated financial authority.
      invalidateFinancialOpening();
      // A failed onboarding request reports its own error and retry action.
      // An auth-pause event is not evidence that initial setup succeeded.
      if (configuredState.current !== true) return;
      console.warn('[ConfigGuard] Remote auth paused due to terminal identity drift:', data);

      const presentation = resolveTerminalAuthPausePresentation(data ?? {}, t as never);
      const canonicalTerminalId = presentation.canonicalTerminalId;

      if (canonicalTerminalId) {
        updateTerminalCredentialCache({ terminalId: canonicalTerminalId });
      }

      setConfiguredTerminalHint(true);

      const cached = getCachedTerminalCredentials();
      setSupabaseContext({
        terminalId: cached.terminalId || canonicalTerminalId || undefined,
        organizationId: cached.organizationId || undefined,
        branchId: cached.branchId || undefined,
        clientType: 'desktop',
      });

      const openConnectionSettings = () => {
        if (typeof window !== 'undefined') {
          window.dispatchEvent(
            new CustomEvent('pos:recovery-route', {
              detail: { screen: 'connectionSettings' },
            }),
          );
        }
      };

      const refreshTerminalConfig = async () => {
        try {
          const result: any = await bridge.terminalConfig.syncFromAdmin();
          const payload = result?.data ?? result;
          if (payload?.success === false) {
            throw new Error(payload?.error || 'terminal_config_sync_failed');
          }
          toast.success(
            t(
              'system.remoteAuthPausedRefreshSuccess',
              'Terminal settings refreshed. Remote sync can resume.',
            ),
          );
        } catch (error) {
          console.warn('[ConfigGuard] Failed to refresh terminal config after auth pause:', error);
          toast.error(
            t(
              'system.remoteAuthPausedRefreshFailed',
              'Failed to refresh terminal settings. Opening connection settings.',
            ),
          );
          openConnectionSettings();
        }
      };

      toast.custom(
        (toastInstance) => (
          <div className="max-w-md rounded-2xl border border-(--pos-s-border) bg-slate-950/95 p-4 text-sm text-slate-100 shadow-2xl">
            <div className="flex items-start gap-3">
              <AlertTriangle className="mt-0.5 h-4 w-4 text-yellow-400" />
              <div className="space-y-3">
                <p>{presentation.message}</p>
                <div className="flex flex-wrap gap-2">
                  <button
                    className="rounded-full bg-yellow-400 px-3 py-1.5 text-xs font-semibold text-slate-950"
                    onClick={() => {
                      toast.dismiss(toastInstance.id);
                      void refreshTerminalConfig();
                    }}
                  >
                    {t(
                      'system.remoteAuthPausedRefresh',
                      'Refresh settings',
                    )}
                  </button>
                  <button
                    className="rounded-full border border-slate-600 px-3 py-1.5 text-xs font-semibold text-slate-100"
                    onClick={() => {
                      toast.dismiss(toastInstance.id);
                      openConnectionSettings();
                    }}
                  >
                    {t(
                      'system.remoteAuthPausedSettings',
                      'Connection settings',
                    )}
                  </button>
                </div>
              </div>
            </div>
          </div>
        ),
        {
          id: 'terminal-auth-paused',
          duration: 12000,
        },
      );
    };

    onEvent('terminal-auth-paused', handleTerminalAuthPaused);

    return () => {
      offEvent('terminal-auth-paused', handleTerminalAuthPaused);
    };
  }, [bridge.terminalConfig, t]);

  // Listen for terminal-credentials-updated event (after onboarding)
  // This stores terminal identity in in-memory cache for immediate renderer access
  useEffect(() => {
    const handleCredentialsUpdated = (data: {
      terminalId?: string;
      terminal_id?: string;
      branchId?: string;
      branch_id?: string;
      organizationId?: string;
      organization_id?: string;
      config?: {
        terminal_id?: string;
        branch_id?: string;
        organization_id?: string;
      };
    }) => {
      console.log('[ConfigGuard] Terminal credentials updated');
      const terminalId = data?.terminalId || data?.terminal_id || data?.config?.terminal_id;
      const branchId = data?.branchId || data?.branch_id || data?.config?.branch_id;
      const organizationId =
        data?.organizationId || data?.organization_id || data?.config?.organization_id;

      if (terminalId) {
        updateTerminalCredentialCache({ terminalId });
      }
      if (branchId) {
        updateTerminalCredentialCache({ branchId });
      }
      if (organizationId) {
        updateTerminalCredentialCache({ organizationId });
      }
      if (configuredState.current === true) setConfiguredTerminalHint(true);
      const cached = getCachedTerminalCredentials();
      setSupabaseContext({
        terminalId: cached.terminalId || undefined,
        organizationId: cached.organizationId || undefined,
        branchId: cached.branchId || undefined,
        clientType: 'desktop',
      });
    };

    onEvent('terminal-credentials-updated', handleCredentialsUpdated);

    return () => {
      offEvent('terminal-credentials-updated', handleCredentialsUpdated);
    };
  }, []);

  // Listen for terminal-config-updated event (from heartbeat)
  // This updates in-memory terminal identity from server heartbeat
  useEffect(() => {
    const handleConfigUpdated = (data: {
      terminal_id?: string;
      branch_id?: string;
      organization_id?: string;
    }) => {
      console.log('[ConfigGuard] Terminal config updated from heartbeat:', data);
      if (data?.terminal_id) {
        updateTerminalCredentialCache({ terminalId: data.terminal_id });
      }
      if (data?.branch_id) {
        updateTerminalCredentialCache({ branchId: data.branch_id });
      }
      if (data?.organization_id) {
        updateTerminalCredentialCache({ organizationId: data.organization_id });
      }
      if (configuredState.current === true) setConfiguredTerminalHint(true);
      const cached = getCachedTerminalCredentials();
      setSupabaseContext({
        terminalId: cached.terminalId || undefined,
        organizationId: cached.organizationId || undefined,
        branchId: cached.branchId || undefined,
        clientType: 'desktop',
      });
    };

    onEvent('terminal-config-updated', handleConfigUpdated);

    return () => {
      offEvent('terminal-config-updated', handleConfigUpdated);
    };
  }, []);

  if (isConfigured === null) {
    return (
      <div className="min-h-screen bg-slate-50 flex items-center justify-center">
        <div className="text-center">
          <div className="w-16 h-16 border-4 border-t-transparent border-amber-400 rounded-full animate-spin mx-auto mb-4"></div>
          <p className="text-gray-800">{t('app.loading')}</p>
        </div>
      </div>
    );
  }

  if (isConfigured === false) {
    return (
      <ErrorBoundary>
        <ThemeProvider>
          <FullscreenAwareLayout>
            <PageLoadMotion animationKey="onboarding" className="h-full min-h-0">
              <Suspense fallback={<PageLoading />}>
                <OnboardingPage />
              </Suspense>
            </PageLoadMotion>
          </FullscreenAwareLayout>
        </ThemeProvider>
      </ErrorBoundary>
    );
  }

  return <>{children}</>;
}

/**
 * Helper function to convert autoUpdater state to UpdateStatus
 * Used by UpdateDialog to display the correct state
 */
function getUpdateStatus(autoUpdater: ReturnType<typeof useAutoUpdater>): UpdateStatus {
  if (autoUpdater.checking) return 'checking';
  if (autoUpdater.downloading) return 'downloading';
  if (autoUpdater.ready && autoUpdater.updateInfo?.version) return 'downloaded';
  if (autoUpdater.error) return 'error';
  if (autoUpdater.available) return 'available';
  return 'not-available';
}

function getFrameUpdateStatus(autoUpdater: ReturnType<typeof useAutoUpdater>): AppFrameUpdateStatus {
  if (autoUpdater.installingVersion) return 'installing';
  if (autoUpdater.installPending) return 'install-pending';
  if (autoUpdater.checking) return 'checking';
  if (autoUpdater.downloading) return 'downloading';
  if (autoUpdater.ready && autoUpdater.updateInfo?.version) return 'downloaded';
  if (autoUpdater.error) return 'error';
  if (autoUpdater.available) return 'available';
  return 'not-available';
}

function getFrameUpdateLabel(
  status: AppFrameUpdateStatus,
  t: ReturnType<typeof useI18n>['t'],
): string {
  switch (status) {
    case 'checking':
      return t('updates.title.checking', 'Checking for Updates');
    case 'available':
      return t('updates.title.available', 'Update Available');
    case 'downloading':
      return t('updates.title.downloading', 'Downloading Update');
    case 'downloaded':
    case 'install-pending':
      return t('updates.title.downloaded', 'Update Ready');
    case 'installing':
      return t('updates.title.installing', 'Installing Update');
    case 'error':
      return t('updates.title.error', 'Update Error');
    case 'not-available':
    default:
      return t('updates.title.upToDate', "You're Up to Date");
  }
}

function getFrameUpdateDetail(
  autoUpdater: ReturnType<typeof useAutoUpdater>,
  status: AppFrameUpdateStatus,
  t: ReturnType<typeof useI18n>['t'],
): string | null {
  if (status === 'downloading' && typeof autoUpdater.progress?.percent === 'number') {
    return `${Math.round(autoUpdater.progress.percent)}%`;
  }

  if (status === 'error') {
    return t('updates.actions.retry', 'Retry');
  }

  const version = autoUpdater.updateInfo?.version || autoUpdater.downloadedVersion;
  if (
    version &&
    ['available', 'downloaded', 'install-pending', 'installing'].includes(status)
  ) {
    return `v${version}`;
  }

  if (
    status === 'not-available' &&
    autoUpdater.currentVersion &&
    autoUpdater.currentVersion.toLowerCase() !== 'unknown'
  ) {
    return `v${autoUpdater.currentVersion}`;
  }

  return null;
}

/**
 * Runs the caller-ID hook beneath ModuleProvider. AppContent opens that
 * provider in its own returns (B45: it must re-read the store's module scope
 * in the render that opens the signed-in till), so no hook that reads
 * useModules() may run in AppContent's body.
 */
function CallerIdNotifications(props: {
  active: boolean;
  onOpenCustomerSearch: (request: CallerIdCustomerSearchRequest) => void;
}) {
  useCallerIdNotifications(props);
  return null;
}

function AppContent() {
  // Hydrates country-derived formatting and rerenders when the native snapshot changes.
  useTerminalSettings(true);
  const { t } = useI18n();
  const bridge = getBridge();
  const [user, setUser] = useState<any>(null);
  useEffect(() => {
    if (isBrowser()) return;
    let disposed = false;
    const unlisten = listen<{ sessionId: string; expiresAt: string }>('app-login-renewed', ({ payload }) => {
      if (disposed) return;
      const cached = getSecureSessionSync();
      if (cached?.sessionId === payload.sessionId) {
        void setSecureSession({ ...cached, expiresAt: payload.expiresAt });
      }
    }).catch(() => undefined);
    return () => { disposed = true; void unlisten.then(stop => stop?.()); };
  }, []);
  // Founder 31/10 («να κατεβαίνει από εκεί που είναι στο κέντρο και μετά να κάνει zoom ... σβήνοντας και το
  // modal του login»): the sign-in screen starts leaving the moment the PIN is accepted (the card fades while
  // its logo glides down to the middle), the session is completed meanwhile, then the whole sign-in layer
  // zooms towards the cashier over the till. A session restored at start-up does not play it.
  const [loginExit, setLoginExit] = useState<'leaving' | 'opening' | 'returning' | null>(null);
  const loginLeftRef = useRef<(() => void) | null>(null);
  /** This till's own sign-out is running (its slow gold fade over the till). */
  const signingOutRef = useRef(false);
  // The sign-in layer leaves on a timer once the till has shown through, never on the animation's end
  // (the motion rule: nothing waits for an animation).
  // Signing out plays it backwards (founder 31/10); the screen is a plain sign-in screen again after it.
  useEffect(() => {
    if (loginExit !== 'returning') return;
    const home = window.setTimeout(() => setLoginExit(null), LOGIN_RETURN_TOTAL_S * 1000 + 60);
    return () => window.clearTimeout(home);
  }, [loginExit]);
  useEffect(() => {
    if (!user || loginExit !== 'opening') return;
    const gone = window.setTimeout(
      () => setLoginExit(null),
      (LOGIN_TILL_REVEAL_DELAY_S + LOGIN_TILL_REVEAL_S) * 1000 + 60,
    );
    return () => window.clearTimeout(gone);
  }, [user, loginExit]);
  const [isLoading, setIsLoading] = useState(true);
  const [showConnectionSettings, setShowConnectionSettings] = useState(false);
  const [connectionSettingsInitialSection, setConnectionSettingsInitialSection] =
    useState<ConnectionSettingsSection>(null);
  const [tillHealthState, setTillHealthState] = useState<TillHealthHeadline>('loading');
  const reopenHealthIssue = useRef<string | null>(null);
  const [realtimeReady, setRealtimeReady] = useState(false);
  const [terminalRealtimeSession, setTerminalRealtimeSession] =
    useState<TerminalRealtimeSession | null>(null);
  const [callerIdCustomerSearchQueue, setCallerIdCustomerSearchQueue] =
    useState<CallerIdCustomerSearchRequest[]>([]);
  const callerIdCustomerSearch = callerIdCustomerSearchQueue[0] ?? null;
  const { setStaff } = useShift();
  const autoUpdater = useAutoUpdater();
  const windowState = useWindowState();
  // The version whose "available" pill the user already clicked THIS run.
  // Deliberately in-memory (founder spec 2026-08-18): once opened, the pill
  // stays gone until the app restarts — but a DIFFERENT version arriving in
  // the same session still announces itself.
  const [updatePillSeenForVersion, setUpdatePillSeenForVersion] = useState<string | null>(null);
  const openUpdateCheck = useCallback(() => {
    autoUpdater.openUpdateDialog();
  }, [autoUpdater.openUpdateDialog]);
  const frameUpdate = useMemo<AppFrameUpdate | undefined>(() => {
    const status = getFrameUpdateStatus(autoUpdater);
    if (status === 'not-available' || status === 'checking') {
      return undefined;
    }

    const hasActionableUpdate =
      autoUpdater.available ||
      autoUpdater.ready ||
      autoUpdater.downloading ||
      autoUpdater.installPending ||
      !!autoUpdater.installingVersion ||
      !!autoUpdater.downloadedVersion ||
      (status === 'error' && Boolean(autoUpdater.updateInfo?.version));

    if (!hasActionableUpdate) {
      return undefined;
    }

    const availableVersion = autoUpdater.updateInfo?.version || null;
    // Once the user has OPENED this version's announcement, the pill stays
    // hidden for the rest of the run (it returns on the next launch, or for
    // a different version). Active work — downloading, installing — still
    // shows: that is progress the user started, not a nag.
    if (
      status === 'available' &&
      availableVersion &&
      updatePillSeenForVersion === availableVersion
    ) {
      return undefined;
    }

    const onOpen = () => {
      if (status === 'available' && availableVersion) {
        setUpdatePillSeenForVersion(availableVersion);
      }
      autoUpdater.openUpdateDialog();
    };

    return {
      status,
      label: getFrameUpdateLabel(status, t),
      detail: getFrameUpdateDetail(autoUpdater, status, t),
      busy: status === 'downloading' || status === 'installing',
      onOpen,
    };
  }, [
    autoUpdater.available,
    autoUpdater.checking,
    autoUpdater.currentVersion,
    autoUpdater.downloadedVersion,
    autoUpdater.downloading,
    autoUpdater.error,
    autoUpdater.installPending,
    autoUpdater.installingVersion,
    autoUpdater.openUpdateDialog,
    autoUpdater.progress?.percent,
    autoUpdater.ready,
    autoUpdater.updateInfo?.version,
    t,
    updatePillSeenForVersion,
  ]);
  const silentRefreshOrders = useOrderStore((state) => state.silentRefresh);
  const parityQueueStatusRef = useRef<{
    pending: number;
    failed: number;
    conflicts: number;
    total: number;
  }>({
    pending: 0,
    failed: 0,
    conflicts: 0,
    total: 0,
  });
  const paritySyncSnapshotRef = useRef<ParitySyncSnapshot | null>(null);
  const stopRealtimeAuthRef = useRef<() => void>(() => {});

  const openConnectionSettings = useCallback(
    (section: ConnectionSettingsSection = null) => {
      if (!user) {
        setShowConnectionSettings(false);
        setConnectionSettingsInitialSection(null);
        return;
      }

      bridge.terminalConfig.refresh().catch(() => {
        // Ignore refresh errors and still open recovery/settings.
      });
      setConnectionSettingsInitialSection(section);
      setShowConnectionSettings(true);
    },
    [bridge.terminalConfig, user],
  );

  const closeConnectionSettings = useCallback(() => {
    setShowConnectionSettings(false);
    setConnectionSettingsInitialSection(null);
  }, []);

  const openCallerIdCustomerSearch = useCallback(
    (request: CallerIdCustomerSearchRequest) => {
      setCallerIdCustomerSearchQueue((queue) =>
        queue.some((pending) => pending.requestKey === request.requestKey)
          ? queue
          : [...queue, request],
      );
    },
    [],
  );

  const closeCallerIdCustomerSearch = useCallback(() => {
    setCallerIdCustomerSearchQueue((queue) => queue.slice(1));
  }, []);

  // Founder 23/11: the till's call record notes that staff went on from a
  // call's customer search to an order. An observer only: it never throws and
  // never waits, so the order goes on whatever becomes of the note.
  const noteCallerIdOrderStarted = useCallback(
    (customer: { id?: unknown } | null) => {
      recordCallerIdOrderStarted(callerIdCustomerSearch, customer);
    },
    [callerIdCustomerSearch],
  );

  useEffect(() => {
    const handleRecoveryRoute = (event: Event) => {
      const detail = (event as CustomEvent<{
        screen?: string;
        orderId?: string | null;
        orderNumber?: string | null;
        params?: Record<string, unknown>;
      }>).detail;
      if (!detail?.screen) {
        return;
      }

      if (detail.screen === 'connectionSettings') {
        // 'printing': the Health view's printer action (printer settings and
        // the print queue).
        const requestedSection =
          detail.params?.section === 'recovery'
            ? 'recovery'
            : detail.params?.section === 'printing'
              ? 'printing'
              : null;
        openConnectionSettings(requestedSection);
        return;
      }

      if (detail.screen === 'orderPayment') {
        if (typeof window !== 'undefined') {
          openRecoveryOrderPayment(detail);
        }
      }
    };

    window.addEventListener('pos:recovery-route', handleRecoveryRoute as EventListener);
    return () => {
      window.removeEventListener('pos:recovery-route', handleRecoveryRoute as EventListener);
    };
  }, [openConnectionSettings]);

  // Auto-check for updates on app startup
  useEffect(() => {
    if (environment.NODE_ENV === 'development') {
      return;
    }

    if (
      !autoUpdater.hydrated ||
      autoUpdater.ready ||
      autoUpdater.installPending ||
      !!autoUpdater.installingVersion
    ) {
      return;
    }

    // Wait 5 seconds after app starts to check for updates
    const checkUpdatesTimer = setTimeout(() => {
      console.log('[App] Auto-checking for updates on startup');
      autoUpdater.checkForUpdates();
    }, 5000);

    return () => clearTimeout(checkUpdatesTimer);
  }, [
    autoUpdater.checkForUpdates,
    autoUpdater.hydrated,
    autoUpdater.installPending,
    autoUpdater.installingVersion,
    autoUpdater.ready,
  ]);

  useEffect(() => {
    const handleManualUpdateShortcut = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.shiftKey && event.key.toLowerCase() === 'u') {
        event.preventDefault();
        openUpdateCheck();
      }
    };

    window.addEventListener('keydown', handleManualUpdateShortcut);
    return () => window.removeEventListener('keydown', handleManualUpdateShortcut);
  }, [openUpdateCheck]);

  // Use custom hook for app events
  const { isShuttingDown, shutdownState } = useAppEvents({
    onLogout: (reason) => {
      // Founder 31/10 («κίτρινο όλο σιγά σιγά»): the native sign-out announces itself as a session end;
      // while this till's own sign-out runs, that must not drop the till and cut the slow gold fade short.
      if (reason === 'logout' && signingOutRef.current) return;
      invalidateFinancialOpening();
      stopRealtimeAuthRef.current();
      void clearSecureSession();
      setUser(null);
      // Do NOT clear shift on session timeout to preserve active shift per EOD policy
    }
  });
  const shutdownBlockerMetadata = useMemo(
    () => ({
      kind: shutdownState.kind,
      source: shutdownState.source,
      startedAt: shutdownState.startedAt,
    }),
    [shutdownState.kind, shutdownState.source, shutdownState.startedAt],
  );

  useBlockerRegistration({
    id: 'app-shutdown-overlay',
    label: 'App shutdown overlay',
    source: 'app-shell',
    active: isShuttingDown,
    metadata: shutdownBlockerMetadata,
  });

  useFreezeWatchdog({
    enabled: !!user && !isLoading,
    windowState,
  });

  // Start background menu version polling once a user session exists
  useMenuVersionPolling({ enabled: !!user });

  // Caller ID notifications (gated by module availability inside the hook).
  // The hook reads useModules(), so it runs in a child beneath the
  // ModuleProvider that every return below opens, never in AppContent's body.
  const callerIdNotifications = (
    <CallerIdNotifications
      active={Boolean(user)}
      onOpenCustomerSearch={openCallerIdCustomerSearch}
    />
  );

  useEffect(() => {
    if (!user) {
      setCallerIdCustomerSearchQueue([]);
    }
  }, [user]);



  useEffect(() => {
    if (!user || isBrowser()) {
      return;
    }

    let disposed = false;

    const refreshParityQueueStatus = async () => {
      await emitParityQueueStatus();
    };

    const syncNow = async (trigger: 'startup' | 'scheduled_retry' | 'online' | 'realtime') => {
      try {
        await runParitySyncCycle({ trigger });
      } catch (error) {
        if (!disposed) {
          console.warn('[App] Parity sync cycle failed:', error);
        }
      }
    };

    const handleParityQueueStatus = (status: {
      pending?: number;
      failed?: number;
      conflicts?: number;
      total?: number;
    } | null) => {
      parityQueueStatusRef.current = {
        pending:
          typeof status?.pending === 'number' && Number.isFinite(status.pending)
            ? status.pending
            : 0,
        failed:
          typeof status?.failed === 'number' && Number.isFinite(status.failed)
            ? status.failed
            : 0,
        conflicts:
          typeof status?.conflicts === 'number' && Number.isFinite(status.conflicts)
            ? status.conflicts
            : 0,
        total:
          typeof status?.total === 'number' && Number.isFinite(status.total)
            ? status.total
            : 0,
      };
    };

    const handleParitySyncStatus = (snapshot: ParitySyncSnapshot | null) => {
      paritySyncSnapshotRef.current = snapshot;
    };

    onEvent(PARITY_QUEUE_STATUS_EVENT, handleParityQueueStatus);
    onEvent(PARITY_SYNC_STATUS_EVENT, handleParitySyncStatus);
    // Start hearing the till's own connectivity check now, so its verdict is
    // known by the first retry tick.
    const stopServerReachability = subscribeServerReachability(() => {});
    void refreshParityQueueStatus();
    void syncNow('startup');

    const intervalId = window.setInterval(() => {
      void refreshParityQueueStatus();
    }, PARITY_QUEUE_REFRESH_INTERVAL_MS);

    // Offline week Ω2 (22/10/2026): the 30 s retry runs only while the till's
    // own connectivity check reaches the admin server, not on navigator.onLine
    // alone (still true during an ISP outage while the router is up).
    const stopScheduledRetry = startScheduledParityRetry({
      readQueueStatus: () => parityQueueStatusRef.current,
      readLastSnapshot: () => paritySyncSnapshotRef.current,
      readServerReachable: getServerReachable,
      run: () => {
        void syncNow('scheduled_retry');
      },
    });

    const handleOnline = () => {
      void syncNow('online');
    };

    window.addEventListener('online', handleOnline);

    return () => {
      disposed = true;
      window.clearInterval(intervalId);
      stopScheduledRetry();
      stopServerReachability();
      window.removeEventListener('online', handleOnline);
      offEvent(PARITY_QUEUE_STATUS_EVENT, handleParityQueueStatus);
      offEvent(PARITY_SYNC_STATUS_EVENT, handleParitySyncStatus);
    };
  }, [user]);

  // The Supabase public key can change at runtime: a till adopts the publishable key the
  // server hands it (Stage 3 of the key rotation). Realtime restarts on the new key.
  const [supabaseKeyRevision, setSupabaseKeyRevision] = useState(0);
  useEffect(() => {
    const handleKeyUpdated = () => setSupabaseKeyRevision((revision) => revision + 1);
    const handleRuntimeConfig = (payload: unknown) => {
      applyRuntimeSupabaseKey(payload);
    };
    window.addEventListener(SUPABASE_RUNTIME_KEY_EVENT, handleKeyUpdated);
    onEvent('terminal-config-updated', handleRuntimeConfig);
    return () => {
      window.removeEventListener(SUPABASE_RUNTIME_KEY_EVENT, handleKeyUpdated);
      offEvent('terminal-config-updated', handleRuntimeConfig);
    };
  }, []);

  useEffect(() => {
    if (!user || isBrowser()) {
      setRealtimeReady(false);
      setTerminalRealtimeSession(null);
      stopRealtimeAuthRef.current = () => {};
      return;
    }

    const { url: supabaseUrl, key: supabasePublicKey } = currentSupabasePublicCredentials();
    if (!supabaseUrl || !supabasePublicKey) {
      setRealtimeReady(false);
      setTerminalRealtimeSession(null);
      stopRealtimeAuthRef.current = () => {};
      return;
    }

    let disposed = false;
    let realtimeSession: TerminalRealtimeSession;
    try {
      realtimeSession = createTerminalRealtimeSession(
        supabaseUrl,
        supabasePublicKey,
      );
    } catch (error) {
      setRealtimeReady(false);
      setTerminalRealtimeSession(null);
      console.warn('[App] Failed to create terminal realtime client:', error);
      emitCompatEvent(REALTIME_STATUS_EVENT, { status: 'error' });
      return;
    }
    setTerminalRealtimeSession(realtimeSession);
    const authService = new RealtimeAuthService(realtimeSession.authClient);
    let activeSharedIdentity: string | null = null;
    const coordinator = new DesktopRealtimeLifecycleCoordinator({
      authService,
      resolveIdentity: async () => {
        const credentials = await refreshTerminalCredentialCache();
        const terminalId = normalizeSessionIdentityValue(credentials.terminalId);
        const organizationId = normalizeSessionIdentityValue(credentials.organizationId);
        const branchId = normalizeSessionIdentityValue(credentials.branchId);

        if (
          !terminalId ||
          !organizationId ||
          !branchId
        ) {
          return null;
        }

        const groupKey = credentials.groupKey || organizationId;
        const identityKey = JSON.stringify([organizationId, groupKey, terminalId]);
        if (activeSharedIdentity !== null && activeSharedIdentity !== identityKey) {
          emitCompatEvent('shared-data-invalidated', { reason: 'group-change', groupKey });
          void bridge.staffAuth.refreshDirectory().catch(() => {});
          void runParitySyncCycle({ trigger: 'realtime' }).catch(() => {});
        }
        activeSharedIdentity = identityKey;
        return { terminalId, organizationId, branchId, groupKey };
      },
      createManager: ({ organizationId, branchId, groupKey, terminalId }) => {
        const manager = new DesktopRealtimeManager({
          supabaseUrl,
          supabaseKey: supabasePublicKey,
          organizationId,
          branchId,
          terminalId,
          groupKey,
          onSharedDataChange: (payload) => {
            emitCompatEvent('shared-data-invalidated', { table: payload.table, groupKey });
            if (payload.table === 'staff' || payload.table === 'staff_branch_assignments') {
              void bridge.staffAuth.refreshDirectory().catch(() => {});
            }
            void runParitySyncCycle({ trigger: 'realtime' }).catch(() => {});
          },
          onOrderChange: () => {
            void silentRefreshOrders().catch(() => {});
          },
          onConfigChange: async () => {
            try {
              await bridge.terminalConfig.syncFromAdmin();
            } catch (error) {
              console.warn('[App] Failed to refresh terminal config after realtime update:', error);
            }
          },
          onModuleChange: (payload) => {
            emitCompatEvent('modules:refresh-needed', payload.new || payload.old || payload);
          },
          onFullSyncNeeded: () => {
            void runParitySyncCycle({ trigger: 'realtime' })
              .then(() => silentRefreshOrders().catch(() => {}))
              .catch((error) => {
                console.warn('[App] Full realtime sync failed:', error);
              });
          },
          onApiKeyRevoked: () => {
            toast.error(
              t('sync.messages.syncFailed', 'Sync failed') +
                ': realtime credentials were rejected.',
            );
          },
          onStatusChange: (status) => {
            emitCompatEvent(REALTIME_STATUS_EVENT, { status });
          },
          client: realtimeSession.client,
        });
        emitCompatEvent(REALTIME_STATUS_EVENT, {
          status: manager.getConnectionStatus(),
        });
        return manager;
      },
      // Destructive order deletes recover through the strict POS sync API.
      // The legacy org-topic broadcast remains disabled until a terminal- and
      // branch-private server policy is deployed end to end.
      subscribeAuthenticatedFeatures: () => {
        const doorbell = new SupportDoorbell(realtimeSession.client, authService);
        doorbell.start();
        return () => doorbell.stop();
      },
      onReadyChange: (ready) => {
        if (!disposed) {
          setRealtimeReady(ready);
        }
      },
      onError: (error) => {
        if (!disposed) {
          console.warn('[App] Failed to reconcile realtime lifecycle:', error);
          emitCompatEvent(REALTIME_STATUS_EVENT, { status: 'error' });
        }
      },
    });

    const stopRealtime = () => {
      coordinator.stop();
      emitCompatEvent(REALTIME_STATUS_EVENT, { status: 'disconnected' });
    };
    stopRealtimeAuthRef.current = stopRealtime;

    const handleTerminalCredentialsChanged = () => {
      void coordinator.credentialsChanged();
    };
    const handleTerminalConfigChanged = () => {
      void refreshTerminalCredentialCache().then(() => coordinator.refreshIdentity());
    };
    const handleTerminalAuthPaused = () => {
      stopRealtime();
    };

    onEvent('terminal-credentials-updated', handleTerminalCredentialsChanged);
    onEvent('terminal-config-updated', handleTerminalConfigChanged);
    onEvent('terminal-auth-paused', handleTerminalAuthPaused);
    onEvent('app:reset', handleTerminalAuthPaused);
    void coordinator.start();

    return () => {
      offEvent('terminal-credentials-updated', handleTerminalCredentialsChanged);
      offEvent('terminal-config-updated', handleTerminalConfigChanged);
      offEvent('terminal-auth-paused', handleTerminalAuthPaused);
      offEvent('app:reset', handleTerminalAuthPaused);
      coordinator.dispose();
      disposed = true;
      setTerminalRealtimeSession((current) =>
        current === realtimeSession ? null : current,
      );
      if (stopRealtimeAuthRef.current === stopRealtime) {
        stopRealtimeAuthRef.current = () => {};
      }
    };
  }, [bridge.terminalConfig, silentRefreshOrders, supabaseKeyRevision, t, user]);

  // Track hash route for unauthenticated screens so UI updates without reload
  const [hash, setHash] = useState<string>(typeof window !== 'undefined' ? window.location.hash : '');
  useEffect(() => {
    const onHash = () => setHash(window.location.hash);
    window.addEventListener('hashchange', onHash);
    return () => window.removeEventListener('hashchange', onHash);
  }, []);
  const externalDisplayKind = useMemo(() => resolveExternalDisplayKind(hash), [hash]);

  // Check if user is logged in on app start and validate session
  useEffect(() => {
    let disposed = false;

    const validateAndRestoreSession = async () => {
      try {
        // Wave 1 C6: ensure the secure-session cache is populated from
        // the OS keyring BEFORE any synchronous consumer (ActivityTracker,
        // shift-context fallbacks) runs. Hydration is idempotent — if
        // another call-site already kicked it off, this awaits the
        // in-flight promise.
        await hydrateSecureSession();
        const parsedUser = getSecureSessionSync();
        if (parsedUser) {
          try {

            // For local simple PIN login, just restore the session directly
            // (no database validation needed)
            if (parsedUser.staffId === 'local-simple-pin') {
              const enrichedUser = await withStartupTimeout(
                enrichSessionUserWithOrganization(parsedUser),
                'enrichSessionUserWithOrganization',
              ).catch(() => parsedUser);
              if (!disposed) {
                await setSecureSession(enrichedUser);
                setUser(enrichedUser);
                setStaff({
                  staffId: enrichedUser.staffId,
                  databaseStaffId: enrichedUser.databaseStaffId,
                  name: enrichedUser.staffName,
                  role: enrichedUser.role?.name || 'staff',
                  branchId: normalizeSessionIdentityValue(enrichedUser.branchId) || '',
                  terminalId: normalizeSessionIdentityValue(enrichedUser.terminalId) || '',
                  organizationId: normalizeSessionIdentityValue(enrichedUser.organizationId),
                });
                try {
                  ActivityTracker.setContext({
                    staffId: enrichedUser.staffId,
                    sessionId: enrichedUser.sessionId,
                    terminalId: enrichedUser.terminalId,
                    branchId: enrichedUser.branchId,
                  })
                } catch { }
              }
              return;
            }

            // For database-backed staff, validate session with main process
            if (!isBrowser()) {
              try {
                const validationResult = await withStartupTimeout(
                  bridge.staffAuth.validateSession(),
                  'staffAuth.validateSession',
                );

                if (!validationResult || !validationResult.valid) {
                  console.warn('Session invalid or expired, clearing local storage');
                  invalidateFinancialOpening();
                  void expireSecureSession();
                  return;
                }
              } catch (err) {
                console.error('Session validation failed:', err);
                invalidateFinancialOpening();
                void expireSecureSession();
                return;
              }
            }

            const enrichedUser = await withStartupTimeout(
              enrichSessionUserWithOrganization(parsedUser),
              'enrichSessionUserWithOrganization',
            ).catch(() => parsedUser);
            if (!disposed) {
              await setSecureSession(enrichedUser);
              setUser(enrichedUser);
              // Set staff in shift context
              setStaff({
                staffId: enrichedUser.staffId,
                databaseStaffId: enrichedUser.databaseStaffId,
                name: enrichedUser.staffName,
                role: enrichedUser.role?.name || 'staff',
                branchId: normalizeSessionIdentityValue(enrichedUser.branchId) || '',
                terminalId: normalizeSessionIdentityValue(enrichedUser.terminalId) || '',
                organizationId: normalizeSessionIdentityValue(enrichedUser.organizationId),
              });
              try {
                ActivityTracker.setContext({
                  staffId: enrichedUser.staffId,
                  sessionId: enrichedUser.sessionId,
                  terminalId: enrichedUser.terminalId,
                  branchId: enrichedUser.branchId,
                })
              } catch { }
            }

          } catch (err) {
            console.error('Error restoring session:', err);
            invalidateFinancialOpening();
            void expireSecureSession();
          }
        }
      } finally {
        if (!disposed) {
          setIsLoading(false);
        }
      }
    };

    void validateAndRestoreSession();

    return () => {
      disposed = true;
    };
  }, []);

  // Periodic session validation - DISABLED
  // Users should only be logged out when they explicitly log out, not due to
  // periodic validation failures which can occur due to network issues, database
  // connectivity, or RPC timeouts.
  //
  // Original code logged users out every 5 minutes if validation failed,
  // causing unwanted automatic logouts during normal operation.
  //
  // If session validation is needed in the future, consider:
  // 1. Only logging out on explicit "session terminated" responses
  // 2. Adding retry logic before logging out
  // 3. Distinguishing between network errors and actual session expiry

  // Login function that uses secure IPC
  const handleLogin = async (pin: string) => {
    console.log('[App.tsx handleLogin] Called with PIN:', pin === '' ? '(empty)' : '(provided)');
    try {
      // Call secure auth login through typed bridge
      console.log('[App.tsx handleLogin] Invoking auth:login bridge method...');
      const result: any = await withStartupTimeout(
        bridge.auth.login(pin),
        'auth.login',
        AUTH_LOGIN_TIMEOUT_MS,
      );
      console.log('[App.tsx handleLogin] IPC result:', JSON.stringify(result, null, 2));

      // Handle both response structures:
      // Old: { success, user }
      // New (handleIPCError wrapper): { success, data: { user } }
      const userData = result?.user || result?.data?.user;

      if (result && result.success && userData) {
        console.log('[App.tsx handleLogin] Login successful, setting user state...');

        // The PIN screen signs in by itself at the PIN's length: keep the digit count (never the PIN) of
        // the slot this PIN matched (founder 31/10, no sign-in button).
        void rememberLoginPinLength(bridge, [loginPinSlotForRole(userData.role)], pin.length);

        // The sign-in screen starts leaving now; the session is completed while it does.
        const loginScreenLeft = new Promise<void>((resolve) => {
          loginLeftRef.current = resolve;
          window.setTimeout(resolve, LOGIN_LEAVE_MAX_MS);
        });
        setLoginExit('leaving');

        const enrichedUser = await withStartupTimeout(
          enrichSessionUserWithOrganization(userData),
          'enrichSessionUserWithOrganization(login)',
          2500,
        ).catch((error) => {
          console.warn('[App.tsx handleLogin] Proceeding without enriched organization context:', error);
          return userData;
        });

        // Wave 1 C6: session persists through the OS keyring rather than
        // localStorage. `setSecureSession` updates the in-memory cache
        // first (so sync readers see the new session immediately) and
        // then writes through to the keyring.
        await setSecureSession(enrichedUser);

        // The logo has reached the middle (or the ceiling passed): the till mounts under the sign-in layer,
        // and two frames later, once that heavy first render is done, the layer zooms away.
        await loginScreenLeft;
        loginLeftRef.current = null;
        window.requestAnimationFrame(() => window.requestAnimationFrame(() => setLoginExit('opening')));

        // Update React state
        setUser(enrichedUser);
        setStaff({
          staffId: enrichedUser.staffId,
          databaseStaffId: enrichedUser.databaseStaffId,
          name: enrichedUser.staffName,
          role: enrichedUser.role?.name || 'staff',
          branchId: normalizeSessionIdentityValue(enrichedUser.branchId) || '',
          terminalId: normalizeSessionIdentityValue(enrichedUser.terminalId) || '',
          organizationId: normalizeSessionIdentityValue(enrichedUser.organizationId),
        });

        // Initialize activity tracking
        try {
          ActivityTracker.setContext({
            staffId: enrichedUser.staffId,
            sessionId: enrichedUser.sessionId,
            terminalId: enrichedUser.terminalId,
            branchId: enrichedUser.branchId,
          });
        } catch { }

        console.log('[App.tsx handleLogin] Returning true (success)');
        return true;
      }

      console.log('[App.tsx handleLogin] Result did not have success+user, returning false');
      console.log('[App.tsx handleLogin] result.success:', result?.success, 'result.user:', !!result?.user, 'result.data?.user:', !!result?.data?.user, 'error:', result?.error);
      return false;
    } catch (err) {
      console.error('[App.tsx handleLogin] Exception caught:', err);
      // A failure after the PIN was accepted brings the sign-in card back.
      loginLeftRef.current = null;
      setLoginExit(null);
      throw err;
    }
  };

  // Logout function
  const handleLogout = async () => {
    if (signingOutRef.current) return;
    signingOutRef.current = true;
    try {
      // Fence dedicated financial authority before any await; shift/EOD state stays.
      invalidateFinancialOpening();
      stopRealtimeAuthRef.current();
      // Founder 31/10 («και στο Logout το ίδιο animation σε reverse»): the sign-in layer fades in over the
      // till as the gold pearl; the till leaves once it is covered (a bounded timer, never the animation's end).
      setLoginExit('returning');
      const covered = new Promise<void>((resolve) => window.setTimeout(resolve, LOGIN_RETURN_COVER_S * 1000));
      try {
        await bridge.auth.logout();
      } catch (e) {
        console.error('auth:logout failed', e);
      }
      await covered;
      void clearSecureSession();
      setUser(null);
      // Do NOT clear shift context on explicit logout; EOD Z Report will clear shifts
    } finally {
      signingOutRef.current = false;
    }
  };

  useEffect(() => {
    const signInForHealth = (event: Event) => {
      const issueId = (event as CustomEvent<{ issueId: string }>).detail?.issueId;
      if (!issueId || !user) return;
      reopenHealthIssue.current = issueId;
      void handleLogout();
    };
    window.addEventListener('pos:health-sign-in', signInForHealth);
    return () => window.removeEventListener('pos:health-sign-in', signInForHealth);
  }, [user, handleLogout]);

  useEffect(() => {
    if (!user || !reopenHealthIssue.current) return;
    const issueId = reopenHealthIssue.current;
    const timer = window.setTimeout(() => {
      reopenHealthIssue.current = null;
      openTillHealth({ preferredIssueId: issueId });
    }, 0);
    return () => window.clearTimeout(timer);
  }, [user]);

  if (externalDisplayKind) {
    const ExternalDisplayPage =
      externalDisplayKind === 'kitchen_display' ? KitchenDisplayPage : CustomerDisplayPage;

    return (
      <ModuleProvider>
      {callerIdNotifications}
      <ErrorBoundary>
        <ThemeProvider>
          <HashRouter>
            <div className="h-screen w-screen overflow-hidden bg-black">
              <PageLoadMotion animationKey={externalDisplayKind} className="h-full w-full">
                <Suspense fallback={<PageLoading />}>
                  <ExternalDisplayPage />
                </Suspense>
              </PageLoadMotion>
            </div>
            <Toaster
              position="top-center"
              containerStyle={TOAST_CONTAINER_STYLE}
              toastOptions={TOAST_OPTIONS}
            />
          </HashRouter>
        </ThemeProvider>
      </ErrorBoundary>
      </ModuleProvider>
    );
  }

  // Show loading spinner during initial check
  if (isLoading) {
    return (
      <ModuleProvider>
      {callerIdNotifications}
      <div className="min-h-screen bg-slate-50 flex items-center justify-center">
        <div className="text-center">
          <div className="w-16 h-16 border-4 border-t-transparent border-amber-400 rounded-full animate-spin mx-auto mb-4"></div>
          <p className="text-gray-800">{t('app.loading')}</p>
        </div>
      </div>
      </ModuleProvider>
    );
  }

  const updateDialog = (
    <UpdateDialog
      isOpen={autoUpdater.updateDialogOpen}
      onClose={autoUpdater.closeUpdateDialog}
      status={getUpdateStatus(autoUpdater)}
      updateInfo={autoUpdater.updateInfo}
      progress={autoUpdater.progress}
      error={autoUpdater.error}
      currentVersion={autoUpdater.currentVersion}
      onDownload={autoUpdater.downloadUpdate}
      onCancel={autoUpdater.cancelDownload}
      onInstall={autoUpdater.installUpdate}
      onInstallLater={autoUpdater.scheduleInstallOnNextRestart}
      onRetry={autoUpdater.checkForUpdates}
    />
  );

  // The sign-in layer: the whole window before a sign-in; after it, the same mounted layer stays above the
  // till while it zooms away (founder 31/10), so the logo keeps its place instead of jumping.
  const isOpeningTill = !!user && loginExit === 'opening';
  const loginLayer = !user || loginExit !== null ? (
    <motion.div
      key="login-layer"
      data-testid="login-layer"
      className={user ? 'fixed inset-0 z-[10000]' : 'contents'}
      style={{ transformOrigin: '50% 50%' }}
      // Signing out mounts it transparent over the till and fades it in as the gold pearl.
      initial={loginExit === 'returning' && user ? { opacity: 0 } : false}
      // The logo dives into its pearl (LoginPage); the till shows through the gold as the layer fades.
      animate={{ opacity: isOpeningTill ? 0 : 1 }}
      transition={
        isOpeningTill
          ? { delay: LOGIN_TILL_REVEAL_DELAY_S, duration: LOGIN_TILL_REVEAL_S, ease: 'easeInOut' }
          : loginExit === 'returning'
          ? { duration: LOGIN_RETURN_COVER_S, ease: 'easeInOut' }
          : { duration: 0 }
      }
    >
      <ErrorBoundary>
        <ThemeProvider>
          <FullscreenAwareLayout update={frameUpdate} windowState={windowState}>
            {!user && <SupportBanner />}
            <PageLoadMotion animationKey="login" className="h-full min-h-0">
              <LoginPage
                onLogin={handleLogin}
                exitPhase={loginExit}
                onLeft={() => loginLeftRef.current?.()}
              />
            </PageLoadMotion>
          </FullscreenAwareLayout>
          {!user && updateDialog}
          {!user && (
            <Toaster
              position="top-center"
              containerStyle={TOAST_CONTAINER_STYLE}
              toastOptions={TOAST_OPTIONS}
            />
          )}
        </ThemeProvider>
      </ErrorBoundary>
    </motion.div>
  ) : null;

  // Keep the provider mounted through PIN login and let it read the scope
  // again in the same render that opens the signed-in till.
  return (
    <ModuleProvider>
    {callerIdNotifications}
    {user ? (
    <ErrorBoundary key="main-layer">
      <ThemeProvider>
        <HashRouter>
          <FullscreenAwareLayout update={frameUpdate} windowState={windowState}>
            {/* Shutdown/Restart Overlay */}
            <SupportBanner />
            {isShuttingDown && (
              <div className="fixed inset-0 bg-black/80 backdrop-blur-sm z-50 flex items-center justify-center">
                <div className="bg-white/10 backdrop-blur-md rounded-3xl p-8 shadow-2xl border border-white/30 text-center">
                  <div className="w-16 h-16 border-4 border-t-transparent border-white rounded-full animate-spin mx-auto mb-4"></div>
                  <h2 className="text-2xl font-bold text-white mb-2">{t('app.pleaseWait')}</h2>
                  <p className="text-white/80">
                    {shutdownState.kind === 'restart'
                      ? t('system.restarting')
                      : t('app.shuttingDownMessage')}
                  </p>
                </div>
              </div>
            )}

            {/* Founder 31/10: health, expenses and theme in a small fixed rail on the right (health used
                to float top-left of the page, expenses top-right). */}
            <UtilityRail onHealthState={setTillHealthState} />



            <GlobalCashierGate>
            <Suspense fallback={<PageLoading />}>
              {/* The local KDS / Customer Display providers wrap the routes
                  but stay outside their error boundary (AppRoutes): a page
                  that crashes is replaced by the fallback without resetting
                  the connected screens. */}
              <LocalPreparationScopeSync />
              <KitchenDisplayProvider><CustomerDisplayProvider>
              <AppRoutes
                onLogout={handleLogout}
                onOpenConnectionSettings={openConnectionSettings}
              />
              </CustomerDisplayProvider></KitchenDisplayProvider>
            </Suspense>

            <CallerIdCustomerSearchModalHost
              request={callerIdCustomerSearch}
              onClose={closeCallerIdCustomerSearch}
              onContinueToOrderType={noteCallerIdOrderStarted}
            />

            {/* Founder 23/11: «Πρόσφατες κλήσεις», the till's own call record behind a phone
                button in the right rail. A row opens the same customer search a call opens. */}
            <RecentCallsHost onSearchCustomer={openCallerIdCustomerSearch} />

            <CashierRecovery>
            <DeferredModal isOpen={showConnectionSettings} onClose={closeConnectionSettings} preload={loadConnectionSettingsModal}>
              <ConnectionSettingsModal
                isOpen={showConnectionSettings}
                initialSection={connectionSettingsInitialSection}
                onCheckForUpdates={openUpdateCheck}
                tillHealthState={tillHealthState}
                onOpenTillHealth={openTillHealth}
                onClose={closeConnectionSettings}
              />
            </DeferredModal>
            </CashierRecovery>

            {/* Sync Notification Manager */}
            <OrderNoticeHost />
            <SyncNotificationManager
              onSettingsUpdate={(settings) => {
                console.log('Settings updated:', settings);
                // Handle settings updates here
              }}
              onStaffPermissionUpdate={(update) => {
                console.log('Staff permission updated:', update);
                // Handle staff permission updates here
              }}
              onHardwareConfigUpdate={(update) => {
                console.log('Hardware config updated:', update);
                // Handle hardware config updates here
              }}
            />

            {/* Invoice capture notifications + watched-folder PDF rendering.
                Mounted at the app root, not on the suppliers page, so a scan
                that arrives while the user is taking an order still becomes a
                readable capture and still announces itself. [R3.6, R11.9] */}
            <CaptureNotificationManager />

            {/* Blocking provider-cancellation notice. Mounted at the app root
                (not on the orders page) so a provider cancelling an order
                stays visible to staff no matter what screen they are on;
                hides immediately when `user` clears on logout. */}
            <CancellationNoticeManager enabled={Boolean(user)} />
            <DriverReturnNoticeManager enabled={Boolean(user)} />
            <DriverAcceptanceNoticeManager enabled={Boolean(user)} />
            <WaiterServiceRequestManager enabled={Boolean(user)} />
            <AiReceptionistInboxHost enabled={Boolean(user)} />
            {/* A phone shift that closes shows on the Main (founder rule
                13/10/2026: phones hand over to the Main). Main only. */}
            <PhoneShiftNoticeManager enabled={Boolean(user)} />
            {/* efood/Wolt orders the server declined while this till was
                offline (Android parity, offline week 22/10/2026). */}
            <MissedPlatformOrdersNoticeManager enabled={Boolean(user)} />

            {/* Incoming platform / customer orders waiting for accept /
                decline. Mounted here, beside the routes and never inside
                one, so no navigation unmounts it: it rings and shows on
                every page, /new-order included (that route renders without
                RefactoredMainLayout). The routes carry their own error
                boundary (AppRoutes), so a page that crashes cannot reach the
                boundary around this whole tree and unmount it either. Off
                while logged out and on waiter terminals. */}
            <IncomingOrderAlertManager enabled={Boolean(user)} />
            </GlobalCashierGate>

            <PortaledToaster
              position="top-center"
              containerStyle={TOAST_CONTAINER_STYLE}
              toastOptions={TOAST_OPTIONS}
            />

            {/* Unified Update Dialog - handles all update states */}
            <CashierRecovery>{updateDialog}</CashierRecovery>
          </FullscreenAwareLayout>
        </HashRouter>
      </ThemeProvider>
    </ErrorBoundary>
    ) : null}
    {loginLayer}
    </ModuleProvider>
  );
}

function App() {
  // A connected display consumes only the owner's local snapshot. Do not mount the
  // POS bootstrap/providers (and their independent sync services) in this window.
  const connectedDisplay = resolveExternalDisplayKind(window.location.hash);
  if (connectedDisplay) {
    return <MotionConfig reducedMotion="user"><I18nextProvider i18n={displayI18n}><ErrorBoundary><ThemeProvider>
      <Suspense fallback={<PageLoading />}>{connectedDisplay === 'kitchen_display' ? <KitchenDisplayPage /> : <CustomerDisplayPage />}</Suspense>
    </ThemeProvider></ErrorBoundary></I18nextProvider></MotionConfig>;
  }
  // One motion policy for every screen: framer-motion follows the Windows
  // "reduce motion" setting (transforms become instant, opacity fades stay).
  return (
    <MotionConfig reducedMotion="user">
    <I18nProvider>
      <ConfigGuard>
        <ShiftProvider>
          <BarcodeScannerProvider>
            <SupportSessionProvider><SupportRestoreNotice><AppContent /><SupportInteractionHost /></SupportRestoreNotice></SupportSessionProvider>
          </BarcodeScannerProvider>
        </ShiftProvider>
      </ConfigGuard>
    </I18nProvider>
    </MotionConfig>
  );
}

export default App;
