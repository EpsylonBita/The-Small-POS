import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import type { ReactNode } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { RefactoredMainLayout } from '../../../components/RefactoredMainLayout';

const fixtures = vi.hoisted(() => {
  const delivery = { module: { id: 'delivery' } };
  const dispatch = { module: { id: 'delivery_dispatch' } };
  return {
    modules: { enabled: false, hydrating: false },
    unloaded: [],
    deliveryOnly: [delivery],
    enabledModules: [delivery, dispatch],
    lockedModules: [],
    get: vi.fn(),
    bridge: {
      sync: { getNetworkStatus: async () => ({ isOnline: true }) },
      branchData: { getBundleStatus: async () => ({ success: false }) },
    },
  };
});
vi.mock('react-i18next', async (importOriginal) => ({
  ...await importOriginal<typeof import('react-i18next')>(),
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock('framer-motion', async (importOriginal) => ({
  ...await importOriginal<typeof import('framer-motion')>(),
  AnimatePresence: ({ children }: { children: ReactNode }) => <>{children}</>,
}));
vi.mock('../../../components/dashboards/BusinessCategoryDashboard', () => ({
  BusinessCategoryDashboard: () => <p>Dashboard</p>,
}));
vi.mock('../../../components/NavigationSidebar', () => ({
  default: ({ onViewChange }: { onViewChange: (view: string) => void }) => (
    <button type="button" onClick={() => onViewChange('delivery')}>Delivery</button>
  ),
}));
vi.mock('../../../pages/DeliveryPage', () => ({ default: () => <p>Delivery workspace</p> }));
// Navigation only: the acceptance rows pull in the order store, which makes the lazy screen slower than findBy's wait.
vi.mock('../useAcceptanceOrders', () => ({ useAcceptanceOrders: () => [] }));
vi.mock('../../../components/UtilityRail', () => ({ UtilityRailExpensesSlot: () => null }));
vi.mock('../../../components/ThemeSwitcher', () => ({ ThemeSwitcher: () => null }));
vi.mock('../../../components/ui/PageLoadMotion', () => ({ default: ({ children }: { children: ReactNode }) => <>{children}</> }));
vi.mock('../../../components/ui/ContentContainer', () => ({ default: ({ children }: { children: ReactNode }) => <main>{children}</main> }));
vi.mock('../../../components/GlobalCashierGate', () => ({
  CashierOperationalBoundary: ({ children }: { children: ReactNode }) => <>{children}</>,
  useCashierRecoveryActions: () => null,
}));
vi.mock('../../../components/ShiftManager', () => ({ ShiftManager: () => null }));
vi.mock('../../../components/modals/UpgradePromptModal', () => ({ default: () => null }));
vi.mock('../../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }));
vi.mock('../../../contexts/shift-context', () => ({
  useShift: () => ({ staff: { databaseStaffId: 'checked-in-staff' }, isShiftActive: true }),
}));
vi.mock('../../../contexts/module-context', () => ({
  useModules: () => ({
    enabledModules: fixtures.modules.enabled ? fixtures.enabledModules
      : fixtures.modules.hydrating ? fixtures.unloaded : fixtures.deliveryOnly,
    lockedModules: fixtures.lockedModules,
    isModuleEnabled: (id: string) => id === 'delivery' || (id === 'delivery_dispatch' && fixtures.modules.enabled),
  }),
  useModuleAccess: () => ({ isLocked: false }),
  getModuleAccessStatic: () => ({ isLocked: false }),
}));
vi.mock('../../../hooks/useEndOfDayStatus', () => ({ useEndOfDayStatus: () => ({ endOfDayStatus: {} }) }));
vi.mock('../../../hooks/useEfoodPartner', () => ({
  useEfoodPartner: () => ({ available: false, settings: { muted: true } }),
}));
vi.mock('../../../services/efoodPartner', () => ({ efoodPartnerBridge: {} }));
vi.mock('../../../../lib', () => ({ getBridge: () => fixtures.bridge, onEvent: vi.fn(), offEvent: vi.fn() }));
vi.mock('../../../utils/api-helpers', () => ({
  posApiGet: fixtures.get,
  posApiPost: vi.fn(),
  posApiPut: vi.fn(),
  isModuleRequiredApiError: (value: string) => value.includes('MODULE_REQUIRED'),
}));

async function requestRoute(view: string) {
  await act(async () => { window.dispatchEvent(new CustomEvent('pos:navigate-view', { detail: { view } })); });
}

beforeEach(() => {
  fixtures.get.mockResolvedValue({ success: true, data: { settings: { is_enabled: false, mode: 'manual' }, thresholds: {}, devices: [] } });
});
afterEach(() => {
  cleanup();
  fixtures.modules.enabled = false;
  fixtures.modules.hydrating = false;
  sessionStorage.clear();
});

describe('Driver phones access from Delivery', () => {
  it('has no entry, direct route, or dispatch request with the module absent', async () => {
    fixtures.modules.hydrating = true;
    const { rerender } = render(<RefactoredMainLayout />);
    await requestRoute('delivery_dispatch');
    expect(screen.getByText('Dashboard')).toBeInTheDocument();
    expect(fixtures.get).not.toHaveBeenCalled();
    fixtures.modules.hydrating = false;
    rerender(<RefactoredMainLayout className="modules-hydrated" />);
    fireEvent.click(screen.getByRole('button', { name: 'Delivery' }));
    expect(await screen.findByText('Delivery workspace')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'deliveryDispatch.title' })).toBeNull();
    await requestRoute('delivery_dispatch');
    expect(screen.getByText('Delivery workspace')).toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: 'deliveryDispatch.title' })).toBeNull();
    expect(fixtures.get).not.toHaveBeenCalled();
  });

  it('opens via the raised Delivery entry and leaves when the local mark is removed', async () => {
    fixtures.modules.enabled = true;
    const { rerender } = render(<RefactoredMainLayout />);
    fireEvent.click(screen.getByRole('button', { name: 'Delivery' }));
    const entry = await screen.findByRole('button', { name: 'deliveryDispatch.title' });
    expect(fixtures.get).not.toHaveBeenCalled();
    fireEvent.click(entry);
    expect(await screen.findByRole('heading', { name: 'deliveryDispatch.title' })).toBeInTheDocument();
    await waitFor(() => expect(fixtures.get).toHaveBeenCalledWith('/api/pos/delivery-dispatch/settings'));
    fixtures.modules.enabled = false;
    rerender(<RefactoredMainLayout className="modules-refreshed" />);
    expect(screen.queryByRole('heading', { name: 'deliveryDispatch.title' })).toBeNull();
    expect(screen.getByText('Dashboard')).toBeInTheDocument();
  });
});
