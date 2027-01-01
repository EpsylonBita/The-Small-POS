import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import i18next from 'i18next'
import { I18nextProvider } from 'react-i18next'
import { afterEach, describe, expect, it, vi } from 'vitest'
import en from '../../../../locales/en.json'
import type {
  RepairAttachmentSnapshot,
  RepairConflictSnapshot,
  RepairListItemSnapshot,
  RepairWorkspaceSnapshot,
} from '../contracts'
import { formatRepairMoney, RepairsShell } from '../RepairsShell'

const messaging = vi.hoisted(() => ({ assignment: 1 as number | null }))
vi.mock('../../../services/store-acquisitions', () => ({
  useCustomerMessagingAssignment: () => messaging.assignment,
  currentCustomerMessagingAssignment: () => messaging.assignment,
}))

const repairs: RepairListItemSnapshot[] = [
  {
    id: '11111111-1111-4111-8111-111111111111',
    displayNumber: 'R-ATH-26-000001',
    aliases: ['R-OFF-A1B2-000001'],
    status: 'ready',
    priority: 'high',
    intakeMode: 'standard',
    safeDeviceLabel: 'Apple iPhone 15',
    dueAt: '2026-08-20T10:00:00.000Z',
    readyAt: '2026-08-21T10:00:00.000Z',
    authoritativeVersion: 4,
    optimisticVersion: 5,
    syncState: 'queued',
    createdAt: '2026-08-19T10:00:00.000Z',
    updatedAt: '2026-08-21T10:00:00.000Z',
  },
]

const workspace: RepairWorkspaceSnapshot = {
  scopeToken: 'opaque-scope-token',
  source: 'authoritative_with_local_changes',
  repair: {
    id: repairs[0].id,
    displayNumber: repairs[0].displayNumber,
    status: 'ready',
    priority: 'high',
    title: 'Screen replacement',
    intakeMode: 'standard',
    isAnonymous: false,
    assignedStaffId: null,
    dueAt: repairs[0].dueAt,
    completedAt: null,
    deliveredAt: null,
    version: 5,
    createdAt: repairs[0].createdAt,
    updatedAt: repairs[0].updatedAt,
    customerId: '22222222-2222-4222-8222-222222222222',
    customerDeviceId: '33333333-3333-4333-8333-333333333333',
    intakeNotes: 'Cracked display',
    diagnosis: 'Display assembly damaged',
    currency: 'EUR',
    reopenedFromRepairId: null,
  },
  aliases: repairs[0].aliases,
  customer: { id: '22222222-2222-4222-8222-222222222222', displayName: 'Alex Customer' },
  device: {
    id: '33333333-3333-4333-8333-333333333333',
    label: 'Work phone',
    deviceType: 'phone',
    manufacturer: 'Apple',
    model: 'iPhone 15',
    variant: null,
    storageCapacity: '128 GB',
    color: 'Black',
    serialMasked: '••••1234',
    imeiMasked: '••••5678',
    createdAt: '2026-08-19T10:00:00.000Z',
    updatedAt: '2026-08-19T10:00:00.000Z',
  },
  lines: [],
  timeline: [],
  estimates: [],
  estimateLines: [],
  approvals: [],
  capabilities: {
    read: true,
    create: true,
    update: true,
    assign: true,
    approve: true,
    overrideApproval: false,
    planParts: true,
    consumeParts: false,
    transfer: false,
    cancel: false,
    manageAttachments: true,
    collectPayments: false,
    refundPayments: false,
    fiscalize: false,
    overrideDeliveryBalance: false,
  },
  allowedTransitions: ['delivered'],
  pendingChanges: [{ kind: 'transition_status', occurredAt: '2026-08-21T10:00:00.000Z' }],
  syncState: 'queued',
  needsRefetch: false,
}

const attachments: RepairAttachmentSnapshot[] = [{
  id: '44444444-4444-4444-8444-444444444444',
  attachmentType: 'diagnostic',
  retentionState: 'active',
  mimeType: 'image/jpeg',
  byteSize: 8_192,
  createdAt: '2026-08-19T10:00:00.000Z',
}]

const conflicts: RepairConflictSnapshot[] = [{
  conflictId: '55555555-5555-4555-8555-555555555555',
  repairId: repairs[0].id,
  expectedVersion: 4,
  currentVersion: 5,
  displayNumber: repairs[0].displayNumber,
  status: 'ready',
  updatedAt: '2026-08-21T10:00:00.000Z',
  allowedTransitions: ['delivered'],
  createdAt: '2026-08-21T10:00:00.000Z',
}]

