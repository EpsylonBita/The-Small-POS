import React from 'react'
import { I18nextProvider } from 'react-i18next'
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

import i18n from '../../../lib/i18n'

const { bridge, queueBridge, runParitySyncCycle, toast } = vi.hoisted(() => ({
  bridge: {
    sync: {
      getStatus: vi.fn(),
      getFinancialStats: vi.fn(),
      getFailedFinancialItems: vi.fn(),
      validateFinancialIntegrity: vi.fn(),
    },
    diagnostics: {
      getSystemHealth: vi.fn(),
      export: vi.fn(),
      sendRemoteIncident: vi.fn(),
    },
    recovery: {
      listActionLog: vi.fn(),
    },
  },
  queueBridge: {
    listItems: vi.fn(),
  },
  runParitySyncCycle: vi.fn(),
  toast: Object.assign(vi.fn(), {
    error: vi.fn(),
    success: vi.fn(),
  }),
}))

vi.mock('react-hot-toast', () => ({ default: toast }))

const supportMock = vi.hoisted(() => vi.fn())
vi.mock('../../hooks/useSupportSession', async importOriginal => ({
  ...await importOriginal<typeof import('../../hooks/useSupportSession')>(),
  useSupportSession: supportMock,
}))

vi.mock('../../../lib', () => ({
  getBridge: () => bridge,
  onEvent: vi.fn(),
  offEvent: vi.fn(),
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
      status: 'idle',
      pendingReportDate: null,
      cutoffAt: null,
      periodStartAt: null,
      activeReportDate: null,
      activePeriodStartAt: null,
      latestZReportId: null,
      latestZReportSyncState: null,
      canOpenPendingZReport: false,
    },
    isPendingLocalSubmit: false,
  }),
}))

vi.mock('../../services/SyncQueueBridge', () => ({
  getSyncQueueBridge: () => queueBridge,
}))

vi.mock('../../services/ParitySyncCoordinator', () => ({
  PARITY_QUEUE_STATUS_EVENT: 'sync:parity-queue-status',
  PARITY_SYNC_STATUS_EVENT: 'sync:parity-status',
  REALTIME_STATUS_EVENT: 'realtime:status',
  runParitySyncCycle,
}))

vi.mock('../OrderSyncRouteIndicator', () => ({ OrderSyncRouteIndicator: () => null }))
vi.mock('../FinancialSyncPanel', () => ({ FinancialSyncPanel: () => null }))
vi.mock('../support/HealthSupportEntryPoint', () => ({ HealthSupportEntryPoint: () => null }))

vi.mock('../recovery/RecoveryPanel', () => ({ RecoveryPanel: () => null }))

vi.mock('../support/SupportDetailsPanel', () => ({ SupportDetailsPanel: () => null }))

import { SyncStatusIndicator } from '../SyncStatusIndicator'

const HEALTHY_SYNC_STATUS = {
  isOnline: true,
  lastSync: '2026-01-13T14:00:00.000Z',
  pendingItems: 0,
  queuedRemote: 0,
  historicalZReportConflicts: 0,
  backpressureDeferred: 0,
  oldestNextRetryAt: null,
  syncInProgress: false,
  error: null,
  terminalHealth: 100,
  settingsVersion: 1,
  menuVersion: 1,
  pendingPaymentItems: 0,
  failedPaymentItems: 0,
  lastQueueFailure: null,
}

const HEALTHY_SYSTEM_HEALTH = {
  schemaVersion: 71,
  dbSizeBytes: 1,
  isOnline: true,
  lastSyncTime: '2026-01-13T14:00:00.000Z',
  pendingOrders: 0,
  paymentAdjustmentBacklog: {
    genericDeferred: 0,
    waitingForParentPayment: 0,
    waitingForCanonicalRemotePaymentId: 0,
  },
  syncBacklog: {},
  lastSyncTimes: {},
  lastZReport: null,
  printerStatus: {
    configured: true,
    profileCount: 1,
    defaultProfile: 'Front desk',
    recentJobs: [],
  },
}

const queueItem = (overrides: Record<string, unknown> = {}) => ({
  id: 'queue-item-1',
  tableName: 'orders',
  recordId: 'order-42',
  operation: 'UPDATE',
  data: JSON.stringify({ orderNumber: 'ORD-42' }),
  organizationId: 'organization-1',
  createdAt: '2026-01-13T14:00:00.000Z',
  attempts: 2,
  lastAttempt: '2026-01-13T14:01:00.000Z',
  errorMessage: 'Queue processing failed',
  nextRetryAt: null,
  retryDelayMs: 1_000,
  priority: 0,
  moduleType: 'orders',
  conflictStrategy: 'server-wins',
  version: 1,
  status: 'failed',
  ...overrides,
})

const renderIndicator = (showDetails = false) =>
  render(
    <I18nextProvider i18n={i18n}>
      <SyncStatusIndicator showDetails={showDetails} />
    </I18nextProvider>,
  )

