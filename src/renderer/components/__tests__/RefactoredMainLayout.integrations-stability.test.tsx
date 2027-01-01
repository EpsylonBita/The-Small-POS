import React from 'react'
import { CashierGateContext } from '../../contexts/cashier-gate-context'
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({
  checkIn: vi.fn(),
  repairActor: vi.fn(),
  finishing: [] as string[],
  integrationMounts: 0,
  integrationUnmounts: 0,
  loadedPages: [] as string[],
  branch: '',
  getNetworkStatus: vi.fn(),
  getBundleStatus: vi.fn(),
  network: undefined as ((status: { isOnline: boolean }) => void) | undefined,
}))

vi.mock('../../hooks/useEfoodPartner', () => ({ useEfoodPartner: () => ({ available: false, settings: { muted: false } }) }))

vi.mock('framer-motion', () => ({
  AnimatePresence: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}))

vi.mock('../dashboards/BusinessCategoryDashboard', () => ({
  BusinessCategoryDashboard: () => <div>Dashboard</div>,
}))

vi.mock('../../contexts/navigation-context', () => ({
  NavigationProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}))

vi.mock('../NavigationSidebar', () => ({
  default: ({ onViewChange, onOpenSettings }: { onViewChange: (view: string) => void; onOpenSettings: () => void }) => (
    <>
      <button type="button" onClick={onOpenSettings}>Settings</button>
      <button type="button" onClick={() => onViewChange('plugin_integrations')}>Plugins</button>
      <button type="button" onClick={() => onViewChange('customers')}>Customers</button>
      <button type="button" onClick={() => onViewChange('tables')}>Tables</button>
    </>
  ),
}))

vi.mock('../ThemeSwitcher', () => ({
  ThemeSwitcher: () => null,
}))

vi.mock('../ui/ContentContainer', () => ({
  default: ({ children }: { children: React.ReactNode }) => <main>{children}</main>,
}))

vi.mock('../ui/PageLoadMotion', () => ({
  default: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}))

vi.mock('../../contexts/theme-context', () => ({
  useTheme: () => ({ resolvedTheme: 'light' }),
}))

vi.mock('../../contexts/i18n-context', () => ({
  useI18n: () => ({ t: (key: string) => key }),
}))

vi.mock('../../features/repairs/RepairsView', () => ({
  default: ({ initialIntent, finishOnly, intakeOverlay }: { initialIntent?: string; finishOnly?: boolean; intakeOverlay?: boolean }) =>
    <div>{initialIntent || intakeOverlay ? 'Repair intake' : finishOnly ? 'Old repairs' : 'Repairs'}</div>,
}))

vi.mock('../../features/repairs/useRepairShiftActor', () => ({ useRepairShiftActor: mocks.repairActor }))

vi.mock('../../contexts/shift-context', () => ({
  useShift: () => ({ staff: mocks.branch ? { branchId: mocks.branch } : null, isShiftActive: true, activeShift: { staff_id: '9c8b5321-71a2-4c41-b2a7-099781e253d1' } }),
}))

vi.mock('../../contexts/module-context', () => ({
  getModuleAccessStatic: () => ({ isLocked: false }),
  useModuleAccess: () => ({ isLocked: false, requiredPlan: undefined }),
  useModules: () => ({
    enabledModules: [],
    finishOnly: mocks.finishing,
    isModuleEnabled: () => false,
    lockedModules: [],
  }),
}))

vi.mock('../../utils/module-view-access', () => ({
  isViewAccessDenied: () => false,
}))

vi.mock('../modals/ZReportModal', () => ({ default: () => null }))
vi.mock('../modals/UpgradePromptModal', () => ({ default: () => null }))
vi.mock('../ShiftManager', () => ({
  ShiftManager: React.forwardRef((_props, ref) => {
    React.useImperativeHandle(ref, () => ({ openCheckin: mocks.checkIn }))
    return null
  }),
}))
vi.mock('../../hooks/useEndOfDayStatus', () => ({
  useEndOfDayStatus: () => ({
    endOfDayStatus: {},
    isPendingLocalSubmit: false,
  }),
}))

