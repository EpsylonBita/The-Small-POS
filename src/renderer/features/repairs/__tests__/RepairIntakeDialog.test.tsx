import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import i18next from 'i18next'
import { I18nextProvider } from 'react-i18next'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

// founder 11/11/2026: exercise the same behavior with motion reduced and exits synchronous.
vi.mock('framer-motion', async (importOriginal) => {
  const actual = await importOriginal<typeof import('framer-motion')>();
  return {
    ...actual,
    useReducedMotion: () => true,
    AnimatePresence: ({ children }: { children: React.ReactNode }) => <>{children}</>,
  };
});

const messagingMocks = vi.hoisted(() => ({
  assignment: 1 as number | null,
  shift: null as string | null,
  shiftHistory: vi.fn(),
  history: vi.fn(),
  preference: vi.fn(),
}))

vi.mock('../../../services/store-acquisitions', () => ({
  currentCustomerMessagingAssignment: () => messagingMocks.assignment,
  useCustomerMessagingAssignment: () => messagingMocks.assignment,
}))

vi.mock('../../../contexts/shift-context', () => ({
  useOptionalShift: () => messagingMocks.shift
    ? { isShiftActive: true, activeShift: { staff_id: messagingMocks.shift, id: 'active' } }
    : null,
}))

vi.mock('../../customer-messaging/service', () => ({
  CustomerMessagingService: class {
    constructor(_bridge: unknown, private readonly staffId: string) {}
    history(id: string) { return messagingMocks.shiftHistory(this.staffId, id) }
  },
  customerMessagingService: {
    history: messagingMocks.history,
    preference: messagingMocks.preference,
  },
}))

import en from '../../../../locales/en.json'
import workflow from '../../../../locales/overlays/en.room-workflow-fixes.json'
import { emitCompatEvent } from '../../../../lib/event-bridge'
import type {
  RepairCustomerSnapshot,
  RepairDeviceSnapshot,
  RepairSettingsProjection,
} from '../contracts'
import { RepairIntakeDialog } from '../RepairIntakeDialog'

// The till's customer form is exercised by its own tests; here it only reports the customer it saved.
const addCustomerMock = vi.hoisted(() => ({ saved: { id: '66666666-6666-4666-8666-666666666666', name: 'Nikos New' } as Record<string, unknown> }))
vi.mock('../../../components/modals/AddCustomerModal', () => ({
  AddCustomerModal: ({ isOpen, onCustomerAdded, requireDeliveryAddress, mode }: {
    isOpen: boolean
    onCustomerAdded: (customer: unknown) => void
    requireDeliveryAddress?: boolean
    mode?: string
  }) => isOpen ? (
    <div data-testid="add-customer-form" data-require-address={String(requireDeliveryAddress)} data-mode={mode}>
      <button type="button" onClick={() => onCustomerAdded(addCustomerMock.saved)}>Save new customer</button>
    </div>
  ) : null,
}))

vi.mock('../../../components/ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ isOpen, children, title }: {
    isOpen: boolean
    children: React.ReactNode
    title?: string
  }) => isOpen ? <div role="dialog" aria-label={title}>{children}</div> : null,
}))

const customer: RepairCustomerSnapshot = {
  id: '11111111-1111-4111-8111-111111111111',
  displayName: 'Alex Customer',
}

const device: RepairDeviceSnapshot = {
  id: '22222222-2222-4222-8222-222222222222',
  label: 'Work phone',
  deviceType: 'phone',
  manufacturer: 'Apple',
  model: 'iPhone 15',
  variant: null,
  storageCapacity: null,
  color: null,
  serialMasked: '••••1234',
  imeiMasked: null,
  createdAt: '2026-08-27T08:00:00.000Z',
  updatedAt: '2026-08-27T08:00:00.000Z',
}

const secondCustomer: RepairCustomerSnapshot = {
  id: '33333333-3333-4333-8333-333333333333',
  displayName: 'Blair Customer',
}