const renderHealthModal = () => renderIndicator(true)

const openSupport = async () => {
  const toggle = await screen.findByRole('button', { name: new RegExp(i18n.t('tillHealth.support.title')) });
  if (toggle.getAttribute('aria-expanded') === 'false') fireEvent.click(toggle);
};

const openAdvanced = async () => {
  await openSupport();
  const label = screen.getByText(i18n.t('sync.healthModal.actions.openAdvanced'));
  label.closest('details')!.open = true;
};

const staffOnly = (dialog: HTMLElement) => {
  const clone = dialog.cloneNode(true) as HTMLElement;
  clone.querySelector('.till-health-support-content')?.remove();
  return clone;
};

const normalized = (value: string | null | undefined) => value?.replace(/\s+/g, ' ').trim() ?? ''
const HEALTH_FRESHNESS_THRESHOLD_MS = 10 * 60 * 1_000

const settleFakeTimerWork = async () => {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(0)
  })
}

describe('SyncStatusIndicator Health Status modal contract', () => {
  beforeEach(async () => {
    vi.clearAllMocks()
    supportMock.mockReturnValue(null)
    bridge.sync.getStatus.mockResolvedValue(HEALTHY_SYNC_STATUS)
    bridge.sync.getFinancialStats.mockResolvedValue({})
    bridge.sync.getFailedFinancialItems.mockResolvedValue([])
    bridge.sync.validateFinancialIntegrity.mockResolvedValue({ valid: true, issues: [] })
    bridge.diagnostics.getSystemHealth.mockResolvedValue(HEALTHY_SYSTEM_HEALTH)
    bridge.diagnostics.export.mockResolvedValue({ success: false, path: '' })
    bridge.diagnostics.sendRemoteIncident.mockResolvedValue({ success: true })
    bridge.recovery.listActionLog.mockResolvedValue([])
    queueBridge.listItems.mockResolvedValue([])
    await act(async () => {
      await i18n.changeLanguage('en')
    })
  })

  afterEach(async () => {
    cleanup()
    document.documentElement.classList.remove('dark')
    vi.useRealTimers()
    vi.restoreAllMocks()
    await i18n.changeLanguage('en')
  })

  it('keeps an ordinary new payment out of the Greek support cards while its order uploads', async () => {
    await act(async () => { await i18n.changeLanguage('el') })
    const createdAt = new Date(Date.now() - 5000).toISOString()
    bridge.sync.validateFinancialIntegrity.mockResolvedValue({ valid: false, issues: [{
      entityType: 'payment', entityId: 'pay-42', paymentId: 'pay-42', orderId: 'order-42',
      reasonCode: 'order_payment_waiting_parent', syncState: 'waiting_parent', parentSyncState: 'pending',
      parentHasRemoteIdentity: false, createdAt, updatedAt: createdAt, queueStatus: null,
    }] })
    const fresh = { createdAt, status: 'pending', operation: 'INSERT', attempts: 0, lastAttempt: null, errorMessage: null }
    queueBridge.listItems.mockResolvedValue([
      queueItem(fresh),
      queueItem({ ...fresh, id: 'queue-payment', tableName: 'payments', moduleType: 'payment', recordId: 'pay-42' }),
    ])
    bridge.diagnostics.getSystemHealth.mockResolvedValue({
      ...HEALTHY_SYSTEM_HEALTH, pendingOrders: 1, parityQueueStatus: { pending: 2, total: 2, failed: 0, conflicts: 0 },
    })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.ok.title'))
    expect(screen.queryByTestId('till-health-card')).not.toBeInTheDocument()
  })

  it('shows a manual check in progress and confirms a same-minute result with seconds, even if nothing changed', async () => {
    await act(async () => { await i18n.changeLanguage('el') })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.ok.title'))
    const button = screen.getByRole('button', { name: i18n.t('tillHealth.action.recheck') })
    let finish!: (value: unknown) => void
    bridge.diagnostics.getSystemHealth.mockReturnValueOnce(new Promise(resolve => { finish = resolve }))
    fireEvent.click(button)
    expect(button).toBeDisabled()
    expect(button).toHaveAttribute('aria-busy', 'true')
    expect(screen.getByText(i18n.t('tillHealth.states.loading.title'))).toBeVisible()
    fireEvent.click(button)
    expect(bridge.diagnostics.getSystemHealth).toHaveBeenCalledTimes(2)
    await act(async () => { finish(HEALTHY_SYSTEM_HEALTH) })
    expect(await screen.findByText(/Ο έλεγχος ολοκληρώθηκε στις \d\d:\d\d:\d\d/)).toBeVisible()
    expect(button).toBeEnabled()
    expect(runParitySyncCycle).not.toHaveBeenCalled()
    expect(bridge.diagnostics.sendRemoteIncident).not.toHaveBeenCalled()
  })

  it('clears stale failed counters on a fresh zero and keeps the old check time on a failed reread', async () => {
    bridge.sync.getStatus.mockResolvedValueOnce({ ...HEALTHY_SYNC_STATUS, failedPaymentItems: 1 })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.support.title'))
    const button = screen.getByRole('button', { name: i18n.t('tillHealth.action.recheck') })
    expect(document.querySelector('[data-heart-tone="error"] .till-health-glow')).toBeInTheDocument()
    bridge.diagnostics.getSystemHealth.mockResolvedValueOnce({
      ...HEALTHY_SYSTEM_HEALTH, syncStatusSummary: { failedPaymentItems: 0, pendingItems: 0 },
    })
    fireEvent.click(button)
    expect(await screen.findByText(i18n.t('tillHealth.states.ok.title'))).toBeVisible()
    expect(await screen.findByText(/Check completed at/)).toBeVisible()
    bridge.sync.validateFinancialIntegrity.mockRejectedValueOnce(new Error('test read failed'))
    fireEvent.click(button)
    expect(await screen.findByText(i18n.t('tillHealth.recheckFailed'))).toBeVisible()
    expect(screen.queryByText(/Check completed at/)).not.toBeInTheDocument()
    expect(screen.getByText(/information below is from/i)).toBeVisible()
    expect(button).toBeEnabled()
  })

  it('keeps the Greek support offer steady during heartbeat gaps without authorizing a stale request', async () => {
    await act(async () => { await i18n.changeLanguage('el') })
    vi.useFakeTimers()
    const availability = { available: true, min_protocol_version: 1 }
    const start = vi.fn()
    const setSupport = (value: typeof availability | null, canConnect = true, busy = false) =>
      supportMock.mockReturnValue({ snapshot: { availability: value, can_connect: canConnect }, view: 'closed', busy, start })
    setSupport(availability)
    const view = () => <I18nextProvider i18n={i18n}><SyncStatusIndicator showDetails /></I18nextProvider>
    const { rerender } = render(view())
    await settleFakeTimerWork()
    const request = screen.getByRole('button', { name: i18n.t('tillHealth.action.askSupport') })
    const description = screen.getByText(i18n.t('tillHealth.help.available'))
    const originalText = description.textContent
    expect(request).toBeEnabled()

    setSupport(null, false)
    rerender(view())
    await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
    expect(description).toBeVisible()
    expect(description.textContent).toBe(originalText)
    expect(request).toHaveAccessibleName(i18n.t('tillHealth.action.askSupport'))
    expect(request).toBeDisabled()
    fireEvent.click(request)
    expect(start).not.toHaveBeenCalled()
    setSupport(availability, true, true)
    rerender(view())
    expect(description).toBeVisible()
    expect(description.textContent).toBe(originalText)
    expect(request).toHaveAccessibleName(i18n.t('tillHealth.action.askSupport'))
    expect(request).toBeDisabled()
    setSupport(availability)
    rerender(view())
    expect(request).toBeEnabled()
    expect(description).toBeVisible()
    expect(description.textContent).toBe(originalText)
    expect(request).toHaveAccessibleName(i18n.t('tillHealth.action.askSupport'))

    setSupport(availability, false)
    rerender(view())
    expect(screen.getByText(i18n.t('tillHealth.help.permission'))).toBeVisible()
    expect(screen.getByRole('button', { name: i18n.t('tillHealth.action.supportDetails') })).toBeEnabled()
    setSupport({ ...availability, available: false })
    rerender(view())
    expect(screen.getByText(i18n.t('tillHealth.help.details'))).toBeVisible()
    expect(screen.queryByText(i18n.t('tillHealth.help.permission'))).not.toBeInTheDocument()
    setSupport(availability)
    rerender(view())
    setSupport(null)
    rerender(view())
    await act(async () => { await vi.advanceTimersByTimeAsync(10_000) })
    fireEvent.click(screen.getByRole('button', { name: i18n.t('tillHealth.action.supportDetails') }))
    expect(screen.getByText(i18n.t('tillHealth.help.details'))).toBeVisible()
    expect(start).not.toHaveBeenCalled()
  })

  it('exposes Health Status as a named modal dialog', async () => {
    renderHealthModal()

    const dialog = await screen.findByRole('dialog', {
      name: i18n.t('tillHealth.title'),
    })

    expect(dialog).toHaveAttribute('aria-modal', 'true')
    expect(
      screen.getByRole('button', { name: i18n.t('common.actions.close') }),
    ).toBeInTheDocument()
  })

  it.each(['light', 'dark'])('shows remote support as a calm independent row in %s theme', async theme => {
    document.documentElement.classList.toggle('dark', theme === 'dark')
    bridge.diagnostics.getSystemHealth.mockResolvedValue({
      ...HEALTHY_SYSTEM_HEALTH,
      remoteSupport: { status: 'unavailable', code: 'SUPPORT_DATABASE_UNAVAILABLE', guidance: 'RAW_GUIDANCE' },
    })
    renderHealthModal()
    const row = await screen.findByTestId('health-remote-support')
    expect(row).toHaveTextContent(i18n.t('tillHealth.help.unavailable'))
    expect(row.className).toBe('till-health-help')
    expect(row).not.toHaveTextContent(/restart|RAW_GUIDANCE|SUPPORT_DATABASE_UNAVAILABLE/i)
    expect(screen.getByTestId('health-service-support')).toHaveTextContent(i18n.t('tillHealth.status.unavailable'))
    expect(screen.getByText(i18n.t('tillHealth.states.support.title'))).toBeInTheDocument()
    await openAdvanced()
    const details = screen.getByTestId('health-remote-support-details')
    expect(details).toHaveTextContent('SUPPORT_DATABASE_UNAVAILABLE')
    expect(details).toHaveTextContent('unavailable')
    expect(screen.getByRole('button', {name: i18n.t('tillHealth.report.new')})).toBeEnabled()
    document.documentElement.classList.remove('dark')
  })

  it.each([undefined, { status: 'available' }, { status: 'not_observed' }])('hides the remote support row for %j', async remoteSupport => {
    bridge.diagnostics.getSystemHealth.mockResolvedValue({ ...HEALTHY_SYSTEM_HEALTH, remoteSupport })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.ok.title'))
    expect(screen.queryByTestId('health-remote-support')).not.toBeInTheDocument()
  })

  it('prioritizes a failed payment over printer setup even when the financial mirror still reports zero', async () => {
    bridge.diagnostics.getSystemHealth.mockResolvedValue({
      ...HEALTHY_SYSTEM_HEALTH,
      parityQueueStatus: { failed: 1 },
      financialQueueStatus: { totalFailed: 0, failedPaymentItems: 0 },
      printerStatus: { configured: false, profileCount: 0, recentJobs: [] },
    })
    queueBridge.listItems.mockResolvedValue([
      queueItem({ tableName: 'payments', nextRetryAt: '2026-01-13T14:01:00.000Z' }),
    ])
    renderHealthModal()
    expect(await screen.findByText(i18n.t('tillHealth.states.support.title'))).toBeInTheDocument()
    expect(screen.queryByText(i18n.t('tillHealth.families.printer.title'))).not.toBeInTheDocument()
    expect(document.body).not.toHaveTextContent(i18n.t('sync.healthModal.failure.nextRetryValue', { value: '' }).trim())
    expect(screen.getByTestId('till-health-card')).toBeInTheDocument()
  })

  it('renders operator-facing Health Status copy from the active Greek locale', async () => {
    await act(async () => {
      await i18n.changeLanguage('el')
    })
    renderHealthModal()

    await screen.findByRole('button', {
      name: i18n.t('tillHealth.action.recheck'),
    })
    expect(screen.queryByRole('button', {name: i18n.t('sync.dashboard.openRecovery')})).not.toBeInTheDocument()
    await screen.findByText(i18n.t('tillHealth.states.ok.title'))

    for (const englishFragment of [
      'Health Status',
      'Everything is working',
      'What you should do',
      'What is happening',
      'Support actions',
      'Refresh status',
      'Send diagnostics to support',
      'Export diagnostics file',
      'Open advanced details',
    ]) {
      expect(document.body).not.toHaveTextContent(englishFragment)
    }

    expect(document.body).toHaveTextContent(i18n.t('tillHealth.title'))
    expect(document.body).toHaveTextContent(
      i18n.t('tillHealth.states.ok.title'),
    )
    expect(document.body).toHaveTextContent(
      i18n.t('tillHealth.support.title'),
    )
  })

  it('reports health data as unavailable when the health check fails', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
    bridge.diagnostics.getSystemHealth.mockRejectedValueOnce(
      new Error('diagnostic transport unavailable'),
    )
    renderHealthModal()

    await waitFor(() => {
      expect(bridge.diagnostics.getSystemHealth).toHaveBeenCalledTimes(1)
    })

    // The stale title also shows during the first read; wait for the failed
    // read's own detail so this cannot pass while the check is still running.
    expect(
      await screen.findByText(i18n.t('tillHealth.states.unavailable.detail')),
    ).toBeInTheDocument()
    expect(
      screen.getByText(i18n.t('tillHealth.states.stale.title')),
    ).toBeInTheDocument()
    expect(
      screen.queryByText(i18n.t('tillHealth.states.ok.title')),
    ).not.toBeInTheDocument()
    expect(
      screen.queryByText(i18n.t('sync.healthModal.problems.ready')),
    ).not.toBeInTheDocument()
  })

  it('does not present the pending health check as a healthy result', async () => {
    let resolveHealth: (value: typeof HEALTHY_SYSTEM_HEALTH) => void = () => undefined
    bridge.diagnostics.getSystemHealth.mockReturnValueOnce(
      new Promise<typeof HEALTHY_SYSTEM_HEALTH>((resolve) => {
        resolveHealth = resolve
      }),
    )

    renderHealthModal()

    expect(
      await screen.findByText(i18n.t('tillHealth.states.loading.detail')),
    ).toBeInTheDocument()
    expect(
      screen.queryByText(i18n.t('tillHealth.states.ok.title')),
    ).not.toBeInTheDocument()
    expect(
      screen.queryByText(i18n.t('sync.healthModal.problems.ready')),
    ).not.toBeInTheDocument()

    await act(async () => resolveHealth(HEALTHY_SYSTEM_HEALTH))
    expect(
      await screen.findByText(i18n.t('tillHealth.states.ok.title')),
    ).toBeInTheDocument()
  })

  // 25/11/2026: until the first check had answered, the window's title read "The check did not
  // complete" in the warning colour, right above "The till is checking now.", and the heart
  // carried the attention colour with the same words. Nothing had failed: the check was running.
  it('calls the first check a check in progress on the window, the heart and the settings row', async () => {
    let resolveHealth: (value: typeof HEALTHY_SYSTEM_HEALTH) => void = () => undefined
    bridge.diagnostics.getSystemHealth.mockReturnValueOnce(
      new Promise<typeof HEALTHY_SYSTEM_HEALTH>((resolve) => {
        resolveHealth = resolve
      }),
    )
    const onHealthState = vi.fn()
    render(
      <I18nextProvider i18n={i18n}>
        <SyncStatusIndicator showDetails onHealthState={onHealthState} />
      </I18nextProvider>,
    )
    const heart = () => document.querySelector<HTMLElement>('[data-heart-tone]')
    const checking = i18n.t('tillHealth.states.loading.title')

    const title = await screen.findByRole('heading', { name: checking })
    expect(checking).toBe('Check in progress')
    expect(title).toHaveAttribute('data-health-tone', 'neutral')
    expect(screen.queryByText(i18n.t('tillHealth.states.stale.title'))).not.toBeInTheDocument()
    expect(screen.getByText(i18n.t('tillHealth.states.loading.detail'))).toBeInTheDocument()
    expect(heart()).toHaveAttribute('data-heart-tone', 'checking')
    expect(heart()?.querySelector('.till-health-glow')).toBeNull()
    expect(heart()).toHaveAttribute('data-health-tone', 'neutral')
    expect(heart()).toHaveAttribute('aria-label', `${i18n.t('tillHealth.title')} · ${checking}`)
    // What the settings row shows comes from here.
    expect(onHealthState).toHaveBeenLastCalledWith('loading')

    await act(async () => resolveHealth(HEALTHY_SYSTEM_HEALTH))
    expect(
      await screen.findByRole('heading', { name: i18n.t('tillHealth.states.ok.title') }),
    ).toHaveAttribute('data-health-tone', 'ok')
    expect(heart()).toHaveAttribute('data-heart-tone', 'healthy')
    expect(heart()?.querySelector('.till-health-glow')).toBeNull()
    // The state is reported from an effect, which can run after the heading is already on screen.
    await waitFor(() => expect(onHealthState).toHaveBeenLastCalledWith('ok'))
  })

  it('keeps "the check did not complete" for a first check that failed', async () => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
    bridge.diagnostics.getSystemHealth.mockRejectedValueOnce(
      new Error('diagnostic transport unavailable'),
    )
    const onHealthState = vi.fn()
    render(
      <I18nextProvider i18n={i18n}>
        <SyncStatusIndicator showDetails onHealthState={onHealthState} />
      </I18nextProvider>,
    )

    const title = await screen.findByRole('heading', { name: i18n.t('tillHealth.states.stale.title') })
    expect(title).toHaveAttribute('data-health-tone', 'warn')
    expect(screen.getByText(i18n.t('tillHealth.states.unavailable.detail'))).toBeInTheDocument()
    expect(screen.queryByText(i18n.t('tillHealth.states.loading.title'))).not.toBeInTheDocument()
    expect(document.querySelector('[data-heart-tone]')).toHaveAttribute('data-heart-tone', 'attention')
    expect(document.querySelector('[data-heart-tone="attention"] .till-health-glow')).toBeInTheDocument()
    // Reported from an effect: on a loaded runner the heading was found before this call (seen once, 11/12).
    await waitFor(() => expect(onHealthState).toHaveBeenLastCalledWith('stale'))
  })

  it('ages retained health data to stale and returns it to ready after a fresh refresh', async () => {
    vi.useFakeTimers()
    vi.setSystemTime(new Date('2026-01-13T14:00:00.000Z'))
    renderHealthModal()
    await settleFakeTimerWork()

    expect(
      screen.getByText(i18n.t('tillHealth.states.ok.title')),
    ).toBeInTheDocument()
    expect(
      screen.queryByText(/information below is from/i),
    ).not.toBeInTheDocument()

    await act(async () => {
      await vi.advanceTimersByTimeAsync(HEALTH_FRESHNESS_THRESHOLD_MS)
    })
    expect(
      screen.queryByText(/information below is from/i),
    ).not.toBeInTheDocument()

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1)
    })
    expect(
      screen.getByText(/information below is from/i),
    ).toBeInTheDocument()
    expect(screen.queryByText(i18n.t('tillHealth.states.ok.title'))).not.toBeInTheDocument()

    fireEvent.click(
      screen.getByRole('button', {
        name: i18n.t('tillHealth.action.recheck'),
      }),
    )
    await settleFakeTimerWork()

    expect(
      screen.queryByText(/information below is from/i),
    ).not.toBeInTheDocument()
    expect(
      screen.getByText(i18n.t('tillHealth.states.ok.title')),
    ).toBeInTheDocument()
  })

  it('maps an unknown backend queue status to a localized safe label', async () => {
    const rawStatus = 'vendor_internal_backoff'
    queueBridge.listItems.mockResolvedValue([
      queueItem({ status: rawStatus, errorMessage: 'Queue processing failed' }),
    ])
    renderHealthModal()

    await screen.findByText(i18n.t('tillHealth.states.ok.title')).catch(() => null)
    await openAdvanced()
    await screen.findByText(i18n.t('sync.healthModal.syncDetails'))

    expect(document.body).not.toHaveTextContent(rawStatus)
    expect(document.body).toHaveTextContent(i18n.t('tillHealth.status.unknown'))
  })

  it('does not expose raw backend error details to the operator', async () => {
    const sensitiveBackendError =
      'HTTP 500 Authorization: Bearer terminal-secret customer@example.test'
    queueBridge.listItems.mockResolvedValue([
      queueItem({ errorMessage: sensitiveBackendError }),
    ])
    renderHealthModal()

    await screen.findByText(i18n.t('tillHealth.states.support.title'))

    expect(document.body).not.toHaveTextContent(sensitiveBackendError)
    expect(document.body).toHaveTextContent(i18n.t('tillHealth.states.support.title'))
  })

  it('never exposes raw terminal, branch, organization, or incident UUIDs in the Health Status dialog', async () => {
    const rawIds = {
      terminalId: '11111111-1111-4111-8111-111111111111',
      branchId: '22222222-2222-4222-8222-222222222222',
      organizationId: '33333333-3333-4333-8333-333333333333',
      incidentId: '44444444-4444-4444-8444-444444444444',
    }
    bridge.diagnostics.getSystemHealth.mockResolvedValueOnce({
      ...HEALTHY_SYSTEM_HEALTH,
      terminalContext: {
        terminalId: rawIds.terminalId,
        branchId: rawIds.branchId,
        organizationId: rawIds.organizationId,
      },
    })
    bridge.diagnostics.sendRemoteIncident.mockResolvedValueOnce({
      success: true,
      incidentId: rawIds.incidentId,
    })
    renderHealthModal()

    const dialog = await screen.findByRole('dialog', {
      name: i18n.t('tillHealth.title'),
    })
    await openSupport()
    fireEvent.click(
      await within(dialog).findByRole('button', {
        name: i18n.t('tillHealth.report.new'),
      }),
    )
    await waitFor(() => {
      expect(bridge.diagnostics.sendRemoteIncident).toHaveBeenCalledTimes(1)
    })
    await openAdvanced()
    for (const rawId of Object.values(rawIds)) {
      expect(staffOnly(dialog)).not.toHaveTextContent(rawId)
    }
    expect(dialog).toHaveTextContent(rawIds.terminalId)
  })

  it('queues only redacted diagnostics while offline from the operator Health Status dialog', async () => {
    bridge.sync.getStatus.mockResolvedValue({ ...HEALTHY_SYNC_STATUS, isOnline: false })
    bridge.diagnostics.getSystemHealth.mockResolvedValue({ ...HEALTHY_SYSTEM_HEALTH, isOnline: false })
    bridge.diagnostics.sendRemoteIncident.mockResolvedValueOnce({
      success: false, localPrepared: true, deliveryState: 'waiting', path: 'C:/till/report.zip',
    })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.offline.title'))
    await openSupport()


    fireEvent.click(
      await screen.findByRole('button', {
        name: i18n.t('tillHealth.report.new'),
      }),
    )

    await waitFor(() => {
      expect(bridge.diagnostics.sendRemoteIncident).toHaveBeenCalledWith({
        includeLogs: true,
        redactSensitive: true,
        // What the operator saw, for the bundle's health_view.json.
        healthView: expect.objectContaining({
          format: 'thesmall-pos-health-view-v1',
          platform: 'windows',
          source: 'health_modal',
          availability: 'ready',
          state: 'attention',
          primaryAction: 'waitForConnection',
          escalated: false,
        }),
      })
    })
    expect(await screen.findByText(i18n.t('tillHealth.report.waiting'), { selector: '[role="status"]' })).toBeInTheDocument()
    expect(bridge.diagnostics.export).not.toHaveBeenCalled()
  })

  it('the export carries the incoming-order alert’s missed / escalated entries for support', async () => {
    const missed = {
      at: '2026-09-30T14:18:03.000Z',
      event: 'missed',
      orderId: 'ef-1',
      orderNumber: '4545',
      platform: 'efood',
      view: 'dashboard',
      waitedMs: 31_000,
      pendingCount: 1,
      audioEnabled: true,
      overlayShown: false,
      escalated: true,
    }
    window.localStorage.setItem(
      'pos-incoming-order-alert-log',
      JSON.stringify([{ ...missed, event: 'alerting', waitedMs: 0 }, missed]),
    )
    try {
      bridge.sync.getStatus.mockResolvedValue({ ...HEALTHY_SYNC_STATUS, isOnline: false })
    bridge.diagnostics.getSystemHealth.mockResolvedValue({ ...HEALTHY_SYSTEM_HEALTH, isOnline: false })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.offline.title'))
    await openSupport()

      fireEvent.click(
        await screen.findByRole('button', {
          name: i18n.t('tillHealth.report.new'),
        }),
      )

      await waitFor(() => {
        expect(bridge.diagnostics.sendRemoteIncident).toHaveBeenCalledWith(
          expect.objectContaining({
            healthView: expect.objectContaining({
              format: 'thesmall-pos-health-view-v1',
              incomingOrderAlerts: {
                format: 'pos-incoming-order-alert-log-v1',
                counts: { missed: 1, escalated: 0, render_error: 0 },
                entries: [missed],
              },
            }),
          }),
        )
      })
    } finally {
      window.localStorage.removeItem('pos-incoming-order-alert-log')
    }
  })

  it.each([
    [
      'failed financial items',
      () => bridge.sync.getFailedFinancialItems.mockRejectedValueOnce(new Error('financial sidecar failed')),
    ],
    [
      'financial integrity',
      () => bridge.sync.validateFinancialIntegrity.mockRejectedValueOnce(new Error('integrity sidecar failed')),
    ],
    [
      'recovery queue items',
      () => queueBridge.listItems.mockRejectedValueOnce(new Error('queue sidecar failed')),
    ],
  ])('shows unavailable when the first %s check fails', async (_name, rejectAncillaryCall) => {
    vi.spyOn(console, 'error').mockImplementation(() => undefined)
    rejectAncillaryCall()
    renderHealthModal()

    // The stale title also shows while the first read is running; the
    // unavailable detail appears only once that read has failed.
    expect(
      await screen.findByText(i18n.t('tillHealth.states.unavailable.detail')),
    ).toBeInTheDocument()
    expect(screen.getByText(i18n.t('tillHealth.states.stale.title'))).toBeInTheDocument()
    expect(
      screen.queryByText(i18n.t('tillHealth.states.ok.title')),
    ).not.toBeInTheDocument()
    expect(screen.getAllByRole('button', { name: i18n.t('tillHealth.action.recheck') }).length).toBeGreaterThan(0)
  })

  it('keeps the heart healthy with no printer, failed receipts, stale probes and old queued jobs', async () => {
    bridge.diagnostics.getSystemHealth.mockResolvedValue({
      ...HEALTHY_SYSTEM_HEALTH,
      printerStatus: {
        configured: false, profileCount: 0, defaultProfile: null,
        recentJobs: Array.from({ length: 3 }, () => ({ status: 'failed' })),
        pendingJobs: { count: 2, oldestCreatedAt: '2025-01-01T00:00:00Z' },
        brandRecovery: [{ code: 'printer.brand_probe_unanswered', observedAt: new Date().toISOString() }],
      },
    })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.ok.title'))
    expect(screen.getByTestId('health-service-printer')).toHaveTextContent(i18n.t('tillHealth.status.not_configured'))
    expect(screen.queryByTestId('till-health-card')).not.toBeInTheDocument()
    expect(document.querySelector('[data-heart-tone]')).toHaveAttribute('data-heart-tone', 'healthy')
  })

  it('keeps setup history quiet but shows a new hardware fault once a printer is configured', async () => {
    const printer = { ...HEALTHY_SYSTEM_HEALTH.printerStatus, recentJobs: [{ status: 'failed', noPrinterProfile: true }] }
    bridge.diagnostics.getSystemHealth.mockResolvedValueOnce({ ...HEALTHY_SYSTEM_HEALTH, printerStatus: printer })
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.ok.title'))
    expect(screen.queryByTestId('till-health-card')).not.toBeInTheDocument()
    bridge.diagnostics.getSystemHealth.mockResolvedValueOnce({
      ...HEALTHY_SYSTEM_HEALTH, printerStatus: { ...printer, recentJobs: [...printer.recentJobs, { status: 'failed' }] },
    })
    fireEvent.click(screen.getByRole('button', { name: i18n.t('tillHealth.action.recheck') }))
    expect(await screen.findByText(i18n.t('tillHealth.families.printer.title'))).toBeVisible()
    expect(screen.getByRole('button', { name: i18n.t('tillHealth.action.printer') })).toBeEnabled()
  })

  it('keeps a printer setup note on its own row without changing the overall state', async () => {
    bridge.diagnostics.getSystemHealth.mockResolvedValueOnce({
      ...HEALTHY_SYSTEM_HEALTH,
      printerStatus: {
        configured: false,
        profileCount: 0,
        defaultProfile: null,
        recentJobs: [],
      },
    })
    renderHealthModal()

    await screen.findByText(i18n.t('tillHealth.status.not_configured'))
    expect(screen.getByText(i18n.t('tillHealth.states.ok.title'))).toBeInTheDocument()
    expect(screen.queryByTestId('till-health-card')).not.toBeInTheDocument()
  })

  it('offers a recheck without a repair entry for an offline terminal with no blocked changes', async () => {
    bridge.sync.getStatus.mockResolvedValue({...HEALTHY_SYNC_STATUS, isOnline:false})
    bridge.diagnostics.getSystemHealth.mockResolvedValue({...HEALTHY_SYSTEM_HEALTH,isOnline:false})
    renderHealthModal()
    await screen.findByText(i18n.t('tillHealth.states.offline.title'))
    expect(screen.getByRole('button',{name:i18n.t('tillHealth.action.recheck')})).toBeInTheDocument()
    expect(screen.queryByRole('button',{name:i18n.t('sync.dashboard.openRecovery')})).not.toBeInTheDocument()
    expect(screen.queryByRole('heading',{name:i18n.t('sync.healthModal.advanced.title')})).not.toBeInTheDocument()
  })

  it('announces the current transport and sync-health state from the collapsed launcher', async () => {
    renderIndicator()

    expect(
      await screen.findByRole('button', {
        name: `${i18n.t('tillHealth.title')} · ${i18n.t('tillHealth.states.ok.title')}`,
      }),
    ).toBeInTheDocument()
  })

  it('never sends a raw parity backend error to the operator toast', async () => {
    const rawBackendError =
      'HTTP 500 Authorization: Bearer retry-secret customer@example.test'
    bridge.sync.getStatus.mockResolvedValue({
      ...HEALTHY_SYNC_STATUS,
      isOnline: false,
    })
    runParitySyncCycle.mockResolvedValueOnce({
      paritySyncStatus: {
        status: 'failed',
        trigger: 'manual',
        error: rawBackendError,
      },
      queueStatus: { pending: 0, failed: 1, conflicts: 0, total: 1 },
    })
    renderHealthModal()
    await openSupport()
    screen.getByText(i18n.t('tillHealth.support.tools')).closest('details')!.open = true
    fireEvent.click(
      await screen.findByRole('button', {
        name: i18n.t('sync.actions.retry'),
      }),
    )
    await waitFor(() => {
      expect(toast.error).toHaveBeenCalled()
    })

    expect(toast.error.mock.calls.flat().join(' ')).not.toContain(rawBackendError)
  })

  it('formats the next retry timestamp with the active POS locale', async () => {
    const retryAt = new Date(Date.now() + 60_000).toISOString()
    const originalToLocaleString = Date.prototype.toLocaleString
    vi.spyOn(Date.prototype, 'toLocaleString').mockImplementation(function (
      this: Date,
      locales?: Intl.LocalesArgument,
      options?: Intl.DateTimeFormatOptions,
    ) {
      if (locales === undefined) return 'DEFAULT-LOCALE-DATE'
      return originalToLocaleString.call(this, locales, options)
    })
    await act(async () => {
      await i18n.changeLanguage('el')
    })
    queueBridge.listItems.mockResolvedValue([
      queueItem({ status: 'pending', nextRetryAt: retryAt }),
    ])
    renderHealthModal()

    await openAdvanced()
    await screen.findByText(i18n.t('sync.healthModal.failure.nextRetryValue', {value: ''}).trim(), { exact: false })

    // Greek shows a 24-hour clock (audit 25/11/2026), never «π.μ./μ.μ.».
    const expectedGreekDateTime = normalized(new Date(retryAt).toLocaleString('el-GR', { hour12: false }))
    const renderedText = normalized(document.body.textContent)
    expect(renderedText).not.toContain('DEFAULT-LOCALE-DATE')
    expect(renderedText).toContain(expectedGreekDateTime)
  })
})