afterEach(() => { cleanup(); messaging.assignment = 1 })

function renderShell(overrides: Partial<React.ComponentProps<typeof RepairsShell>> = {}) {
  const instance = i18next.createInstance()
  void instance.init({ lng: 'en', resources: { en: { translation: en } } })
  return render(
    <I18nextProvider i18n={instance}>
      <RepairsShell
        repairs={repairs}
        workspace={workspace}
        attachments={attachments}
        conflicts={conflicts}
        isLoading={false}
        isOffline
        quickServiceEnabled
        notificationState="queued_after_sync"
        onRefresh={vi.fn()}
        onSelectRepair={vi.fn()}
        onNewRepair={vi.fn()}
        onQuickService={vi.fn()}
        onResolveConflict={vi.fn()}
        {...overrides}
      />
    </I18nextProvider>,
  )
}

describe('RepairsShell', () => {
  const guide = {
    guided: true,
    onLater: vi.fn(),
    onExecuteCommand: vi.fn().mockResolvedValue(undefined),
    onStagePhoto: vi.fn(),
    isOffline: false,
    hasActiveShift: true,
    connectivity: 'online' as const,
    conflicts: [],
  }

  it('searches parts and labour together and adds one catalog line without consuming stock', async () => {
    const execute = vi.fn().mockResolvedValue(undefined)
    const onCatalogSearch = vi.fn().mockImplementation(async (kind: string) => [{
      key: kind, kind, nameSnapshot: kind === 'part' ? 'A54 Screen' : 'Labour A54',
      unitPriceSnapshot: kind === 'part' ? 80 : 20, skuSnapshot: 'A54', description: null,
      unitCostSnapshot: null, retailProductId: kind === 'part' ? repairs[0].id : null,
      retailVariantId: null, serviceId: null, vatRateSnapshot: 0,
    }])
    renderShell({ ...guide, onExecuteCommand: execute, onCatalogSearch,
      workspace: { ...workspace, repair: { ...workspace.repair, status: 'diagnosing' }, allowedTransitions: ['waiting_customer_approval'] } })
    const input = screen.getByRole('searchbox')
    fireEvent.change(input, { target: { value: 'A54' } })
    fireEvent.keyDown(input, { key: 'Enter' })
    const add = await screen.findByRole('button', { name: `${en.repairs.actions.planLine} · A54 Screen` })
    expect(screen.getByText('Labour A54')).toBeVisible()
    expect(onCatalogSearch).toHaveBeenCalledWith('part', 'A54')
    expect(onCatalogSearch).toHaveBeenCalledWith('labour', 'A54')
    fireEvent.click(add)
    await waitFor(() => expect(screen.queryByText('Labour A54')).not.toBeInTheDocument())
    expect(execute).toHaveBeenCalledTimes(1)
    expect(execute).toHaveBeenCalledWith({
      command: 'plan_line',
      payload: expect.objectContaining({ line_type: 'part', quantity: '1', unit_price_snapshot: '80',
        retail_product_id: repairs[0].id, vat_rate_snapshot: '0' }),
    })
  })

  it('keeps diagnosis prominent, print actions separated and Later in the header', () => {
    renderShell({ ...guide, onPrintRepair: vi.fn(), workspace: {
      ...workspace, repair: { ...workspace.repair, status: 'received' }, allowedTransitions: ['diagnosing'],
    } })
    const panel = screen.getByTestId('repair-guide')
    const diagnose = within(panel).getByRole('button', { name: en.repairs.guide.diagnose })
    const intake = within(panel).getByRole('button', { name: en.repairs.actions.printIntake })
    const label = within(panel).getByRole('button', { name: en.repairs.actions.printLabel })
    const later = screen.getByRole('button', { name: en.repairs.guide.later })
    expect(diagnose).toHaveClass('min-h-12')
    expect(intake.parentElement).toHaveClass('flex-wrap', 'gap-3')
    expect(intake.parentElement).toBe(label.parentElement)
    expect(later.closest('header')).not.toBeNull()
    for (const action of [intake, label, later]) {
      expect(action).toBeVisible()
      expect(action).toHaveClass('min-h-11', 'text-sm')
    }
  })

  it('guides a received repair through assignment and diagnosis and preserves the full workspace', async () => {
    const staffId = '77777777-7777-4777-8777-777777777777'
    const execute = vi.fn().mockResolvedValue(undefined)
    renderShell({ ...guide, currentStaffId: staffId, onExecuteCommand: execute,
      workspace: { ...workspace, repair: { ...workspace.repair, status: 'received' }, allowedTransitions: ['diagnosing'] },
    })
    expect(screen.queryByRole('tablist')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'All actions' }))
    expect(screen.getAllByRole('tab')).toHaveLength(8)
    fireEvent.click(screen.getByRole('button', { name: 'Back to guide' }))
    fireEvent.click(screen.getByRole('button', { name: 'Assign to me and start diagnosis' }))
    await waitFor(() => expect(execute).toHaveBeenCalledTimes(2))
    expect(execute).toHaveBeenNthCalledWith(1, { command: 'assign_repair', payload: { assigned_staff_id: staffId } })
    expect(execute).toHaveBeenNthCalledWith(2, expect.objectContaining({ payload: expect.objectContaining({ target_status: 'diagnosing' }) }))
  })

  it('opens the exact pending estimate even when the status is diagnosing, without another quote', async () => {
    const execute = vi.fn().mockResolvedValue(undefined)
    const estimateId = '66666666-6666-4666-8666-666666666666'
    renderShell({ ...guide, onExecuteCommand: execute, workspace: {
      ...workspace,
      repair: { ...workspace.repair, status: 'diagnosing' },
      estimates: [{ id: estimateId, version: 2, supersedesEstimateId: null, currency: 'EUR', subtotalAmount: 100,
        discountAmount: 0, taxAmount: 0, totalAmount: 100, validUntil: null, note: 'Samsung Galaxy A54',
        aggregateVersion: 6, issuedAt: workspace.repair.updatedAt, createdAt: workspace.repair.updatedAt }],
    } })
    expect(screen.getByTestId('repair-guide')).toHaveAttribute('data-step', 'approval')
    expect(screen.getByText('€100.00')).toBeVisible()
    expect(screen.queryByRole('button', { name: en.repairs.actions.createEstimate })).not.toBeInTheDocument()
    const approve = screen.getByRole('button', { name: en.repairs.guide.approve })
    expect(approve).toHaveClass('min-h-12')
    expect(approve.parentElement).toHaveClass('gap-3', 'items-center')
    expect(screen.getByRole('button', { name: en.repairs.actions.recordRejection })).toHaveClass('min-h-11')
    fireEvent.click(approve)
    await waitFor(() => expect(execute).toHaveBeenCalledWith({
      command: 'record_approval',
      payload: expect.objectContaining({ estimate_id: estimateId, decision: 'accepted', decision_source: 'in_person' }),
    }))
  })

  it('stops on a failed quality note, then saves a successful note just once on a status retry', async () => {
    const execute = vi.fn().mockRejectedValueOnce(new Error('REPAIR_INVALID_STATE'))
      .mockResolvedValueOnce(undefined).mockRejectedValueOnce(new Error('REPAIR_INVALID_STATE')).mockResolvedValue(undefined)
    renderShell({ ...guide, onExecuteCommand: execute, workspace: {
      ...workspace, repair: { ...workspace.repair, status: 'quality_check' }, allowedTransitions: ['ready', 'repairing'],
    } })
    expect(screen.getByRole('button', { name: en.repairs.guide.rework })).toBeDisabled()
    fireEvent.change(screen.getByRole('textbox'), { target: { value: 'Touch OK' } })
    const ready = screen.getByRole('button', { name: en.repairs.guide.ready })
    fireEvent.click(ready)
    expect(await screen.findByRole('alert')).toBeVisible()
    expect(execute).toHaveBeenCalledTimes(1)
    fireEvent.click(ready)
    await waitFor(() => expect(execute).toHaveBeenCalledTimes(3))
    fireEvent.click(ready)
    await waitFor(() => expect(execute).toHaveBeenCalledTimes(4))
    expect(execute.mock.calls.map(([command]) => command.command)).toEqual(['add_note', 'add_note', 'transition_status', 'transition_status'])
  })

  it('uses the existing payment panel directly for a ready ticket and never records a payment on open', async () => {
    const moneyService = {
      getSettlement: vi.fn().mockResolvedValue(null), createOrRefreshSettlement: vi.fn(),
      recordPayment: vi.fn(), recordRefund: vi.fn(), fiscalize: vi.fn(), deliver: vi.fn(),
    }
    renderShell({ ...guide, moneyService })
    expect(screen.getByTestId('repair-guide')).toHaveAttribute('data-step', 'payments')
    expect(await screen.findByRole('region', { name: 'Repair payments' })).toBeVisible()
    expect(moneyService.recordPayment).not.toHaveBeenCalled()
    expect(moneyService.deliver).not.toHaveBeenCalled()
  })

  it('shows a short reference in the queue and workspace and finds the repair by either reference', () => {
    const displayNumber = 'R-BR1796262383-26-000002'
    const aliases = ['R-OFF-A1B2-000002']
    renderShell({
      repairs: [{ ...repairs[0], displayNumber, aliases, safeDeviceLabel: 'Serial ABC1234' }],
      workspace: { ...workspace, repair: { ...workspace.repair, displayNumber }, aliases },
      conflicts: [],
    })

    expect(screen.getAllByRole('heading', { level: 1 })).toHaveLength(1)
    expect(screen.getByRole('heading', { level: 1, name: 'Repairs' })).toBeVisible()
    const search = screen.getByRole('searchbox', { name: 'Search repairs' })
    expect(screen.getAllByText('#2')).toHaveLength(2)
    expect(screen.queryByText(displayNumber)).not.toBeInTheDocument()
    expect(screen.queryByText(aliases[0])).not.toBeInTheDocument()
    expect(screen.queryByText(repairs[0].id)).not.toBeInTheDocument()
    for (const term of ['#2', '2', '1234', displayNumber, aliases[0]]) {
      fireEvent.change(search, { target: { value: term } })
      expect(screen.getByRole('button', { name: /#2/ })).toBeVisible()
    }
    fireEvent.change(search, { target: { value: '#22' } })
    expect(screen.queryByRole('button', { name: /#2/ })).not.toBeInTheDocument()
  })

  it('shows the known technician from the refreshed queue while the workspace catches up', () => {
    const assignedStaffId = '77777777-7777-4777-8777-777777777777'
    // The queue row was refreshed to the workspace's version (or later): its technician is current.
    renderShell({
      repairs: [{ ...repairs[0], assignedStaffId, authoritativeVersion: workspace.repair.version }],
      workspace,
      staffNames: { [assignedStaffId]: 'Myrto' },
    })
    expect(screen.getAllByText('Myrto')).toHaveLength(2)
    expect(screen.queryByText(assignedStaffId)).not.toBeInTheDocument()
  })

  it('keeps the workspace technician when the queue row is older than the workspace', () => {
    const assignedStaffId = '77777777-7777-4777-8777-777777777777'
    renderShell({
      repairs: [{ ...repairs[0], assignedStaffId, authoritativeVersion: workspace.repair.version - 1 }],
      workspace,
      staffNames: { [assignedStaffId]: 'Myrto' },
    })
    // The queue card shows its own row; the open workspace keeps its newer (unassigned) value.
    expect(screen.getAllByText('Myrto')).toHaveLength(1)
  })

  it('hides communication without an assignment and skips it in keyboard navigation', () => {
    messaging.assignment = null
    renderShell()
    expect(screen.queryByRole('tab', { name: 'Communication' })).not.toBeInTheDocument()
    expect(screen.queryByText(/No customer notification/)).not.toBeInTheDocument()
    fireEvent.keyDown(screen.getAllByRole('tab')[0], { key: 'End' })
    expect(screen.getByRole('tab', { name: 'Payments' })).toHaveAttribute('aria-selected', 'true')
  })

  it('exposes all eight tabs with arrow-key navigation', () => {
    renderShell()
    const tabs = screen.getAllByRole('tab')
    expect(tabs).toHaveLength(8)
    expect(tabs[0]).toHaveAttribute('aria-selected', 'true')

    tabs[0].focus()
    fireEvent.keyDown(tabs[0], { key: 'ArrowRight' })
    expect(screen.getByRole('tab', { name: 'Diagnosis' })).toHaveAttribute('aria-selected', 'true')
    expect(screen.getByRole('tabpanel', { name: 'Diagnosis' })).toBeVisible()
  })

  it('keeps unsafe integrations visibly locked and reports offline-ready honestly', () => {
    renderShell()
    expect(screen.getByRole('status')).toHaveTextContent('Ready status is queued for sync.')
    expect(screen.getByRole('status')).toHaveTextContent('No customer notification has been sent yet.')

    fireEvent.click(screen.getByRole('tab', { name: 'Parts & labour' }))
    expect(screen.getByText(/catalog lookup remains locked/i)).toBeVisible()

    fireEvent.click(screen.getByRole('tab', { name: 'Photos' }))
    expect(screen.getByRole('button', { name: /open attachment/i })).toBeDisabled()
    expect(screen.getByText('image/jpeg')).toBeVisible()

    fireEvent.click(screen.getByRole('tab', { name: 'Payments' }))
    expect(screen.getByText(/payments require an online connection/i)).toBeVisible()

    fireEvent.click(screen.getByRole('tab', { name: 'Communication' }))
    expect(screen.getByText(/Messaging actions require an online connection/i)).toBeVisible()
  })

  it('opens an existing attachment only while online', () => {
    const onOpenAttachment = vi.fn()
    renderShell({ isOffline: false, connectivity: 'online', onOpenAttachment })

    fireEvent.click(screen.getByRole('tab', { name: 'Photos' }))
    fireEvent.click(screen.getByRole('button', { name: /open attachment/i }))

    expect(onOpenAttachment).toHaveBeenCalledWith(attachments[0].id)
    expect(screen.queryByText(/Opening existing attachments remains locked/i)).not.toBeInTheDocument()
  })

  it('offers only server acceptance or rebase for a visible conflict', () => {
    renderShell()
    const conflictRegion = screen.getByRole('region', { name: 'Sync conflicts' })
    expect(within(conflictRegion).getByText('#1')).toBeVisible()
    expect(within(conflictRegion).getByRole('button', { name: 'Use server version' })).toBeVisible()
    expect(within(conflictRegion).getByRole('button', { name: 'Rebase my changes' })).toBeVisible()
    expect(conflictRegion).not.toHaveTextContent(conflicts[0].conflictId)
  })

  it('connects canonical catalog lookup and the native non-fiscal print actions in the live workspace', async () => {
    const onPrintRepair = vi.fn().mockResolvedValue(undefined)
    const onCatalogSearch = vi.fn().mockResolvedValue([])
    renderShell({
      isOffline: false,
      connectivity: 'online',
      hasActiveShift: true,
      onExecuteCommand: vi.fn().mockResolvedValue(undefined),
      onStagePhoto: vi.fn().mockResolvedValue(undefined),
      onCatalogSearch,
      onCatalogBarcodeLookup: vi.fn().mockResolvedValue(null),
      onPrintRepair,
    })

    fireEvent.click(screen.getByRole('button', { name: 'Print intake' }))
    await waitFor(() => expect(onPrintRepair).toHaveBeenCalledWith('repair_intake'))
    fireEvent.click(screen.getByRole('button', { name: 'Print label' }))
    await waitFor(() => expect(onPrintRepair).toHaveBeenCalledWith('repair_label'))

    fireEvent.click(screen.getByRole('tab', { name: 'Parts & labour' }))
    expect(screen.getByRole('searchbox', { name: 'Catalog search' })).toBeEnabled()
    expect(screen.queryByText(/catalog lookup remains locked/i)).not.toBeInTheDocument()
  })

  it('mounts the server-authoritative POS settlement surface for an accepted estimate', async () => {
    const orderId = '44444444-4444-4444-8444-444444444444'
    const moneyService = {
      getSettlement: vi.fn().mockResolvedValue({
        repair_id: repairs[0].id,
        currency: 'EUR',
        total_minor: 10000,
        paid_minor: 4000,
        refunded_minor: 0,
        balance_minor: 6000,
        orders: [{
          id: orderId, order_number: 'ORD-100', role: 'primary',
          fiscal_state: 'deferred', payment_status: 'partial', total_minor: 10000,
        }],
        payments: [{
          id: '33333333-3333-4333-8333-333333333333', order_id: orderId, payment_method: 'cash',
          amount_minor: 4000, refunded_minor: 0, refundable_minor: 4000,
          status: 'completed', created_at: '2026-08-21T10:00:00.000Z',
        }],
        adjustments: [],
        fiscal_commands: [],
      }),
      createOrRefreshSettlement: vi.fn(),
      recordPayment: vi.fn(),
      recordRefund: vi.fn(),
      fiscalize: vi.fn(),
      deliver: vi.fn(),
    }
    const acceptedWorkspace: RepairWorkspaceSnapshot = {
      ...workspace,
      repair: { ...workspace.repair, version: 8 },
      timeline: [{
        id: '88888888-8888-4888-8888-888888888888',
        aggregateVersion: 8,
        eventType: 'settlement_linked',
        repairLineId: null,
        movementId: null,
        occurredAt: '2026-08-21T10:00:00.000Z',
        createdAt: '2026-08-21T10:00:00.000Z',
      }],
      estimates: [{
        id: '66666666-6666-4666-8666-666666666666',
        version: 1,
        supersedesEstimateId: null,
        currency: 'EUR',
        subtotalAmount: 100,
        discountAmount: 0,
        taxAmount: 0,
        totalAmount: 100,
        validUntil: null,
        note: null,
        aggregateVersion: 6,
        issuedAt: '2026-08-21T09:00:00.000Z',
        createdAt: '2026-08-21T09:00:00.000Z',
      }],
      approvals: [{
        id: '77777777-7777-4777-8777-777777777777',
        estimateId: '66666666-6666-4666-8666-666666666666',
        estimateVersion: 1,
        decision: 'accepted',
        decisionSource: 'in_person',
        currency: 'EUR',
        approvedTotalAmount: 100,
        note: null,
        decidedAt: '2026-08-21T09:01:00.000Z',
        aggregateVersion: 7,
        createdAt: '2026-08-21T09:01:00.000Z',
      }],
      capabilities: {
        ...workspace.capabilities,
        collectPayments: true,
        refundPayments: true,
        fiscalize: true,
      },
    }
    renderShell({
      workspace: acceptedWorkspace,
      isOffline: false,
      connectivity: 'online',
      hasActiveShift: true,
      repairDepositSupported: true,
      moneyService,
      onMoneyBusyChange: vi.fn(),
      onAuthoritativeRefresh: vi.fn().mockResolvedValue(undefined),
    })

    fireEvent.click(screen.getByRole('tab', { name: 'Payments' }))

    expect(await screen.findByRole('region', { name: 'Repair payments' })).toBeVisible()
    expect(await screen.findByText('€60.00')).toBeVisible()
    expect(screen.queryByText(/create or update the payment record/i)).not.toBeInTheDocument()
    expect(moneyService.getSettlement).toHaveBeenCalledWith(repairs[0].id)
  })

  // Repair simulation #147 (03/12/2026): with Quick Service off the notice said intake stayed disabled until
  // valid settings existed, while «New repair» worked.
  // #154: the empty conflicts card took space from the workspace on a 1280×800 till.
  it('shows the conflicts card only when there is a conflict', () => {
    renderShell({ conflicts: [] })
    expect(screen.queryByRole('region', { name: en.repairs.panels.conflictsTitle })).not.toBeInTheDocument()
    cleanup()
    renderShell()
    expect(screen.getByRole('region', { name: en.repairs.panels.conflictsTitle })).toBeVisible()
  })

  // #157: every list read marks rows for a workspace reread; «Refresh required» stayed on every card.
  it('does not show the cache reread note on repair cards', () => {
    renderShell({ repairs: repairs.map((repair) => ({ ...repair, syncState: 'needs_refetch' as const })) })
    expect(screen.queryByText(new RegExp(en.repairs.sync.needs_refetch))).not.toBeInTheDocument()
    expect(screen.queryByRole('option', { name: en.repairs.sync.needs_refetch })).not.toBeInTheDocument()
  })

  // #155: amounts read «129.00 EUR».
  it('formats repair amounts in the till language and keeps sub-cent unit prices', () => {
    expect(formatRepairMoney(129, 'EUR', 'el').replace(/ /g, ' ')).toBe('129,00 €')
    expect(formatRepairMoney(12.3456, 'EUR', 'el', 4).replace(/ /g, ' ')).toBe('12,3456 €')
    expect(formatRepairMoney(40, 'EUR', 'el', 4).replace(/ /g, ' ')).toBe('40,00 €')
  })

  it('says Quick Service is off, not that the settings are missing', () => {
    renderShell({ quickServiceEnabled: false, canCreateRepair: true, hasActiveShift: true, isOffline: false })

    expect(screen.getByText(en.repairs.messages.quickServiceOff)).toBeVisible()
    expect(screen.queryByText(en.repairs.messages.settingsUnavailable)).not.toBeInTheDocument()
  })
})