const secondDevice: RepairDeviceSnapshot = {
  ...device,
  id: '44444444-4444-4444-8444-444444444444',
  label: 'Blair phone',
}

const phoneCategory = {
  id: 'aaaaaaaa-1111-4111-8111-111111111111', name: 'Phone', icon: 'mobile' as const,
  models: ['Model A'], fields: [{ label: 'IMEI', kind: 'imei' as const }, { label: 'Color', kind: 'color' as const }],
  issues: ['Broken display'],
}
const settings: RepairSettingsProjection = {
  intakeCategories: [phoneCategory],
  source: 'server',
  numberPrefix: 'R',
  currency: 'EUR',
  quickServiceEnabled: true,
  defaultPriority: 'normal',
  defaultSlaHours: 48,
  readyCollectionDays: 7,
  deliveryBalancePolicy: 'paid_or_override',
  repairDepositSupported: false,
  attachmentPolicy: { maxBytes: 5_000_000, allowedMimeTypes: ['image/jpeg'] },
  updatedAt: '2026-08-27T08:00:00.000Z',
}

const messagingWorkspace = {
  customerId: customer.id,
  operationalLocked: false,
  lockReason: null,
  permissions: { read: true, link: true, send: false, retry: false },
  preference: { decision: 'no_preference', channel: null },
  channels: [],
  preferenceTargets: [
    { connectionId: null, channel: 'sms', provider: null },
    {
      connectionId: '55555555-5555-4555-8555-555555555555',
      channel: 'whatsapp',
      provider: 'whatsapp_cloud',
    },
  ],
  linkTargets: [],
  messages: [],
  pagination: { nextCursor: null, hasMore: false },
}

function renderDialog(overrides: Partial<React.ComponentProps<typeof RepairIntakeDialog>> = {}) {
  const instance = i18next.createInstance()
  void instance.init({ lng: 'en', resources: { en: { translation: { ...en, ...workflow } } } })
  const props: React.ComponentProps<typeof RepairIntakeDialog> = {
    isOpen: true,
    intent: 'new_repair',
    settings,
    connectivity: 'online',
    isSubmitting: false,
    onClose: vi.fn(),
    onSearchCustomers: vi.fn().mockResolvedValue([customer]),
    onLoadDevices: vi.fn().mockResolvedValue([device]),
    onCreateDevice: vi.fn().mockResolvedValue([device]),
    onSubmit: vi.fn().mockResolvedValue(undefined),
    ...overrides,
  }
  const view = render(
    <I18nextProvider i18n={instance}>
      <RepairIntakeDialog {...props} />
    </I18nextProvider>,
  )
  return {
    props,
    rerender: (next: React.ComponentProps<typeof RepairIntakeDialog>) => view.rerender(
      <I18nextProvider i18n={instance}>
        <RepairIntakeDialog {...next} />
      </I18nextProvider>,
    ),
  }
}

beforeEach(() => {
  vi.clearAllMocks()
  messagingMocks.assignment = 1
  messagingMocks.shift = null
  messagingMocks.history.mockResolvedValue(messagingWorkspace)
  messagingMocks.preference.mockResolvedValue({})
})
afterEach(() => cleanup())

