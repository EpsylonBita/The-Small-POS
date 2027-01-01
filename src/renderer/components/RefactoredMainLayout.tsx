import { AnimatePresence } from 'framer-motion';
import React, { memo, useEffect, useLayoutEffect, useRef, lazy, Suspense, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { ReceiptText } from 'lucide-react';

import { BusinessCategoryDashboard } from './dashboards/BusinessCategoryDashboard';
import { NavigationProvider } from '../contexts/navigation-context';
import NavigationSidebar from './NavigationSidebar';
import { UtilityRailExpensesSlot } from './UtilityRail';
import { ThemeSwitcher } from './ThemeSwitcher';
import ContentContainer from './ui/ContentContainer';
import PageLoadMotion from './ui/PageLoadMotion';
import '../styles/page-surfaces.css';
import '../styles/compact-operations-pages.css';
import { useTheme } from '../contexts/theme-context';
import { useShift } from '../contexts/shift-context';
import { openedBySupport } from '../contexts/shift-actor';
import { CashierGateContext, useOperationalShift, useCashierOperationsLocked } from '../contexts/cashier-gate-context';
import { CashierOperationalBoundary, useCashierRecoveryActions } from './GlobalCashierGate';
import { useModules, useModuleAccess, getModuleAccessStatic } from '../contexts/module-context';
import { isViewAccessDenied } from '../utils/module-view-access';
import { DeferredModal } from './ui/DeferredModal';
import UpgradePromptModal from './modals/UpgradePromptModal';
import { ShiftManager, ShiftManagerRef } from './ShiftManager';
import { useEndOfDayStatus } from '../hooks/useEndOfDayStatus';
import { getBridge, offEvent, onEvent } from '../../lib';
import { clearSecureSession, getSecureSessionSync } from '../lib/secure-session-cache';
import {
  getRepairShiftActorSession,
  isRealStaffId,
  subscribeRepairShiftActorSession,
} from '../features/repairs/shift-actor';
import { useRepairShiftActor } from '../features/repairs/useRepairShiftActor';
import { RepairDraftOwner, draftOwner } from '../features/repairs/intake-drafts';
import { getOfflinePageBanner } from '../services/offline-page-capabilities';
import { useEfoodPartner } from '../hooks/useEfoodPartner';
import { efoodPartnerBridge } from '../services/efoodPartner';
import { ErrorBoundary } from './error/ErrorBoundary';
import { setPosLayoutView } from '../services/posLayoutView';
import {
  consumeAuthorizedPendingPostLoginIntent,
  savePendingPostLoginIntent,
  type RepairIntent,
} from '../features/repairs/navigation';

const loadExpenseModal = () => import('./modals/ExpenseModal');
const ExpenseModal = lazy(() => loadExpenseModal().then(m => ({ default: m.ExpenseModal })));
const loadZReportModal = () => import('./modals/ZReportModal');
const ZReportModal = lazy(loadZReportModal);

// Only load the selected page. Import verticals directly so opening tables does
// not also load the hotel, salon and retail screens from the shared barrel.
const MenuManagementPage = lazy(() => import('../pages/MenuManagementPage'));
const UsersPage = lazy(() => import('../pages/UsersPage'));
const ReportsPage = lazy(() => import('../pages/ReportsPage'));
const AnalyticsPage = lazy(() => import('../pages/AnalyticsPage'));
const OrdersPage = lazy(() => import('../pages/OrdersPage'));
const DeliveryZonesPage = lazy(() => import('../pages/DeliveryZonesPage'));
const CouponsPage = lazy(() => import('../pages/CouponsPage'));
const LoyaltyPage = lazy(() => import('../pages/LoyaltyPage'));
const GiftCardsPage = lazy(() => import('../pages/GiftCardsPage'));
const SuppliersPage = lazy(() => import('../pages/SuppliersPage'));
const InventoryPage = lazy(() => import('../pages/InventoryPage'));
const KitchenDisplayPage = lazy(() => import('../pages/KitchenDisplayPage'));
const CustomerDisplayPage = lazy(() => import('../pages/CustomerDisplayPage'));
const KioskManagementPage = lazy(() => import('../pages/KioskManagementPage'));
const IntegrationsPage = lazy(() => import('../pages/IntegrationsPage'));
const DriveThruView = lazy(() => import('../pages/verticals/fast-food/DriveThruView').then(m => ({ default: m.DriveThruView })));
const DeliveryView = lazy(() => import('../pages/verticals/fast-food/DeliveryView').then(m => ({ default: m.DeliveryView })));
const TablesView = lazy(() => import('../pages/verticals/restaurant/TablesView').then(m => ({ default: m.TablesView })));
const ReservationsView = lazy(() => import('../pages/verticals/restaurant/ReservationsView').then(m => ({ default: m.ReservationsView })));
const RoomsView = lazy(() => import('../pages/verticals/hotel/RoomsView').then(m => ({ default: m.RoomsView })));
const HousekeepingView = lazy(() => import('../pages/verticals/hotel/HousekeepingView').then(m => ({ default: m.HousekeepingView })));
const GuestBillingView = lazy(() => import('../pages/verticals/hotel/GuestBillingView').then(m => ({ default: m.GuestBillingView })));
const AppointmentsView = lazy(() => import('../pages/verticals/salon/AppointmentsView').then(m => ({ default: m.AppointmentsView })));
const StaffScheduleView = lazy(() => import('../pages/verticals/salon/StaffScheduleView').then(m => ({ default: m.StaffScheduleView })));
const ServiceCatalogView = lazy(() => import('../pages/verticals/salon/ServiceCatalogView').then(m => ({ default: m.ServiceCatalogView })));
const ProductCatalogView = lazy(() => import('../pages/verticals/retail/ProductCatalogView').then(m => ({ default: m.ProductCatalogView })));
const RepairsView = lazy(() => import('../features/repairs/RepairsView'));
const DriverPhonesView = lazy(() => import('../features/delivery-dispatch/DriverPhonesView'));
const EfoodPartnerView = lazy(() => import('./EfoodPartnerView').then(m => ({ default: m.EfoodPartnerView })));

// View components
// DashboardView now uses BusinessCategoryDashboard which automatically selects
// the appropriate layout (Food/Service/Product) based on business type
const DashboardView = () => {
  return <BusinessCategoryDashboard />;
};

// Menu view uses the MenuManagementPage component
const MenuView = () => {
  return <MenuManagementPage />;
};

const ReportsView = () => {
  return <ReportsPage />;
};

// Users view uses the UsersPage component
const CustomersView = () => {
  return <UsersPage />;
};

// Placeholder component for modules that don't have views yet
const ComingSoonView: React.FC<{ moduleName?: string }> = ({ moduleName = 'This feature' }) => {
  const { t } = useTranslation();
  return (
    <div className="flex flex-col items-center justify-center h-full p-8">
      <div className="text-6xl mb-4">🚧</div>
      <h2 className="text-2xl font-bold mb-2">{t('common.comingSoon', { defaultValue: 'Coming Soon' })}</h2>
      <p className="text-gray-500 text-center max-w-md">
        {t('common.featureNotReady', {
          feature: moduleName,
          defaultValue: `${moduleName} is not yet available. This feature will be added in a future update.`
        })}
      </p>
    </div>
  );
};

// View for modules that are enabled in admin but not implemented in this POS version
// This is shown when a module ID doesn't have a corresponding VIEW_COMPONENT
const ModuleNotAvailableView: React.FC<{ moduleId: string }> = ({ moduleId }) => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const isDark = resolvedTheme === 'dark';

  return (
    <div className="flex flex-col items-center justify-center h-full p-8">
      <div className="text-6xl mb-4">📦</div>
      <h2 className={`text-2xl font-bold mb-2 ${isDark ? 'text-white' : 'text-gray-900'}`}>
        {t('common.moduleNotAvailable', { defaultValue: 'Module Not Available' })}
      </h2>
      <p className={`text-center max-w-md mb-4 ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
        {t('common.moduleNotImplemented', {
          moduleId,
          defaultValue: `The "${moduleId}" module is enabled but not yet implemented in this POS version.`
        })}
      </p>
      <p className={`text-sm text-center max-w-md ${isDark ? 'text-gray-500' : 'text-gray-500'}`}>
        {t('common.updatePOSHint', {
          defaultValue: 'Please update your POS software to access this module, or contact support if you believe this is an error.'
        })}
      </p>
    </div>
  );
};

// Loading spinner for lazy-loaded views
const ViewLoadingSpinner: React.FC = () => {
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const isDark = resolvedTheme === 'dark';

  return (
    <div role="status" className="flex flex-col items-center justify-center h-full p-8">
      <div aria-hidden="true" className="animate-spin rounded-full h-12 w-12 border-b-2 border-amber-400 mb-4"></div>
      <p className={isDark ? 'text-gray-400' : 'text-gray-600'}>
        {t('common.messages.loadingView', { defaultValue: 'Loading view...' })}
      </p>
    </div>
  );
};

// Implemented views using page components
const OrdersView = () => <OrdersPage />;
const DeliveryZonesView = () => <DeliveryZonesPage />;
const AnalyticsView = () => <AnalyticsPage />;
const CouponsView = () => <CouponsPage />;
const LoyaltyView = () => <LoyaltyPage />;
const GiftCardsView = () => <GiftCardsPage />;
const SuppliersView = () => <SuppliersPage />;
const InventoryView = () => <InventoryPage />;
const KitchenDisplayView = () => <KitchenDisplayPage />;
const CustomerDisplayView = () => <CustomerDisplayPage />;
const KioskView = () => <KioskManagementPage />;
const IntegrationsView = () => <IntegrationsPage />;

// Placeholder views for modules not yet implemented
const CustomerWebView = () => <ComingSoonView moduleName="Web Ordering" />;
const CustomerAppView = () => <ComingSoonView moduleName="Mobile App" />;

interface RefactoredMainLayoutProps {
  className?: string;
  onLogout?: () => void;
  onOpenConnectionSettings?: (section?: 'recovery' | null) => void;
}

type RepairConnectivity = 'online' | 'offline' | 'unknown';

export const RefactoredMainLayout = memo<RefactoredMainLayoutProps>(({
  className = '',
  onLogout,
  onOpenConnectionSettings,
}) => {
  const bridge = getBridge();
  const { t } = useTranslation();
  const { resolvedTheme } = useTheme();
  const { enabledModules, lockedModules, isModuleEnabled, navigationModules = [], finishOnly = [] } = useModules();
  const accessibleViews = React.useMemo(() => [
    ...enabledModules,
    ...navigationModules.filter(entry => finishOnly.includes(entry.module.id)),
  ], [enabledModules, navigationModules, finishOnly]);
  const finishingRepairs = finishOnly.includes('repairs');
  const dispatchEnabled = isModuleEnabled('delivery_dispatch');
  const [currentView, setCurrentView] = React.useState<string>('dashboard');
  const [repairIntent, setRepairIntent] = React.useState<RepairIntent | null>(null);
  const [repairTarget, setRepairTarget] = React.useState<{ id: string; actor: string | null } | null>(null);
  const [showZReport, setShowZReport] = React.useState(false);
  const [browserOffline, setBrowserOffline] = React.useState(
    typeof navigator !== 'undefined' ? !navigator.onLine : false,
  );
  const [repairConnectivity, setRepairConnectivity] = React.useState<RepairConnectivity>('unknown');
  // An active network adapter does not imply a reachable POS server.
  useEffect(() => {
    if (!browserOffline && repairConnectivity === 'online') {
      void import('../services/HotelSettlementService').then(service => service.replayHotelCharges()).catch(() => undefined);
    }
  }, [browserOffline, repairConnectivity]);
  const isOffline = browserOffline || repairConnectivity === 'offline';
  const { staff, activeShift, isShiftActive } = useShift();
  const offlineScope = isOffline && staff?.branchId
    ? JSON.stringify([staff.organizationId, staff.branchId, staff.terminalId])
    : null;
  const [bundle, setBundle] = useState<{ scope: string; status: {
    hasRequiredCoreData?: boolean;
    missingAdvisoryDatasets?: string[];
    missingRequiredDatasets?: string[];
  } } | null>(null);
  const offlineBundleStatus = bundle && bundle.scope === offlineScope ? bundle.status : null;
  const cashierLocked = useCashierOperationsLocked();
  const rootGate = React.useContext(CashierGateContext);
  const isOperationalShiftActive = useOperationalShift(isShiftActive);
  // #141: the till signs in as a pseudo user, so the repair actor is the staff member on shift. Native publishes
  // them (active shift on this till + the hosted session of their check-in); the repair readers then use it.
  const repairShiftActor = React.useSyncExternalStore(
    subscribeRepairShiftActorSession,
    getRepairShiftActorSession,
    getRepairShiftActorSession,
  );
  const shiftStaffId = isShiftActive && isRealStaffId(activeShift?.staff_id) ? activeShift!.staff_id : null;
  // Native alone decides whether the till's own sign-in names a person (then nothing is published): the shift
  // context's `staff` is the person on shift, not the till login.
  const markedShift = openedBySupport(activeShift) ? activeShift : null;
  useRepairShiftActor(bridge, finishingRepairs || isModuleEnabled('repairs') ? shiftStaffId : null, markedShift ? staff?.signedInAt ?? staff?.staffId : undefined,
    finishingRepairs);
  // The PIN renewal only needs the shift's scope and whose PIN to ask for.
  const repairBranchId = staff?.branchId ?? markedShift?.branch_id ?? null;
  const repairTerminalId = staff?.terminalId ?? markedShift?.terminal_id ?? null;
  const secureRepairSessionId = repairShiftActor?.sessionId ?? getSecureSessionSync()?.sessionId ?? null;
  const repairActorStaffId = repairShiftActor?.staffId ?? staff?.staffId;
  const repairActorKey = isShiftActive
    && secureRepairSessionId
    && repairActorStaffId
    && repairBranchId
    && repairTerminalId
    && activeShift?.id
    ? [secureRepairSessionId, repairActorStaffId, repairBranchId, repairTerminalId, activeShift.id].join(':')
    : null;
  const { endOfDayStatus, isPendingLocalSubmit, isZIssuedAwaitingFinalization } = useEndOfDayStatus(staff?.branchId || null);

  const [showExpenses, setShowExpenses] = React.useState(false);

  // Route guard state for upgrade modal. requiredPlan is unknown for modules
  // the sync payload omits entirely (not acquired, not just plan-locked);
  // UpgradePromptModal falls back to its default plan copy in that case.
  const [showUpgradePrompt, setShowUpgradePrompt] = useState(false);
  const [blockedModule, setBlockedModule] = useState<{ moduleId: string; requiredPlan?: string } | null>(null);
  const [customerSearchTerm, setCustomerSearchTerm] = useState('');

  const shiftManagerRef = useRef<ShiftManagerRef>(null);
  const pendingReportDate = isPendingLocalSubmit
    ? endOfDayStatus.pendingReportDate || undefined
    : undefined;
  const defaultZReportDate = pendingReportDate || endOfDayStatus.activeReportDate || undefined;

  // Use useModuleAccess hook for checking current view access
  // This provides centralized access checking for the current view
  const currentViewAccess = useModuleAccess(currentView as any);
  // Dispatch is a private beta. Use the lost-module redirect without opening a purchase page.
  const leaveDispatch = React.useCallback(() => {
    setCurrentView('dashboard');
  }, []);

  // The page on screen, for App-level listeners outside this layout (the
  // incoming-order alert, IncomingOrderAlertManager). Set before paint;
  // cleared when the layout unmounts (/new-order renders without it).
  useLayoutEffect(() => {
    setPosLayoutView(currentView);
  }, [currentView]);
  useLayoutEffect(() => () => setPosLayoutView(null), []);

  useEffect(() => {
    if (currentView !== 'settings') {
      return;
    }

    setCurrentView('dashboard');
    onOpenConnectionSettings?.(null);
  }, [currentView, onOpenConnectionSettings]);

  // Route guard useEffect: Redirect to dashboard if currentView is a module
  // view the org has not acquired. This catches cases where currentView is
  // set externally (persisted state, deep-links, programmatic changes).
  // Fails closed (THE-315): a module ABSENT from the sync payload is just as
  // inaccessible as one reported locked-with-plan — the old isLocked check
  // let absent modules through because the API sync path clears lockedModules.
  useEffect(() => {
    if (currentView === 'dashboard') {
      return;
    }
    if (currentView === 'delivery_dispatch') {
      if (!dispatchEnabled) leaveDispatch();
      return;
    }
    if (!isViewAccessDenied(accessibleViews, currentView)) {
      return;
    }
    console.warn('🔒 Route guard useEffect: Redirecting from inaccessible module view:', currentView);
    setCurrentView('dashboard');
    setBlockedModule({ moduleId: currentView, requiredPlan: currentViewAccess.requiredPlan });
    setShowUpgradePrompt(true);
  }, [currentView, currentViewAccess.requiredPlan, dispatchEnabled, accessibleViews, enabledModules, leaveDispatch]);

  // efood Partner (Live Orders) hosted in the POS: load it parked as soon as
  // the register starts, so efood sees its equipment connected all day, not
  // only while someone has the module open.
  const efoodPartner = useEfoodPartner();
  useEffect(() => {
    if (!efoodPartner.available) return;
    void efoodPartnerBridge.ensure({ muted: efoodPartner.settings.muted });
  }, [efoodPartner.available, efoodPartner.settings.muted]);

  // Initialize orders on mount - temporarily disabled
  // useEffect(() => {
  //   initializeOrders();
  // }, [initializeOrders]);

  // Handle navigation
  // Route guard: Prevent access to locked modules
  // Users can see locked modules in navigation but cannot access them
  // Attempting to access shows upgrade prompt and redirects to dashboard
  const handleViewChange = (view: string, nextRepairIntent?: RepairIntent, repairId?: string) => {
    if (view === 'delivery_dispatch' && !dispatchEnabled) return;
    console.log('🔄 View change requested:', view);

    if (view === 'settings') {
      onOpenConnectionSettings?.(null);
      return;
    }

    // Fail-closed module check (THE-315): deny any module-backed view whose
    // module is not in the enabled list — locked-with-plan AND absent-from-
    // payload alike. requiredPlan (when known) still drives the modal copy.
    if (view !== 'delivery_dispatch' && isViewAccessDenied(accessibleViews, view)) {
      const access = getModuleAccessStatic(enabledModules, lockedModules, view);
      console.warn('🔒 Access denied to module view:', view);
      setBlockedModule({ moduleId: view, requiredPlan: access.requiredPlan });
      setShowUpgradePrompt(true);
      return; // Don't change view
    }

    if ((!isOperationalShiftActive || cashierLocked) && view !== 'dashboard') {
      savePendingPostLoginIntent(window.sessionStorage, {
        view,
        repairIntent: view === 'repairs' && !finishingRepairs ? nextRepairIntent : undefined,
      });
      shiftManagerRef.current?.openCheckin();
      return;
    }

    setRepairTarget(view === 'repairs' && repairId ? { id: repairId, actor: repairActorKey } : null);
    setRepairIntent(view === 'repairs' && !finishingRepairs ? nextRepairIntent ?? null : null);
    setCurrentView(view);
    console.log('✅ View state updated to:', view);
  };

  useEffect(() => {
    const handleNavigateView = (event: Event) => {
      const detail = (event as CustomEvent<{
        view?: string;
        customerSearch?: string;
        repairIntent?: RepairIntent;
        repairId?: string;
      }>).detail;
      const requestedView = detail?.view?.trim();
      if (!requestedView) {
        return;
      }
      if (
        (requestedView === 'users' || requestedView === 'customers') &&
        typeof detail.customerSearch === 'string'
      ) {
        setCustomerSearchTerm(detail.customerSearch);
      }
      const nextRepairIntent = requestedView === 'repairs'
        && (detail.repairIntent === 'new_repair' || detail.repairIntent === 'quick_service')
        ? detail.repairIntent
        : undefined;
      handleViewChange(requestedView, nextRepairIntent,
        typeof detail.repairId === 'string' && !nextRepairIntent ? detail.repairId : undefined);
    };

    window.addEventListener('pos:navigate-view', handleNavigateView as EventListener);
    return () => {
      window.removeEventListener('pos:navigate-view', handleNavigateView as EventListener);
    };
  }, [dispatchEnabled, accessibleViews, enabledModules, lockedModules, isOperationalShiftActive, cashierLocked, onOpenConnectionSettings, repairActorKey, finishingRepairs]);

  useEffect(() => {
    if (!isOperationalShiftActive || cashierLocked) {
      return;
    }

    const pendingIntent = consumeAuthorizedPendingPostLoginIntent(
      window.sessionStorage,
      accessibleViews,
    );
    const pendingView = pendingIntent?.view;
    if (!pendingView || (pendingView === currentView && !pendingIntent?.repairIntent)) {
      return;
    }
    if (pendingView === 'delivery_dispatch' && !dispatchEnabled) return;

    if (pendingView === 'settings') {
      onOpenConnectionSettings?.(null);
      if (currentView !== 'dashboard') {
        setCurrentView('dashboard');
      }
      return;
    }

    setRepairTarget(null);
    setRepairIntent(pendingView === 'repairs' && !finishingRepairs ? pendingIntent?.repairIntent ?? null : null);
    setCurrentView(pendingView);
  }, [currentView, dispatchEnabled, accessibleViews, enabledModules, isOperationalShiftActive, cashierLocked, onOpenConnectionSettings, finishingRepairs]);

  useEffect(() => {
    if (finishingRepairs) {
      setRepairIntent(null);
      setRepairTarget(null);
    }
  }, [finishingRepairs]);

  useEffect(() => {
    const handleNetworkState = () => {
      setBrowserOffline(!navigator.onLine);
    };

    window.addEventListener('online', handleNetworkState);
    window.addEventListener('offline', handleNetworkState);
    return () => {
      window.removeEventListener('online', handleNetworkState);
      window.removeEventListener('offline', handleNetworkState);
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    let receivedEvent = false;
    const applyNativeNetworkStatus = (payload: unknown) => {
      if (cancelled || !payload || typeof payload !== 'object') return;
      const isOnline = (payload as { isOnline?: unknown }).isOnline;
      if (typeof isOnline !== 'boolean') return;
      receivedEvent = true;
      setRepairConnectivity(isOnline ? 'online' : 'offline');
    };

    onEvent<unknown>('network:status', applyNativeNetworkStatus);
    void bridge.sync.getNetworkStatus()
      .then((status) => {
        if (!receivedEvent) applyNativeNetworkStatus(status);
      })
      .catch(() => {
        if (!cancelled && !receivedEvent) setRepairConnectivity('unknown');
      });
    return () => {
      cancelled = true;
      offEvent<unknown>('network:status', applyNativeNetworkStatus);
    };
  }, [bridge]);

  useEffect(() => {
    if (!offlineScope || !staff?.branchId) {
      setBundle(null);
      return;
    }

    let cancelled = false;
    bridge.branchData
      .getBundleStatus({ branch_id: staff.branchId })
      .then((result) => {
        if (cancelled || !result?.success) {
          return;
        }
        setBundle(result.data ? { scope: offlineScope, status: result.data } : null);
      })
      .catch((error) => {
        if (!cancelled) {
          console.warn('[RefactoredMainLayout] Failed to load offline bundle status:', error);
        }
      });

    return () => {
      cancelled = true;
    };
  }, [bridge.branchData, staff?.branchId, offlineScope]);

  // Handle logout
  const handleLogout = () => {
    if (onLogout) {
      onLogout();
    } else {
      // Wave 1 C6: clear the keyring-backed session before reloading.
      // Fire-and-forget is safe here — the reload re-hydrates from the
      // (now-empty) keyring and routes to the login screen regardless.
      void clearSecureSession();
      window.location.reload();
    }
  };

  // Handle end shift
  const handleEndShift = () => {
    shiftManagerRef.current?.openCheckout();
  };

  // Handle start shift (check-in)
  const handleStartShift = () => {
    shiftManagerRef.current?.openCheckin();
  };

  // Founder rule R6 (13/10/2026): the sidebar Z always opens a Z modal. While
  // the cashier day is locked this layout's modal is fenced and hidden, so the
  // gate's recovery Z modal opens instead; its readiness names the blockers.
  const cashierRecovery = useCashierRecoveryActions();
  const handleOpenZReport = () => {
    if (cashierLocked && cashierRecovery) {
      cashierRecovery.completeZ();
      return;
    }
    setShowZReport(true);
  };

  // View component mapping - maps module IDs to their view components
  // Optional pages and vertical views load within the content Suspense boundary.
  const VIEW_COMPONENTS: Record<string, React.ComponentType> = {
    // Core modules (not lazy-loaded as they're frequently used)
    dashboard: DashboardView,
    orders: OrdersView,
    menu: MenuView,
    users: CustomersView,
    customers: CustomersView, // alias for users/staff management
    // Restaurant vertical (lazy-loaded)
    tables: TablesView,
    reservations: ReservationsView,

    // Hotel vertical (lazy-loaded)
    rooms: RoomsView,
    housekeeping: HousekeepingView,
    guest_billing: GuestBillingView,

    // Salon vertical (lazy-loaded)
    appointments: AppointmentsView,
    staff_schedule: StaffScheduleView,
    services: ServiceCatalogView,
    service_catalog: ServiceCatalogView,

    // Fast-food vertical (lazy-loaded)
    drive_through: DriveThruView,
    delivery: DeliveryView,
    kiosk: KioskView, // Kiosk management for staff
    delivery_zones: DeliveryZonesView,

    // Retail vertical (lazy-loaded)
    product_catalog: ProductCatalogView,

    // Analytics & reporting
    analytics: AnalyticsView,
    reports: ReportsView,

    // Marketing & Loyalty
    coupons: CouponsView,
    loyalty: LoyaltyView,
    gift_cards: GiftCardsView,

    // Operations & Back-office
    suppliers: SuppliersView,
    inventory: InventoryView,
    kitchen_display: KitchenDisplayView,
    customer_display: CustomerDisplayView,

    // efood Partner (Live Orders) hosted in the POS
    efood_partner: EfoodPartnerView,

    // Customer-facing modules
    customer_web: CustomerWebView,
    customer_app: CustomerAppView,

    // Integrations
    plugin_integrations: IntegrationsView,
    integrations: IntegrationsView, // alias

  };

  // Render current view based on navigation selection
  // Keep the sidebar mounted while a selected page loads.
  // Route-level guard is handled by the useEffect above - no state updates here
  const renderCurrentView = () => {
    console.log('🎯 Rendering view for currentView:', currentView);

    // Note: Route guard logic has been moved to useEffect to avoid state updates during render.
    // The useEffect observes currentView and currentViewAccess to handle locked module redirects.
    // This function now only handles view component selection and Suspense wrapping.
    if (currentView === 'settings') {
      return <DashboardView />;
    }
    if (currentView === 'users' || currentView === 'customers') {
      return (
        <Suspense fallback={<ViewLoadingSpinner />}>
          <UsersPage initialSearchTerm={customerSearchTerm} />
        </Suspense>
      );
    }
    if (currentView === 'repairs') {
      const intakeOverlay = !finishingRepairs && !!repairIntent && !!repairActorKey;
      return (
        <Suspense fallback={<ViewLoadingSpinner />}>
          {intakeOverlay && <DashboardView />}
          <RepairsView
            finishOnly={finishingRepairs}
            initialIntent={finishingRepairs ? null : repairIntent}
            intakeOverlay={intakeOverlay}
            onIntakeCreated={(id) => handleViewChange('repairs', undefined, id)}
            initialRepairId={!finishingRepairs && repairTarget?.actor === repairActorKey ? repairTarget?.id : undefined}
            onReturnToDashboard={() => handleViewChange('dashboard')}
            onIntentConsumed={() => setRepairIntent(null)}
            connectivity={repairConnectivity}
            hasActiveShift={isShiftActive}
            actorKey={repairActorKey}
            currentStaffId={repairShiftActor?.staffId ?? staff?.databaseStaffId ?? null}
            shiftStaffId={shiftStaffId}
            shiftStaffName={activeShift?.staff_name ?? null}
            shiftOpenedBySupport={Boolean(markedShift)}
            organizationId={staff?.organizationId ?? (markedShift ? repairShiftActor?.organizationId : null) ?? null}
            branchId={repairBranchId}
          />
        </Suspense>
      );
    }

    if (currentView === 'delivery_dispatch') {
      if (!dispatchEnabled) return null;
      return (
        <Suspense fallback={<p role="status" className="m-6">{t('common.loading')}</p>}>
          <DriverPhonesView
            key={JSON.stringify([staff?.organizationId, staff?.branchId, staff?.terminalId, staff?.databaseStaffId])}
            actorStaffId={staff?.databaseStaffId ?? null}
            onModuleLost={leaveDispatch}
          />
        </Suspense>
      );
    }

    const ViewComponent = VIEW_COMPONENTS[currentView];

    // If the view component doesn't exist for this module ID, show ModuleNotAvailableView
    // This handles cases where a module is enabled in admin but not yet implemented in this POS version
    if (!ViewComponent) {
      console.warn(`[Navigation] Unknown module "${currentView}" - showing ModuleNotAvailableView`);
      return (
        <Suspense fallback={<ViewLoadingSpinner />}>
          <ModuleNotAvailableView moduleId={currentView} />
        </Suspense>
      );
    }

    return (
      <Suspense fallback={<ViewLoadingSpinner />}>
        <ViewComponent />
      </Suspense>
    );
  };

  const presentationView = currentView === 'repairs' && !finishingRepairs && repairIntent && repairActorKey ? 'dashboard' : currentView;
  const intakeOwner = draftOwner(staff?.organizationId ?? (markedShift ? repairShiftActor?.organizationId : null), repairBranchId, repairActorKey);
  const missingAdvisoryDatasets = Array.isArray(offlineBundleStatus?.missingAdvisoryDatasets)
    ? (offlineBundleStatus.missingAdvisoryDatasets as string[])
    : [];
  const pageOfflineBanner = getOfflinePageBanner(currentView, isOffline);
  const advisorySummary = missingAdvisoryDatasets.length > 0
    ? missingAdvisoryDatasets.map((dataset) => dataset.replace(/_/g, ' ')).join(', ')
    : '';
  const locksPageScroll = currentView === 'orders' || currentView === 'tables' || currentView === 'repairs';

  return (
    <NavigationProvider currentView={currentView} onViewChange={handleViewChange}>
      <div
        data-theme={resolvedTheme}
        className={`pos-workspace relative flex h-full min-h-0 overflow-hidden safe-area-all ${className}`}
      >
        {/* Navigation Sidebar */}
        <div data-cashier-navigation="true" className="contents">
        <NavigationSidebar
          currentView={currentView}
          onViewChange={handleViewChange}
          onLogout={handleLogout}
          onEndShift={handleEndShift}
          onStartShift={() => shiftManagerRef.current?.openCheckin('clock')}
          onOpenZReport={handleOpenZReport}
          isZReportOpen={showZReport}
          hasPendingLocalSubmit={isPendingLocalSubmit}
          onOpenSettings={() => {
            onOpenConnectionSettings?.(null);
          }}
        />

        </div>

        {/* Main Content Area with Container */}
        {/* The panel reserves room for the two floating rails. */}
        <div className="flex-1 flex flex-col overflow-hidden min-h-0">
          <ContentContainer
            className="flex-1 min-h-0 overflow-hidden relative"
            contentClassName={locksPageScroll ? 'overflow-hidden' : undefined}
          >
            <CashierOperationalBoundary>
            {isOffline && offlineBundleStatus && (
              <div
                className={`mx-3 mt-3 rounded-xl border px-4 py-3 text-sm ${
                  offlineBundleStatus.hasRequiredCoreData !== false
                    ? 'border-(--pos-s-warn) bg-(--pos-s-warn-bg) text-(--pos-s-fg)'
                    : 'border-(--pos-s-bad) bg-(--pos-s-bad-bg) text-(--pos-s-fg)'
                }`}
              >
                {offlineBundleStatus.hasRequiredCoreData !== false ? (
                  <span>
                    Offline mode is using the last locally cached branch data. Reconnect to refresh
                    staff PIN cache, schedules, tables, delivery rules, coupons, and offers.
                    {pageOfflineBanner ? ` ${pageOfflineBanner}` : ''}
                    {advisorySummary ? ` Advisory caches still missing: ${advisorySummary}.` : ''}
                  </span>
                ) : (
                  <span>
                    Offline mode is missing required branch data for this terminal. Connect once to
                    download the local branch bundle and staff login cache before continuing.
                    Missing datasets:{' '}
                    {(offlineBundleStatus.missingRequiredDatasets ?? []).join(', ')}
                  </span>
                )}
              </div>
            )}
            {currentView === 'delivery_dispatch' ? (
              <ErrorBoundary>{renderCurrentView()}</ErrorBoundary>
            ) : <AnimatePresence mode="wait">
              <PageLoadMotion
                key={presentationView}
                animationKey={presentationView}
                className={locksPageScroll
                  ? 'h-full min-h-0'
                  : 'h-full min-h-[400px] sm:min-h-[500px] md:min-h-[600px]'}
                data-pos-page={['dashboard', 'settings', 'customer_display', 'kitchen_display', 'efood_partner'].includes(currentView)
                  ? undefined
                  : currentView}
              >
                {/* A page that crashes stays inside its own boundary, so the
                    sidebar and the rest of the register keep working. */}
                <ErrorBoundary>
                  <RepairDraftOwner.Provider value={intakeOwner}>{renderCurrentView()}</RepairDraftOwner.Provider>
                </ErrorBoundary>
              </PageLoadMotion>
            </AnimatePresence>}

          {/* Shift required overlay when no active shift */}
          {rootGate === null && !isOperationalShiftActive && !cashierLocked && isPendingLocalSubmit && (
            <div className="absolute inset-0 z-40 flex items-center justify-center p-4">
              <div
                role="alert"
                aria-live="assertive"
                className={`max-w-lg w-full rounded-2xl border ${resolvedTheme === 'dark' ? 'bg-gray-800/95 border-(--pos-s-border) text-white' : 'bg-white/95 border-(--pos-s-border) text-gray-900'} shadow-2xl`}
              >
                <div className="p-6">
                  <div className="flex items-start gap-3">
                    <div className="h-8 w-8 rounded-full bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-300 flex items-center justify-center font-bold">Z</div>
                    <div className="flex-1">
                      <h3 className="text-lg font-semibold">
                        {/* An issued Z is already frozen: checking in starts the next day,
                            it does not continue the closed one (13/10/2026). */}
                        {isZIssuedAwaitingFinalization
                          ? t('shift.messages.issuedZReportTitle', { date: pendingReportDate || '' })
                          : t('shift.messages.pendingZReportTitle')}
                      </h3>
                      <p className="mt-1 text-sm opacity-80">
                        {t(
                          isZIssuedAwaitingFinalization
                            ? 'shift.messages.issuedZReportDetails'
                            : 'shift.messages.pendingZReportDetails',
                          { date: pendingReportDate || '' },
                        )}
                      </p>
                    </div>
                  </div>
                  <div className="mt-4 flex flex-col gap-2 sm:flex-row sm:justify-end">
                    <button
                      type="button"
                      onClick={() => setShowZReport(true)}
                      className="px-4 py-2 rounded-lg bg-amber-500 text-black transition-transform active:scale-[0.98] active:bg-amber-400 font-semibold"
                    >
                      {t('shift.actions.completeZReport')}
                    </button>
                    <button
                      type="button"
                      onClick={handleStartShift}
                      className={`px-4 py-2 rounded-lg transition-transform active:scale-[0.98] ${resolvedTheme === 'dark' ? 'bg-gray-700 text-white active:bg-gray-600' : 'bg-gray-100 text-gray-900 active:bg-gray-200'}`}
                    >
                      {t('navigation.checkIn')}
                    </button>
                  </div>
                </div>
              </div>
            </div>
          )}

          {rootGate === null && !isOperationalShiftActive && !cashierLocked && !isPendingLocalSubmit && (
            <div className="absolute inset-0 z-40 flex items-center justify-center p-4" onClick={handleStartShift}>
              <div
                role="alert"
                aria-live="assertive"
                onClick={(e) => e.stopPropagation()}
                className={`max-w-md w-full rounded-2xl border ${resolvedTheme === 'dark' ? 'bg-gray-800/95 border-(--pos-s-border) text-white' : 'bg-white/95 border-(--pos-s-border) text-gray-900'} shadow-2xl`}
              >
                <div className="p-6">
                  <div className="flex items-start gap-3">
                    <div className="h-8 w-8 rounded-full bg-(--pos-s-surface-2) text-red-800 dark:text-red-300 flex items-center justify-center font-bold">!</div>
                    <div className="flex-1">
                      <h3 className="text-lg font-semibold">{t('shift.noActiveShift')}</h3>
                      <p className="mt-1 text-sm opacity-80">{t('shift.messages.shiftRequired')}</p>
                    </div>
                  </div>
                  <div className="mt-4 flex justify-end">
                    <button
                      type="button"
                      onClick={handleStartShift}
                      className="px-4 py-2 rounded-lg bg-red-600 text-white transition-transform active:scale-[0.98] active:bg-red-700"
                    >
                      {t('navigation.checkIn')}
                    </button>
                  </div>
                </div>
              </div>
            </div>
          )}

            </CashierOperationalBoundary>
        </ContentContainer>
      </div>

      {/* Expenses: its fixed place in the right utility rail, between health and theme (founder 31/10). */}
      <UtilityRailExpensesSlot>
        <button
          type="button"
          data-utility-rail-expenses
          onClick={() => setShowExpenses(true)}
          className={`flex h-12 w-12 items-center justify-center rounded-xl transition-transform focus:outline-hidden active:scale-95 ${resolvedTheme === 'dark' ? 'text-zinc-400' : 'text-black'}`}
          aria-label={t('expense.buttonLabel')}
        >
          <ReceiptText className="h-5 w-5" aria-hidden="true" />
        </button>
      </UtilityRailExpensesSlot>

      {/* Expenses Modal */}
      <DeferredModal isOpen={showExpenses} onClose={() => setShowExpenses(false)} preload={loadExpenseModal}>
        <ExpenseModal isOpen={showExpenses} onClose={() => setShowExpenses(false)} />
      </DeferredModal>
      {/* Z Report Modal */}
      <DeferredModal isOpen={showZReport} onClose={() => setShowZReport(false)} preload={loadZReportModal}>
        <ZReportModal
          isOpen={showZReport}
          onClose={() => setShowZReport(false)}
          branchId={staff?.branchId || ''}
          date={defaultZReportDate}
          lockDate={!!pendingReportDate}
        />
      </DeferredModal>

      {/* Shift Manager - Auto-prompts check-in and handles checkout */}
      <ShiftManager ref={shiftManagerRef} suppressAutoCheckin={isPendingLocalSubmit || rootGate === true || isOperationalShiftActive} />

      {/* Upgrade Prompt Modal - Route guard for locked modules */}
      <UpgradePromptModal
        isOpen={showUpgradePrompt}
        onClose={() => setShowUpgradePrompt(false)}
        moduleId={blockedModule?.moduleId}
        requiredPlan={blockedModule?.requiredPlan}
      />

        {/* Order Flow - Temporarily disabled to fix navigation */}
        {/* <OrderFlow /> */}
      </div>
    </NavigationProvider>
  );
});

RefactoredMainLayout.displayName = 'RefactoredMainLayout';

export default RefactoredMainLayout;
