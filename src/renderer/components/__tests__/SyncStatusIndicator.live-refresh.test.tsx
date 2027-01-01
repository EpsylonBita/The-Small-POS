import React from 'react'
import { act, cleanup, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

/**
 * Founder, 16/12/2026: Health must follow everything that happens on the till
 * at once. The till announces its own change (`health_changes.rs`); Health
 * then reads again by itself, without asking the server, without hiding what
 * it shows, and never with two readings at the same time.
 */

const { bridge, events, queueBridge, health } = vi.hoisted(() => {
  const health = (overrides: Record<string, unknown> = {}) => ({
    schemaVersion: 71,
    dbSizeBytes: 1,
    isOnline: true,
    pendingOrders: 0,
    syncBacklog: {},
    lastSyncTimes: {},
    printerStatus: { configured: false, profileCount: 0, defaultProfile: null, recentJobs: [] },
    ...overrides,
  })
  return {
    health,
    events: new Map<string, (payload?: unknown) => void>(),
    bridge: {
      sync: {
        getStatus: vi.fn(),
        getFinancialStats: vi.fn(),
        getFailedFinancialItems: vi.fn(),
        validateFinancialIntegrity: vi.fn(),
      },
      diagnostics: { getSystemHealth: vi.fn() },
      recovery: { listActionLog: vi.fn() },
    },
    queueBridge: { listItems: vi.fn() },
  }
})

vi.mock('react-i18next', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-i18next')>()
  return {
    ...actual,
    useTranslation: () => ({
      t: (key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? key,
    }),
  }
})
vi.mock('react-hot-toast', () => ({
  default: Object.assign(vi.fn(), { error: vi.fn(), success: vi.fn() }),
}))
vi.mock('../../../lib', () => ({
  getBridge: () => bridge,
  onEvent: vi.fn((name: string, handler: (payload?: unknown) => void) => { events.set(name, handler) }),
  offEvent: vi.fn((name: string) => { events.delete(name) }),
  emitCompatEvent: vi.fn(),
}))
vi.mock('../../contexts/shift-context', () => ({
  useShift: () => ({ staff: null, isShiftActive: true }),
}))
vi.mock('../../hooks/useFeatures', () => ({
  useFeatures: () => ({ isMobileWaiter: false, parentTerminalId: null }),
}))
vi.mock('../../hooks/useEndOfDayStatus', () => ({
  useEndOfDayStatus: () => ({
    endOfDayStatus: {
      status: 'idle', pendingReportDate: null, cutoffAt: null, periodStartAt: null,
      activeReportDate: null, activePeriodStartAt: null, latestZReportId: null,
      latestZReportSyncState: null, canOpenPendingZReport: false,
    },
    isPendingLocalSubmit: false,
  }),
}))
vi.mock('../../services/SyncQueueBridge', () => ({ getSyncQueueBridge: () => queueBridge }))
vi.mock('../../services/ParitySyncCoordinator', () => ({
  PARITY_QUEUE_STATUS_EVENT: 'sync:parity-queue-status',
  PARITY_SYNC_STATUS_EVENT: 'sync:parity-status',
  REALTIME_STATUS_EVENT: 'realtime:status',
  runParitySyncCycle: vi.fn(),
}))
vi.mock('../OrderSyncRouteIndicator', () => ({ OrderSyncRouteIndicator: () => null }))
vi.mock('../FinancialSyncPanel', () => ({ FinancialSyncPanel: () => null }))
vi.mock('../support/HealthSupportEntryPoint', () => ({ HealthSupportEntryPoint: () => null }))

import { SyncStatusIndicator } from '../SyncStatusIndicator'

const reads = () => bridge.diagnostics.getSystemHealth.mock.calls
const announceChange = () => act(async () => { events.get('database-health-update')?.({ source: 'change' }) })
const refreshButton = () => document.querySelector<HTMLButtonElement>('.till-health-refresh')

describe('Health follows the till at once', () => {
  beforeEach(() => {
    events.clear()
    bridge.sync.getStatus.mockResolvedValue({ isOnline: true, pendingItems: 0, syncInProgress: false, terminalHealth: 80 })
    bridge.sync.getFinancialStats.mockResolvedValue({})
    bridge.sync.getFailedFinancialItems.mockResolvedValue([])
    bridge.sync.validateFinancialIntegrity.mockResolvedValue({ valid: true, issues: [] })
    bridge.diagnostics.getSystemHealth.mockReset().mockImplementation(
      async (options?: { localOnly?: boolean }) => health({ isOnline: options?.localOnly ? null : true }),
    )
    bridge.recovery.listActionLog.mockResolvedValue([])
    queueBridge.listItems.mockResolvedValue([])
  })
  afterEach(cleanup)

  it('shows only the business account notice and clears it on acceptance', async () => {
    bridge.sync.getStatus.mockResolvedValue({ businessAccount: 'closed' })
    render(<SyncStatusIndicator showDetails />)
    await waitFor(() => expect(refreshButton()).toBeEnabled())
    expect(screen.queryByText('settings.businessAccountClosed')).toBeVisible()
    await act(async () => { events.get('business-account-changed')?.('inactive') })
    await act(async () => { events.get('sync:status')?.({ isOnline: false, error: 'private server text' }) })
    expect(screen.getByText('settings.businessAccountInactive')).toBeVisible()
    expect(screen.queryByText('private server text')).toBeNull()
    await act(async () => { events.get('business-account-changed')?.(null) })
    expect(screen.queryByText(/settings.businessAccount/)).toBeNull()
  })

  it('ignores stale account samples in sync events after acceptance or denial', async () => {
    bridge.sync.getStatus.mockResolvedValue({ businessAccount: 'closed' })
    render(<SyncStatusIndicator showDetails />)
    await waitFor(() => expect(screen.getByText('settings.businessAccountClosed')).toBeVisible())
    await act(async () => { events.get('business-account-changed')?.(null) })
    await act(async () => { events.get('sync:status')?.({ businessAccount: 'closed' }) })
    expect(screen.queryByText(/settings.businessAccount/)).toBeNull()
    await act(async () => { events.get('business-account-changed')?.('inactive') })
    await act(async () => { events.get('sync:status')?.({ businessAccount: null }) })
    expect(screen.getByText('settings.businessAccountInactive')).toBeVisible()
    await act(async () => { events.get('business-account-changed')?.(null) })
  })

  it('reads again on the till’s own announcement, from this till only', async () => {
    render(<SyncStatusIndicator showDetails />)
    await waitFor(() => expect(reads()).toHaveLength(1))
    expect(reads()[0]).toEqual([])

    await announceChange()
    await waitFor(() => expect(reads()).toHaveLength(2))
    expect(reads()[1]).toEqual([{ localOnly: true }])
    expect(bridge.sync.validateFinancialIntegrity).toHaveBeenCalledTimes(2)
  })

  it('keeps a failed payment announced during a check even if the earlier read returns zero', async () => {
    render(<SyncStatusIndicator showDetails />)
    await waitFor(() => expect(refreshButton()).toBeEnabled())
    let finish!: (value: unknown) => void
    bridge.diagnostics.getSystemHealth.mockImplementationOnce(() => new Promise(resolve => { finish = resolve }))
    await act(async () => { refreshButton()!.click() })
    await act(async () => { events.get('sync:status')?.({ isOnline: true, failedPaymentItems: 1 }) })
    await act(async () => { finish(health({ syncStatusSummary: { failedPaymentItems: 0 } })) })
    expect(screen.getByRole('dialog')).toHaveAttribute('data-health-state', 'support')
  })

  it('keeps the window usable while it reads in the background', async () => {
    render(<SyncStatusIndicator showDetails />)
    await waitFor(() => expect(refreshButton()).toBeEnabled())

    let finish!: (value: unknown) => void
    bridge.diagnostics.getSystemHealth.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve }))
    await announceChange()
    expect(reads()).toHaveLength(2)
    expect(refreshButton()).toBeEnabled()
    await act(async () => { finish(health({ isOnline: null })) })
    expect(screen.getAllByRole('dialog')).toHaveLength(1)
  })

  it('reads once more after the changes that arrive during a reading, never in parallel', async () => {
    render(<SyncStatusIndicator showDetails />)
    await waitFor(() => expect(refreshButton()).toBeEnabled())

    let finish!: (value: unknown) => void
    bridge.diagnostics.getSystemHealth.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve }))
    await announceChange()
    await announceChange()
    await announceChange()
    expect(reads()).toHaveLength(2)

    await act(async () => { finish(health({ isOnline: null })) })
    await waitFor(() => expect(reads()).toHaveLength(3))
    await act(async () => { await Promise.resolve() })
    expect(reads()).toHaveLength(3)
  })
})
