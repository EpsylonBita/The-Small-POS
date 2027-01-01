import { act, cleanup, render, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import { emitCompatEvent } from '../../../../lib/event-bridge'
import RepairsView from '../RepairsView'

const mocks = vi.hoisted(() => {
  const state: Record<string, any> = {
    epoch: 1,
    scopeToken: 'scope-a',
    repairs: [],
    workspace: null,
    settings: null,
    conflicts: [],
    attachmentsByRepairId: {},
    selectedRepairId: 'repair-1',
    lastListQuery: null,
    loadSettings: vi.fn().mockResolvedValue(true),
    loadRepairs: vi.fn().mockResolvedValue(true),
    loadConflicts: vi.fn().mockResolvedValue(true),
    loadWorkspace: vi.fn().mockResolvedValue(true),
    loadAttachments: vi.fn().mockResolvedValue(true),
    applyCacheChangedEvent: vi.fn().mockReturnValue(true),
    applyConflictEvent: vi.fn(),
    applyScopeResetEvent: vi.fn(),
    selectRepair: vi.fn(),
    clearSession: vi.fn(),
    executeCommand: vi.fn(),
    stageAttachment: vi.fn(),
    resolveConflict: vi.fn(),
  }
  return {
    state,
    shellProps: null as Record<string, any> | null,
    openRepairs: vi.fn(async () => {}),
    actorError: null as string | null,
    catalogSearch: vi.fn(),
    catalogBarcodeLookup: vi.fn(),
    printProjection: vi.fn(),
    enqueuePrint: vi.fn(),
  }
})

vi.mock('../store', () => ({
  repairStore: { getState: () => mocks.state },
  useRepairStore: (selector: (state: typeof mocks.state) => unknown) => selector(mocks.state),
}))

vi.mock('../right', () => ({ openRepairs: mocks.openRepairs }))
vi.mock('../shift-actor', async (original) => ({
  ...(await original<typeof import('../shift-actor')>()),
  getRepairShiftActorError: () => mocks.actorError,
}))

vi.mock('../service', () => ({
  repairService: {
    searchCustomers: vi.fn(),
    customerDevices: vi.fn(),
    createCustomerDevice: vi.fn(),
    printProjection: mocks.printProjection,
    enqueuePrint: mocks.enqueuePrint,
  },
}))

vi.mock('../RepairCatalogService', () => ({
  repairCatalogService: {
    search: mocks.catalogSearch,
    lookupBarcode: mocks.catalogBarcodeLookup,
  },
}))

vi.mock('../RepairsShell', () => ({
  RepairsShell: (props: Record<string, any>) => {
    mocks.shellProps = props
    return <div>repair shell</div>
  },
}))
vi.mock('../RepairIntakeDialog', () => ({ RepairIntakeDialog: ({ isOpen }: { isOpen: boolean }) => isOpen ? <div>intake dialog</div> : null, clearPausedIntakes: vi.fn() }))
vi.mock('../../../hooks/useTerminalSettings', () => ({ useTerminalSettings: () => ({ getSetting: () => undefined }) }))
vi.mock('react-i18next', () => {
  const t = (key: string) => key
  return { useTranslation: () => ({ t }) }
})

afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})

beforeEach(() => {
  mocks.actorError = null
  mocks.state.repairs = []
  mocks.state.workspace = null
  mocks.state.selectedRepairId = 'repair-1'
  mocks.state.scopeToken = 'scope-a'
  mocks.state.loadSettings.mockResolvedValue(true)
  mocks.state.loadRepairs.mockResolvedValue(true)
  mocks.state.loadConflicts.mockResolvedValue(true)
  mocks.state.loadWorkspace.mockImplementation(async (repairId: string) => {
    mocks.state.workspace = { repair: { id: repairId }, capabilities: { read: true } }
    return true
  })
  mocks.state.loadAttachments.mockResolvedValue(true)
  mocks.catalogSearch.mockResolvedValue([])
  mocks.catalogBarcodeLookup.mockResolvedValue(null)
  mocks.printProjection.mockReset()
  mocks.enqueuePrint.mockReset()
})