describe('RepairIntakeDialog', () => {
  it('explains a module refusal without showing the server message', async () => {
    renderDialog({ onSubmit: vi.fn().mockRejectedValue(new Error('REPAIR_MODULE_REQUIRED')) })
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: /Work phone/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(workflow.roomWorkflow.moduleRequired)
  })

  it('keeps notes through Back and a device correction, then resumes only in the same shift', async () => {
    const onLater = vi.fn()
    const { props } = renderDialog({ draftScope: 'shift-A', onLater, onLoadDevices: vi.fn().mockResolvedValue([device, secondDevice]) })
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: /Work phone/ }))
    fireEvent.change(screen.getByRole('textbox', { name: 'Intake notes' }), { target: { value: 'Cracked display' } })
    fireEvent.click(screen.getByRole('button', { name: 'Back' }))
    fireEvent.click(screen.getByRole('button', { name: /Blair phone/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    expect(screen.getByDisplayValue('Cracked display')).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: 'Resume later' }))
    expect(onLater).toHaveBeenCalledOnce()
    expect(props.onSubmit).not.toHaveBeenCalled()
    cleanup()
    renderDialog({ draftScope: 'shift-B', onLater })
    expect(screen.queryByDisplayValue('Cracked display')).not.toBeInTheDocument()
    expect(screen.getByRole('searchbox')).toBeVisible()
    cleanup()
    const resumed = renderDialog({ draftScope: 'shift-A', onLater })
    expect(screen.getByDisplayValue('Cracked display')).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))
    await waitFor(() => expect(resumed.props.onSubmit).toHaveBeenCalledWith(expect.objectContaining({
      command: expect.objectContaining({ payload: expect.objectContaining({ customer_device_id: secondDevice.id }) }),
    })))
  })

  it('requires a selected canonical customer and device for a standard repair', async () => {
    const { props } = renderDialog()

    expect(screen.getByRole('searchbox')).toHaveAttribute('placeholder', en.repairs.intake.findCustomer)
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), {
      target: { value: 'Alex' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    expect(await screen.findByRole('button', { name: /Alex Customer/ })).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: /Alex Customer/ }))
    expect(await screen.findByRole('button', { name: /Work phone/ })).toBeVisible()

    expect(screen.queryByRole('button', { name: 'Create repair' })).not.toBeInTheDocument()
    expect(screen.queryByRole('textbox', { name: 'Intake notes' })).not.toBeInTheDocument()
    expect(props.onSubmit).not.toHaveBeenCalled()

    fireEvent.click(screen.getByRole('button', { name: /Work phone/ }))
    expect(screen.getByRole('button', { name: 'Create repair' })).toBeDisabled()
    fireEvent.change(screen.getByLabelText(en.repairs.intake.fault), { target: { value: 'Screen turns off' } })
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))

    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledTimes(1))
    expect(props.onSubmit).toHaveBeenCalledWith(expect.objectContaining({
      repairId: expect.any(String),
      command: {
        command: 'create_intake',
        payload: expect.objectContaining({
          intake_mode: 'standard',
          is_anonymous: false,
          customer_id: customer.id,
          customer_device_id: device.id,
        }),
      },
    }))
  })

  it('fails closed for Quick Service until settings load', () => {
    renderDialog({ intent: 'quick_service', settings: null })

    expect(screen.getByRole('button', { name: 'Create repair' })).toBeDisabled()
    expect(screen.getByRole('status')).toHaveTextContent(/disabled until authoritative or cached settings/i)
  })

  it('hides customer search and creation when Quick Service loses intake access', () => {
    const { props, rerender } = renderDialog({ intent: 'quick_service' })
    fireEvent.click(screen.getByRole('radio', { name: en.repairs.intake.linked }))
    fireEvent.click(screen.getByRole('button', { name: en.repairs.intake.newCustomer }))
    expect(screen.getByTestId('add-customer-form')).toBeInTheDocument()
    rerender({ ...props, settings: null })
    expect(screen.queryAllByRole('radio')).toHaveLength(0)
    expect(screen.queryByRole('searchbox')).not.toBeInTheDocument()
    expect(screen.queryByTestId('add-customer-form')).not.toBeInTheDocument()
    expect(props.onSubmit).not.toHaveBeenCalled()
  })

  it('caps intake notes at the shared 5,000-character limit', () => {
    renderDialog({ intent: 'quick_service' })

    expect(screen.getByRole('textbox', { name: 'Intake notes' })).toHaveAttribute('maxLength', '5000')
  })

  it('creates anonymous Quick Service without customer or device references', async () => {
    const { props } = renderDialog({ intent: 'quick_service' })

    expect(screen.getByRole('radio', { name: 'Anonymous quick service' })).toBeChecked()
    expect(screen.queryByRole('searchbox', { name: 'Customer search' })).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))

    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledTimes(1))
    expect(props.onSubmit).toHaveBeenCalledWith(expect.objectContaining({
      command: {
        command: 'create_intake',
        payload: expect.objectContaining({
          intake_mode: 'quick_service',
          is_anonymous: true,
          customer_id: null,
          customer_device_id: null,
        }),
      },
    }))
    expect(messagingMocks.history).not.toHaveBeenCalled()
    expect(screen.queryByRole('button', { name: 'No automated updates' })).not.toBeInTheDocument()
  })

  it('keeps intake usable without assignment and drops a preference refresh after revocation', async () => {
    messagingMocks.assignment = null
    const { props, rerender } = renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    expect(await screen.findByRole('button', { name: /Work phone/ })).toBeVisible()
    expect(messagingMocks.history).not.toHaveBeenCalled()
    expect(screen.queryByRole('button', { name: 'No automated updates' })).not.toBeInTheDocument()

    messagingMocks.assignment = 2
    rerender(props)
    let finish!: () => void
    messagingMocks.preference.mockImplementationOnce(() => new Promise<void>(resolve => { finish = resolve }))
    fireEvent.click(await screen.findByRole('button', { name: 'No automated updates' }))
    messagingMocks.assignment = null
    rerender(props)
    await act(async () => { finish() })
    expect(screen.queryByRole('button', { name: 'No automated updates' })).not.toBeInTheDocument()
    expect(messagingMocks.history).toHaveBeenCalledTimes(1)
  })

  it('refreshes the preference for the current shift without resetting the guided intake', async () => {
    const { props, rerender } = renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    expect(await screen.findByRole('button', { name: 'No automated updates' })).toBeVisible()
    messagingMocks.shiftHistory.mockResolvedValue({ ...messagingWorkspace, operationalLocked: true })
    messagingMocks.shift = secondCustomer.id
    rerender(props)
    await waitFor(() => expect(messagingMocks.shiftHistory).toHaveBeenCalledWith(secondCustomer.id, customer.id))
    expect(screen.queryByRole('button', { name: 'No automated updates' })).toBeNull()
    expect(screen.getByRole('button', { name: /Work phone/ })).toBeVisible()
  })

  it('asks for an explicit transactional preference after canonical customer selection', async () => {
    renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), {
      target: { value: 'Alex' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))

    fireEvent.click(await screen.findByRole('button', { name: 'No automated updates' }))

    await waitFor(() => expect(messagingMocks.preference).toHaveBeenCalledWith({
      customerId: customer.id,
      decision: 'no_preference',
      channel: null,
      connectionId: null,
    }))
  })

  it('does not append duplicate preferences from rapid intake clicks', async () => {
    let resolvePreference: (() => void) | undefined
    messagingMocks.preference.mockImplementation(() => new Promise<void>((resolve) => {
      resolvePreference = resolve
    }))
    renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), {
      target: { value: 'Alex' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))

    const button = await screen.findByRole('button', { name: 'No automated updates' })
    fireEvent.click(button)
    fireEvent.click(button)
    expect(messagingMocks.preference).toHaveBeenCalledTimes(1)

    await act(async () => resolvePreference?.())
  })

  it('withdraws the controls after staff access is refused and keeps intake open', async () => {
    messagingMocks.preference.mockRejectedValueOnce('CUSTOMER_MESSAGING_ACCESS_DENIED')
    renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: 'No automated updates' }))
    expect(await screen.findByRole('alert')).toHaveTextContent(en.customerMessaging.preferenceFailed)
    expect(screen.queryByRole('button', { name: 'No automated updates' })).toBeNull()
    expect(screen.getByRole('button', { name: /Work phone/ })).toBeVisible()
    expect(messagingMocks.history).toHaveBeenCalledTimes(1)
  })

  it('does not let a failed preference write block repair intake', async () => {
    messagingMocks.preference.mockRejectedValueOnce(new Error('provider unavailable'))
    const { props } = renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), {
      target: { value: 'Alex' },
    })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: 'No automated updates' }))
    fireEvent.click(await screen.findByRole('button', { name: /Work phone/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))

    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledTimes(1))
    expect(await screen.findByRole('alert')).toHaveTextContent('communication preference was not saved')
  })

  it('never asks for device unlock credentials', () => {
    renderDialog()

    emitCompatEvent('barcode_scanned_serial', {
      barcode: 'DEVICE-SERIAL-MUST-NOT-ENTER-INTAKE',
      source: 'serial',
      timestamp: '2026-08-27T08:00:00.000Z',
    })

    expect(screen.queryByLabelText(/pin|password|unlock pattern/i)).not.toBeInTheDocument()
    expect(screen.queryByText(/pin|password|unlock pattern/i)).not.toBeInTheDocument()
    expect(screen.queryByDisplayValue('DEVICE-SERIAL-MUST-NOT-ENTER-INTAKE')).not.toBeInTheDocument()
  })

  it('ignores a stale device response after the customer changes', async () => {
    let resolveFirst: ((devices: RepairDeviceSnapshot[]) => void) | undefined
    let resolveSecond: ((devices: RepairDeviceSnapshot[]) => void) | undefined
    const onLoadDevices = vi.fn((customerId: string) => new Promise<RepairDeviceSnapshot[]>((resolve) => {
      if (customerId === customer.id) resolveFirst = resolve
      else resolveSecond = resolve
    }))
    renderDialog({
      onSearchCustomers: vi.fn().mockResolvedValue([customer, secondCustomer]),
      onLoadDevices,
    })
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Customer' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    const firstButton = await screen.findByRole('button', { name: /Alex Customer/ })
    const secondButton = screen.getByRole('button', { name: /Blair Customer/ })
    fireEvent.click(firstButton)
    fireEvent.click(secondButton)

    await act(async () => resolveSecond?.([secondDevice]))
    expect(await screen.findByRole('button', { name: /Blair phone/ })).toBeVisible()
    await act(async () => resolveFirst?.([device]))
    expect(screen.queryByRole('button', { name: /Work phone/ })).not.toBeInTheDocument()
  })

  it('keeps selected canonical references for offline submit but disables further lookup', async () => {
    const { props, rerender } = renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: /Work phone/ }))

    rerender({ ...props, connectivity: 'offline' })
    expect(screen.getByRole('status')).toHaveTextContent(/Without a connection you cannot search for or add a customer/i)
    expect(screen.queryByRole('searchbox', { name: 'Customer search' })).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: /Alex Customer/ })).toBeDisabled()
    expect(screen.getByRole('button', { name: /Work phone/ })).toBeDisabled()
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    expect(screen.queryByRole('button', { name: 'No automated updates' })).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))

    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledWith(expect.objectContaining({
      command: expect.objectContaining({
        payload: expect.objectContaining({
          customer_id: customer.id,
          customer_device_id: device.id,
        }),
      }),
    })))
  })

  // Repair simulation #146 (03/12/2026): a first-time customer could not be written at the counter.
  it('offers a new customer after an empty search and selects the one the server knows', async () => {
    const created: RepairCustomerSnapshot = { id: '66666666-6666-4666-8666-666666666666', displayName: 'Nikos New' }
    addCustomerMock.saved = { id: created.id, name: 'Nikos New', phone: '6944000199' }
    const onSearchCustomers = vi.fn().mockResolvedValue([])
    const onLoadDevices = vi.fn().mockResolvedValue([])
    renderDialog({ onSearchCustomers, onLoadDevices })

    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Nikos' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    expect(await screen.findByText(en.repairs.intake.noCustomerFound)).toBeVisible()

    fireEvent.click(screen.getByRole('button', { name: en.repairs.intake.newCustomer }))
    const form = screen.getByTestId('add-customer-form')
    expect(form).toHaveAttribute('data-require-address', 'false')
    expect(form).toHaveAttribute('data-mode', 'new')
    fireEvent.click(screen.getByRole('button', { name: 'Save new customer' }))

    await waitFor(() => expect(onLoadDevices).toHaveBeenCalledWith(created.id))
    expect(onSearchCustomers).toHaveBeenCalledTimes(1)
    expect(screen.getByRole('button', { name: /Nikos New/ })).toHaveAttribute('aria-pressed', 'true')
    expect(screen.queryByTestId('add-customer-form')).not.toBeInTheDocument()
  })

  it('does not select a customer that only this till has saved', async () => {
    addCustomerMock.saved = { id: '77777777-7777-4777-8777-777777777777', name: 'Offline Person' }
    // The server answers 404 CUSTOMER_NOT_FOUND for a customer only this till holds.
    const onLoadDevices = vi.fn().mockRejectedValue(new Error('CUSTOMER_NOT_FOUND'))
    renderDialog({ onSearchCustomers: vi.fn().mockResolvedValue([]), onLoadDevices })

    fireEvent.click(screen.getByRole('button', { name: en.repairs.intake.newCustomer }))
    fireEvent.click(screen.getByRole('button', { name: 'Save new customer' }))

    expect(await screen.findByRole('alert')).toHaveTextContent(en.repairs.intake.customerSavedOffline)
    expect(screen.queryByRole('button', { name: /Offline Person/ })).not.toBeInTheDocument()
  })

  it.each([{ intakeCategories: [] }, { intakeCategories: undefined }])('allows manual intake without categories (%j)', async ({ intakeCategories }) => {
    const onCreateDevice = vi.fn(async (draft: { deviceId: string }) => [{ ...device, id: draft.deviceId }])
    const { props } = renderDialog({ settings: { ...settings, intakeCategories }, onCreateDevice })
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    expect(await screen.findByRole('button', { name: /Work phone/ })).toBeVisible()
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Cam X1' } })
    fireEvent.click(screen.getByRole('button', { name: /Cam X1/ }))
    fireEvent.change(screen.getByLabelText(en.repairs.intake.fault), { target: { value: 'Lens' } })
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))
    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledOnce())
    expect(onCreateDevice).toHaveBeenCalledWith(expect.objectContaining({ deviceType: en.repairs.fields.device, model: 'Cam X1' }))
  })

  it('cannot resume a disabled category even when its old customer item was selected', async () => {
    const onLater = vi.fn()
    const draftScope = 'shift-catalog-change'
    renderDialog({ onLater, draftScope })
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: /Work phone/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    fireEvent.click(screen.getByRole('button', { name: 'Resume later' }))
    cleanup()
    renderDialog({ onLater, draftScope, settings: { ...settings, intakeCategories: [] } })
    expect(await screen.findByPlaceholderText(en.repairs.intake.findModel)).toBeVisible()
    expect(screen.queryByRole('button', { name: 'Broken display' })).toBeNull()
    expect(screen.queryByRole('button', { name: 'Create repair' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Start over' }))
  })

  it('keeps the customer but asks for a new model after the same category ID changes type', async () => {
    const onLater = vi.fn()
    const draftScope = 'shift-catalog-rename'
    renderDialog({ onLater, draftScope })
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: /Work phone/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    fireEvent.click(screen.getByRole('button', { name: 'Resume later' }))
    cleanup()
    const renamed = { ...phoneCategory, name: 'Camera', models: ['Cam X1'] }
    renderDialog({ onLater, draftScope, settings: { ...settings, intakeCategories: [renamed] } })
    expect(await screen.findByRole('button', { name: /Cam X1/ })).toBeVisible()
    expect(screen.getByText('Alex Customer')).toBeVisible()
    expect(screen.queryByRole('button', { name: /Work phone/ })).toBeNull()
    expect(screen.queryByRole('button', { name: 'Create repair' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Start over' }))
  })

  it('uses the existing settings catalog for quick service only when attaching an item', async () => {
    renderDialog({ intent: 'quick_service' })
    fireEvent.click(screen.getByRole('radio', { name: 'Link customer' }))
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    const attach = await screen.findByRole('button', { name: 'New device' })
    expect(screen.queryByRole('button', { name: 'Model A' })).toBeNull()
    fireEvent.click(attach)
    expect(await screen.findByRole('button', { name: 'Model A' })).toBeVisible()
  })

  it('skips the single category, captures model, color, masked suffix and issue, and never modifies the catalog', async () => {
    const onCreateDevice = vi.fn(async (draft: { deviceId: string }) => [{ ...device, id: draft.deviceId }])
    const { props } = renderDialog({ onCreateDevice })
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: 'Model A' }))
    expect(screen.getByLabelText(/IMEI/)).toHaveAttribute('maxlength', '4')
    fireEvent.change(screen.getByLabelText(/IMEI/), { target: { value: '12345678' } })
    fireEvent.change(screen.getByLabelText('Color'), { target: { value: 'Blue' } })
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    expect(onCreateDevice).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))
    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledTimes(1))
    expect(onCreateDevice).toHaveBeenCalledWith(expect.objectContaining({
      model: 'Model A', label: 'Model A', deviceType: 'Phone', color: 'Blue',
    }))
    expect(props.onSubmit).toHaveBeenCalledWith(expect.objectContaining({
      command: expect.objectContaining({ payload: expect.objectContaining({
        title: 'Broken display', intake_notes: 'IMEI: •••• 5678',
      }) }),
    }))
  })

  it('shows only active categories, filters customer history by category and accepts an unlisted model for this ticket', async () => {
    const camera = { ...phoneCategory, id: secondDevice.id, name: 'Cameras', icon: 'camera' as const, models: [] }
    const onCreateDevice = vi.fn(async (draft: { deviceId: string }) => [{ ...device, id: draft.deviceId }])
    const { props } = renderDialog({ settings: { ...settings, intakeCategories: [camera, phoneCategory] }, onCreateDevice })
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: '555123456' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    expect(props.onSearchCustomers).toHaveBeenCalledWith('555123456')
    fireEvent.click(await screen.findByRole('button', { name: 'Cameras' }))
    expect(screen.queryByRole('button', { name: /Work phone/ })).not.toBeInTheDocument()
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'Cam X1' } })
    fireEvent.click(screen.getByRole('button', { name: /Cam X1/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))
    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledTimes(1))
    expect(onCreateDevice).toHaveBeenCalledWith(expect.objectContaining({ deviceType: 'Cameras', model: 'Cam X1' }))
    expect(camera.models).toEqual([])
  })

  // #150: Windows left the due date empty; Android uses the store SLA.
  it('falls back to the store SLA when no due date is chosen', async () => {
    const { props } = renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    fireEvent.click(await screen.findByRole('button', { name: /Work phone/ }))
    expect(screen.getByText(en.repairs.intake.dueDefault.replace('{{hours}}', '48'))).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: 'Broken display' }))

    const before = Date.now()
    fireEvent.click(screen.getByRole('button', { name: 'Create repair' }))
    await waitFor(() => expect(props.onSubmit).toHaveBeenCalledTimes(1))
    const dueAt = Date.parse((props.onSubmit as ReturnType<typeof vi.fn>).mock.calls[0][0].command.payload.due_at)
    expect(dueAt).toBeGreaterThanOrEqual(before + 48 * 3_600_000)
    expect(dueAt).toBeLessThanOrEqual(Date.now() + 48 * 3_600_000)
  })

  // #151: an empty card stayed under the device when the messaging plugin did not answer.
  it('shows no empty messaging card when the messaging plugin does not answer', async () => {
    messagingMocks.history.mockRejectedValue(new Error('plugin inactive'))
    renderDialog()
    fireEvent.change(screen.getByRole('searchbox', { name: 'Customer search' }), { target: { value: 'Alex' } })
    fireEvent.click(screen.getByRole('button', { name: 'Search customers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Alex Customer/ }))
    await waitFor(() => expect(messagingMocks.history).toHaveBeenCalled())
    await act(async () => { await Promise.resolve() })

    expect(screen.queryByRole('region', { name: en.customerMessaging.preferenceTitle })).not.toBeInTheDocument()
  })
})