vi.mock('../../pages/MenuManagementPage', () => ({ default: () => null }))
vi.mock('../../pages/UsersPage', () => {
  mocks.loadedPages.push('customers')
  return { default: () => <div>Customer directory</div> }
})
vi.mock('../../pages/ReportsPage', () => ({ default: () => null }))
vi.mock('../../pages/AnalyticsPage', () => {
  mocks.loadedPages.push('analytics')
  return { default: () => null }
})
vi.mock('../../pages/OrdersPage', () => ({ default: () => null }))
vi.mock('../../pages/DeliveryZonesPage', () => ({ default: () => null }))
vi.mock('../../pages/CouponsPage', () => ({ default: () => null }))
vi.mock('../../pages/LoyaltyPage', () => ({ default: () => null }))
vi.mock('../../pages/SuppliersPage', () => ({ default: () => null }))
vi.mock('../../pages/InventoryPage', () => ({ default: () => null }))
vi.mock('../../pages/KitchenDisplayPage', () => ({ default: () => null }))
vi.mock('../../pages/CustomerDisplayPage', () => ({ default: () => null }))
vi.mock('../../pages/KioskManagementPage', () => ({ default: () => null }))
vi.mock('../../pages/verticals/restaurant/TablesView', () => {
  mocks.loadedPages.push('tables')
  return { TablesView: () => <div>Restaurant tables</div> }
})
vi.mock('../../pages/verticals/hotel/RoomsView', () => {
  mocks.loadedPages.push('rooms')
  return { RoomsView: () => null }
})

vi.mock('../../pages/IntegrationsPage', () => {
  mocks.loadedPages.push('integrations')
  return {
    default: () => {
      React.useEffect(() => {
        mocks.integrationMounts += 1
        return () => {
          mocks.integrationUnmounts += 1
        }
      }, [])
      return <div>Integrations stateful view</div>
    },
  }
})

vi.mock('../../../lib', () => {
  const bridge = {
    sync: { getNetworkStatus: mocks.getNetworkStatus },
    branchData: { getBundleStatus: mocks.getBundleStatus },
  }
  return {
    onEvent: vi.fn((event, listener) => {
      if (event === 'network:status') mocks.network = listener
    }),
    offEvent: vi.fn((event, listener) => {
      if (event === 'network:status' && mocks.network === listener) mocks.network = undefined
    }),
    getBridge: () => bridge,
  }
})

vi.mock('../../lib/secure-session-cache', () => ({
  clearSecureSession: vi.fn(),
  getSecureSessionSync: () => null,
}))

vi.mock('../../services/offline-page-capabilities', () => ({
  getOfflinePageBanner: () => null,
}))

vi.mock('../modals/ExpenseModal', () => ({
  ExpenseModal: () => null,
}))

import { RefactoredMainLayout } from '../RefactoredMainLayout'