describe('RepairsView native cache event integration', () => {
  it('drops a pending intake and leaves only the old repair shell when access becomes finish-only', async () => {
    const props = { connectivity: 'online', hasActiveShift: true, actorKey: 'checked-in', intakeOverlay: true, initialIntent: 'new_repair' } as const
    const view = render(<RepairsView {...props} />)
    await waitFor(() => expect(view.getByText('intake dialog')).toBeTruthy())
    mocks.state.loadSettings.mockClear()
    await act(async () => { view.rerender(<RepairsView {...props} finishOnly initialRepairId="old-repair" />) })
    expect(view.queryByText('intake dialog')).toBeNull()
    expect(view.getByText('repair shell')).toBeTruthy()
    expect(mocks.shellProps?.finishOnly).toBe(true)
    expect(mocks.shellProps?.guided).toBe(false)
    expect(mocks.state.loadSettings).not.toHaveBeenCalledWith(true)
  })

  it('loads the intake catalog over orders without opening an arbitrary ticket', async () => {
    await act(async () => {
      render(<RepairsView connectivity="online" hasActiveShift actorKey="checked-in" intakeOverlay initialIntent="new_repair" />)
    })
    expect(mocks.state.loadSettings).toHaveBeenCalledExactlyOnceWith(true)
    expect(mocks.state.loadWorkspace).not.toHaveBeenCalled()
    expect(mocks.state.loadAttachments).not.toHaveBeenCalled()
  })

  it('uses one settings read for quick service, including an optional device', async () => {
    await act(async () => {
      render(<RepairsView connectivity="online" hasActiveShift actorKey="checked-in" intakeOverlay initialIntent="quick_service" />)
    })
    expect(mocks.state.loadSettings).toHaveBeenCalledExactlyOnceWith(true)
    expect(mocks.state.loadWorkspace).not.toHaveBeenCalled()
  })

  it('uses the shell settings read for intake instead of making another request on New repair', async () => {
    mocks.state.settings = { settings: { quickServiceEnabled: true }, capabilities: { create: true } }
    try {
      const view = render(<RepairsView connectivity="online" hasActiveShift actorKey="checked-in" />)
      await waitFor(() => expect(mocks.state.loadSettings).toHaveBeenCalled())
      await act(async () => { mocks.shellProps?.onNewRepair() })
      expect(mocks.state.loadSettings).toHaveBeenCalledExactlyOnceWith(true)
      expect(view.getByText('intake dialog')).toBeTruthy()
    } finally {
      mocks.state.settings = null
    }
  })

  it('does not start Quick Service for view-only staff even when the store enables it', async () => {
    mocks.state.settings = { settings: { quickServiceEnabled: true }, capabilities: { create: false } }
    try {
      const view = render(<RepairsView connectivity="online" hasActiveShift actorKey="checked-in" />)
      await waitFor(() => expect(mocks.state.loadSettings).toHaveBeenCalled())
      expect(mocks.shellProps?.canCreateRepair).toBe(false)
      await act(async () => { mocks.shellProps?.onQuickService() })
      expect(view.queryByText('intake dialog')).toBeNull()
    } finally {
      mocks.state.settings = null
    }
  })

  it('never passes an unreadable workspace to the guide after access is removed', async () => {
    mocks.state.loadWorkspace.mockImplementationOnce(async (id: string) => {
      mocks.state.workspace = { repair: { id }, capabilities: { read: false } }
      return true
    })
    await act(async () => {
      render(<RepairsView connectivity="online" hasActiveShift actorKey="checked-in" initialRepairId="repair-1" />)
    })
    expect(mocks.shellProps?.workspace).toBeNull()
  })

  it('opens the dashboard ticket directly even outside the first page, then returns without a command', async () => {
    const onReturn = vi.fn()
    mocks.state.selectedRepairId = null
    mocks.state.repairs = [{ id: 'other-ticket' }]
    await act(async () => {
      render(<RepairsView connectivity="online" hasActiveShift actorKey="checked-in"
        initialRepairId="ticket-1028" onReturnToDashboard={onReturn} />)
    })
    expect(mocks.state.loadWorkspace).toHaveBeenCalledWith('ticket-1028')
    expect(mocks.state.loadSettings).not.toHaveBeenCalledWith(true)
    expect(mocks.state.loadWorkspace).not.toHaveBeenCalledWith('other-ticket')
    expect(mocks.shellProps?.guided).toBe(true)
    await act(async () => { mocks.shellProps?.onLater() })
    expect(onReturn).toHaveBeenCalledOnce()
    expect(mocks.state.executeCommand).not.toHaveBeenCalled()
  })

  it('offers the existing own-PIN renewal on a marked shift with no published actor', () => {
    mocks.actorError = 'REPAIR_SHIFT_SESSION_UNAVAILABLE'
    const view = render(<RepairsView connectivity="online" hasActiveShift actorKey={null} shiftOpenedBySupport
      shiftStaffId="cashier" shiftStaffName="Maria" branchId="branch-scope" />)
    expect(view.getByTestId('repair-shift-actor-renewal')).toBeTruthy()
    expect(view.queryByText('repair shell')).toBeNull()
    expect(mocks.openRepairs).not.toHaveBeenCalled()
  })

  it('opens Repairs after the marked cashier publishes their own-PIN hosted actor', async () => {
    const view = render(<RepairsView connectivity="online" hasActiveShift actorKey="checked-in" shiftOpenedBySupport
      shiftStaffId="cashier" shiftStaffName="Maria" branchId="branch-scope" />)
    expect(view.queryByTestId('repair-shift-actor-renewal')).toBeNull()
    expect(view.getByText('repair shell')).toBeTruthy()
    await waitFor(() => expect(mocks.openRepairs).toHaveBeenCalled())
  })
  it('reads the queue on open and manual refresh, without polling for new assignments', async () => {
    vi.useFakeTimers()
    try {
      const row = { id: 'repair-1', authoritativeVersion: 10, assignedStaffId: null }
      mocks.state.repairs = [row]
      mocks.state.loadWorkspace.mockImplementation(async () => {
        const current = mocks.state.repairs[0]
        mocks.state.workspace = {
          repair: { id: current.id, version: current.authoritativeVersion, assignedStaffId: current.assignedStaffId },
        }
        return true
      })
      await act(async () => { render(<RepairsView connectivity="online" hasActiveShift actorKey="actor-a" />) })
      expect(mocks.state.workspace.repair.assignedStaffId).toBeNull()
      expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(1)
      mocks.state.loadRepairs.mockClear()
      mocks.state.loadWorkspace.mockClear()

      await act(async () => { await vi.advanceTimersByTimeAsync(90_000) })
      expect(mocks.state.loadRepairs).not.toHaveBeenCalled()
      expect(mocks.state.loadWorkspace).not.toHaveBeenCalled()

      mocks.state.loadRepairs.mockImplementationOnce(async () => {
        mocks.state.repairs = [{ ...row, authoritativeVersion: 11, assignedStaffId: 'technician-2' }]
        return true
      })
      await act(async () => { mocks.shellProps?.onRefresh() })
      expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(1)
      expect(mocks.state.loadWorkspace).toHaveBeenCalledTimes(1)
      expect(mocks.state.loadWorkspace).toHaveBeenCalledWith(row.id)
      expect(mocks.state.workspace.repair.assignedStaffId).toBe('technician-2')
    } finally {
      cleanup()
      vi.useRealTimers()
    }
  })

  // Founder, 08/12/2026: the right to work on repairs is asked for when somebody opens them.
  it('asks for the right before it reads, on open and manual refresh but on no event', async () => {
    let finish!: () => void
    mocks.openRepairs.mockImplementationOnce(() => new Promise<void>((resolve) => { finish = resolve }))
    await act(async () => { render(<RepairsView connectivity="online" hasActiveShift actorKey="actor-a" />) })
    expect(mocks.state.loadRepairs).not.toHaveBeenCalled()
    await act(async () => finish())
    expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(1)
    await act(async () => { mocks.shellProps?.onRefresh() })
    expect(mocks.openRepairs).toHaveBeenCalledTimes(2)
    mocks.state.applyScopeResetEvent.mockReturnValueOnce(true)
    await act(async () => { emitCompatEvent('repairs:scope-reset', { scopeToken: 'scope-a', reason: 'identity_rebound' }) })
    expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(3)
    expect(mocks.openRepairs).toHaveBeenCalledTimes(2)
  })

  it('asks for nothing while nobody is on shift', async () => {
    await act(async () => { render(<RepairsView connectivity="online" hasActiveShift={false} actorKey={null} />) })
    expect(mocks.openRepairs).not.toHaveBeenCalled()
  })

  it('ignores authoritative read events and performs one bounded refresh for a mutation event', async () => {
    render(<RepairsView connectivity="online" hasActiveShift actorKey="actor-a" />)
    await waitFor(() => expect(mocks.state.loadAttachments).toHaveBeenCalled())
    vi.clearAllMocks()

    act(() => {
      emitCompatEvent('repairs:cache-changed', {
        scopeToken: 'scope-a',
        repairId: null,
        reason: 'authoritative_list',
      })
      emitCompatEvent('repairs:cache-changed', {
        scopeToken: 'scope-a',
        repairId: 'repair-1',
        reason: 'authoritative_workspace',
      })
    })
    expect(mocks.state.loadRepairs).not.toHaveBeenCalled()
    expect(mocks.state.loadWorkspace).not.toHaveBeenCalled()

    mocks.state.loadRepairs.mockImplementationOnce(async () => {
      emitCompatEvent('repairs:cache-changed', {
        scopeToken: 'scope-a',
        repairId: null,
        reason: 'authoritative_list',
      })
      return true
    })
    mocks.state.loadWorkspace.mockImplementationOnce(async () => {
      emitCompatEvent('repairs:cache-changed', {
        scopeToken: 'scope-a',
        repairId: 'repair-1',
        reason: 'authoritative_workspace',
      })
      mocks.state.workspace = { repair: { id: 'repair-1' } }
      return true
    })

    act(() => {
      emitCompatEvent('repairs:cache-changed', {
        scopeToken: 'scope-a',
        repairId: 'repair-1',
        reason: 'authoritative_command',
      })
    })

    await waitFor(() => expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(1))
    await waitFor(() => expect(mocks.state.loadWorkspace).toHaveBeenCalledTimes(1))
    expect(mocks.state.loadAttachments).toHaveBeenCalledTimes(1)
  })

  it('coalesces a mutation received during refresh into one trailing refresh', async () => {
    render(<RepairsView connectivity="online" hasActiveShift actorKey="actor-a" />)
    await waitFor(() => expect(mocks.state.loadAttachments).toHaveBeenCalled())
    vi.clearAllMocks()

    let releaseFirstRefresh: ((loaded: boolean) => void) | undefined
    mocks.state.loadRepairs
      .mockImplementationOnce(() => new Promise<boolean>((resolve) => {
        releaseFirstRefresh = resolve
      }))
      .mockResolvedValue(true)

    act(() => {
      emitCompatEvent('repairs:cache-changed', {
        scopeToken: 'scope-a',
        repairId: 'repair-1',
        reason: 'authoritative_command',
      })
    })
    await waitFor(() => expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(1))

    act(() => {
      emitCompatEvent('repairs:cache-changed', {
        scopeToken: 'scope-a',
        repairId: 'repair-1',
        reason: 'attachment_queued',
      })
    })
    expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(1)

    await act(async () => {
      releaseFirstRefresh?.(true)
    })

    await waitFor(() => expect(mocks.state.loadRepairs).toHaveBeenCalledTimes(2))
    await waitFor(() => expect(mocks.state.loadWorkspace).toHaveBeenCalledTimes(2))
    expect(mocks.state.loadAttachments).toHaveBeenCalledTimes(2)
  })

  it('wires terminal-scoped catalog lookup and native-authoritative printing into the live shell', async () => {
    const repairId = '11111111-1111-4111-8111-111111111111'
    const organizationId = '22222222-2222-4222-8222-222222222222'
    const branchId = '33333333-3333-4333-8333-333333333333'
    mocks.state.selectedRepairId = repairId
    mocks.state.workspace = { repair: { id: repairId }, scopeToken: 'scope-a' }
    mocks.state.loadWorkspace.mockResolvedValue(true)
    mocks.enqueuePrint.mockResolvedValue({
      scopeToken: 'scope-a',
      repairId,
      kind: 'repair_intake',
      jobId: '44444444-4444-4444-8444-444444444444',
      queued: true,
    })

    render(<RepairsView
      connectivity="online"
      hasActiveShift
      actorKey="actor-a"
      organizationId={organizationId}
      branchId={branchId}
    />)
    await waitFor(() => expect(mocks.shellProps).not.toBeNull())

    await mocks.shellProps?.onCatalogSearch('part', 'screen')
    expect(mocks.catalogSearch).toHaveBeenCalledWith({
      organizationId,
      branchId,
      kind: 'part',
      query: 'screen',
      // #153: the branch VAT policy this till holds rides along with every catalogue lookup.
      vatSettings: expect.objectContaining({ defaultVatCategoryCode: null, vatRegistered: null }),
    })

    await mocks.shellProps?.onPrintRepair('repair_intake')
    expect(mocks.printProjection).not.toHaveBeenCalled()
    expect(mocks.enqueuePrint).toHaveBeenCalledWith({
      scopeToken: 'scope-a',
      repairId,
      kind: 'repair_intake',
    })
  })
})