describe('Integrations view stability', () => {
  afterEach(cleanup)
  beforeEach(() => {
    mocks.branch = ''
    mocks.finishing = []
    mocks.getNetworkStatus.mockReset().mockResolvedValue({ isOnline: true })
    mocks.getBundleStatus.mockReset().mockResolvedValue({ success: false })
    mocks.checkIn.mockClear()
    mocks.integrationMounts = 0
    mocks.integrationUnmounts = 0
  })

  it('does not publish a repair actor when this store has no Repairs module', () => {
    render(<RefactoredMainLayout />)
    expect(mocks.repairActor).toHaveBeenLastCalledWith(expect.anything(), null, undefined, false)
  })

  it('publishes the finish-only repair actor away from Repairs', () => {
    mocks.finishing = ['repairs']
    render(<RefactoredMainLayout />)
    expect(mocks.repairActor).toHaveBeenLastCalledWith(expect.anything(), '9c8b5321-71a2-4c41-b2a7-099781e253d1', undefined, true)
  })

  it('does not restore a new repair intent after finish-only access ends', async () => {
    mocks.finishing = ['repairs']
    const view = render(<RefactoredMainLayout />)
    act(() => { window.dispatchEvent(new CustomEvent('pos:navigate-view', { detail: { view: 'repairs', repairIntent: 'new_repair' } })) })
    await screen.findByText('Old repairs')
    mocks.finishing = []
    view.rerender(<RefactoredMainLayout className="renewed" />)
    expect(screen.queryByText('Repair intake')).toBeNull()
    expect(screen.getByText('Repairs')).toBeInTheDocument()
  })

  it('loads offline status only when needed and ignores stale native replies and old branches', async () => {
    mocks.branch = 'A'
    let finish!: (status: { isOnline: boolean }) => void
    mocks.getNetworkStatus.mockImplementationOnce(() => new Promise(resolve => { finish = resolve }))
    mocks.getBundleStatus.mockResolvedValueOnce({
      success: true, data: { hasRequiredCoreData: false, missingRequiredDatasets: ['staff_cache'] },
    })
    const view = render(<RefactoredMainLayout />)
    expect(mocks.getBundleStatus).not.toHaveBeenCalled()
    await act(async () => { mocks.network?.({ isOnline: false }) })
    expect(mocks.getBundleStatus).toHaveBeenCalledWith({ branch_id: 'A' })
    expect(screen.getByText(/staff_cache/)).toBeInTheDocument()
    await act(async () => { finish({ isOnline: true }) })
    expect(screen.getByText(/staff_cache/)).toBeInTheDocument()
    mocks.branch = 'B'
    view.rerender(<RefactoredMainLayout className="new-branch" />)
    expect(screen.queryByText(/staff_cache/)).toBeNull()
    await act(async () => { mocks.network?.({ isOnline: true }) })
    expect(mocks.getBundleStatus).toHaveBeenCalledTimes(2)
    view.unmount()
    expect(mocks.network).toBeUndefined()
  })

  it('loads optional pages only on navigation and keeps customer loading inside the layout', async () => {
    render(<RefactoredMainLayout />)

    expect(mocks.loadedPages).toEqual([])
    expect(screen.getByText('Dashboard')).toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Customers' }))
    expect(screen.getByRole('button', { name: 'Plugins' })).toBeInTheDocument()
    await screen.findByText('Customer directory')
    expect(mocks.loadedPages).toEqual(['customers'])
    fireEvent.click(screen.getByRole('button', { name: 'Tables' }))
    await screen.findByText('Restaurant tables')
    expect(mocks.loadedPages).toEqual(['customers', 'tables'])
  })

  it('preserves the mounted Integrations page across unrelated parent renders', async () => {
    const view = render(<RefactoredMainLayout className="before-sync" />)

    fireEvent.click(screen.getByRole('button', { name: 'Plugins' }))
    const integrationView = await screen.findByText('Integrations stateful view')
    // DOM visibility can precede the lazy page's passive mount effect.
    await waitFor(() => {
      expect(mocks.integrationMounts).toBe(1)
      expect(mocks.integrationUnmounts).toBe(0)
    })

    view.rerender(<RefactoredMainLayout className="after-background-sync" />)

    expect(screen.getByText('Integrations stateful view')).toBe(integrationView)
    await waitFor(() => {
      expect(mocks.integrationMounts).toBe(1)
      expect(mocks.integrationUnmounts).toBe(0)
    })
  })

  it('keeps settings on the shell while a remaining staff shift cannot bypass the closed cashier day', () => {
    const settings = vi.fn()
    render(<CashierGateContext.Provider value={true}><RefactoredMainLayout onOpenConnectionSettings={settings} /></CashierGateContext.Provider>)
    expect(screen.getByText('Dashboard').closest('[data-cashier-operational="true"]')).toHaveAttribute('inert')
    expect(screen.getByText('Settings').closest('[inert]')).toBeNull()
    fireEvent.click(screen.getByText('Settings'))
    expect(settings).toHaveBeenCalledWith(null)
    fireEvent.click(screen.getByText('Customers'))
    expect(mocks.checkIn).toHaveBeenCalledOnce()
    expect(screen.queryByText('Customer directory')).not.toBeInTheDocument()
  })

})
