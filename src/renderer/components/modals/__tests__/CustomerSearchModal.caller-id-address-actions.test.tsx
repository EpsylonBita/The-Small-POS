import React from 'react'
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

// Founder 22/11/2026: on the Caller ID window a long press on a saved address
// shows Edit and Delete for that address. Customer edit/delete stay hidden.

const mocks = vi.hoisted(() => ({
  posApiGet: vi.fn(),
  lookupByPhone: vi.fn(),
  deleteAddress: vi.fn(),
  getBranchId: vi.fn(),
  getResolvedTerminalCredentials: vi.fn(),
  addCustomerModalProps: vi.fn(),
  toast: Object.assign(vi.fn(), { success: vi.fn(), error: vi.fn(), dismiss: vi.fn() }),
  translate: vi.fn((key: string, fallback?: string | Record<string, unknown>) => {
    if (key === 'modals.customerSearch.addNewAddress') return 'Add address'
    if (key === 'modals.customerSearch.customerNotFound') return 'Customer not found'
    return typeof fallback === 'string' ? fallback : key
  }),
}))

vi.mock('react-hot-toast', () => ({ default: mocks.toast, toast: mocks.toast }))

vi.mock('../../../utils/api-helpers', () => ({
  posApiGet: mocks.posApiGet,
  posApiDelete: vi.fn(),
}))

vi.mock('../../../services/terminal-credentials', () => ({
  getCachedTerminalCredentials: () => ({ branchId: '', organizationId: '', terminalId: '' }),
  getResolvedTerminalCredentials: mocks.getResolvedTerminalCredentials,
}))

vi.mock('../../../../lib', () => ({
  getBridge: () => ({
    customers: {
      deleteAddress: mocks.deleteAddress,
      invalidateCache: vi.fn(),
      lookupByPhone: mocks.lookupByPhone,
    },
    terminalConfig: { getBranchId: mocks.getBranchId },
  }),
  onEvent: vi.fn(),
  offEvent: vi.fn(),
}))

vi.mock('../../../contexts/theme-context', () => ({
  useTheme: () => ({ resolvedTheme: 'dark' }),
}))

vi.mock('../../../hooks/useAcquiredModules', () => ({
  MODULE_IDS: { DELIVERY: 'delivery', DELIVERY_ZONES: 'delivery_zones' },
  useAcquiredModules: () => ({
    hasDeliveryModule: true,
    hasTablesModule: false,
    hasRoomsModule: false,
    hasAppointmentsModule: false,
    hasServiceCatalogModule: false,
    hasModule: () => false,
  }),
}))

vi.mock('../../../utils/format', () => ({
  formatDate: (value: string) => value,
}))

vi.mock('react-i18next', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-i18next')>()
  return { ...actual, useTranslation: () => ({ t: mocks.translate }) }
})

vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: function MockLiquidGlassModal({
    isOpen,
    children,
    title,
    header,
    footer,
    ariaLabel,
  }: {
    isOpen: boolean
    children: React.ReactNode
    title?: string
    header?: React.ReactNode
    footer?: React.ReactNode
    ariaLabel?: string
  }) {
    if (!isOpen) return null
    return (
      <div role="dialog" aria-label={ariaLabel || title}>
        {header}
        {children}
        {footer}
      </div>
    )
  },
}))

vi.mock('../../ui/ConfirmDialog', () => ({ ConfirmDialog: () => null }))

vi.mock('../AddCustomerModal', () => ({
  AddCustomerModal: (props: Record<string, any>) => {
    mocks.addCustomerModalProps(props)
    if (!props.isOpen) return null
    return <div role="dialog" aria-label="Address form" />
  },
}))

import { CallerIdCustomerSearchModalHost } from '../../callerid/CallerIdCustomerSearchModalHost'

const firstAddress = { id: 'address-1', street_address: 'First Street 1', city: 'Athens', is_default: true }
const secondAddress = { id: 'address-2', street_address: 'Second Street 2', city: 'Athens', is_default: false }
const customer = {
  id: 'customer-actions',
  name: 'Address Actions Customer',
  phone: '2101234567',
  addresses: [firstAddress, secondAddress],
}

const HostUnderContract = CallerIdCustomerSearchModalHost as React.ComponentType<{
  request: { displayPhone: string; lookupPhone: string; requestKey: string; onDisplayed: () => void } | null
  onClose: () => void
  onContinueToOrderType?: (customer: unknown | null) => void
}>

function renderCallerId(onContinueToOrderType = vi.fn()) {
  render(
    <HostUnderContract
      request={{
        displayPhone: customer.phone,
        lookupPhone: customer.phone,
        requestKey: 'call-address-actions',
        onDisplayed: vi.fn(),
      }}
      onClose={vi.fn()}
      onContinueToOrderType={onContinueToOrderType}
    />,
  )
  return onContinueToOrderType
}

async function longPress(card: HTMLElement) {
  await act(async () => {
    fireEvent.pointerDown(card, { button: 0 })
    await new Promise((resolve) => setTimeout(resolve, 560))
  })
  // The release that ends the hold is not a tap.
  fireEvent.pointerUp(card)
  fireEvent.click(card)
}

describe('Caller ID address actions by long press', () => {
  beforeEach(() => {
    mocks.addCustomerModalProps.mockClear()
    mocks.deleteAddress.mockReset()
    mocks.toast.mockClear()
    mocks.toast.success.mockClear()
    mocks.toast.error.mockClear()
    mocks.lookupByPhone.mockReset()
    mocks.lookupByPhone.mockResolvedValue(null)
    mocks.getBranchId.mockResolvedValue(null)
    mocks.getResolvedTerminalCredentials.mockResolvedValue({ apiKey: 'terminal-api-key', terminalId: 'terminal-1' })
    mocks.posApiGet.mockReset()
    mocks.posApiGet.mockResolvedValue({ success: true, data: { success: true, customer } })
  })

  afterEach(() => {
    cleanup()
  })

  it('shows Edit and Delete only after a long press, and the release keeps the selection', async () => {
    renderCallerId()
    const first = await screen.findByRole('button', { name: /First Street 1/ })
    const second = screen.getByRole('button', { name: /Second Street 2/ })
    expect(screen.getByText('Press and hold an address to edit or delete it.')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Edit' })).toBeNull()
    expect(screen.queryByRole('button', { name: 'Delete' })).toBeNull()

    // A short tap only selects.
    fireEvent.pointerDown(second, { button: 0 })
    fireEvent.pointerUp(second)
    fireEvent.click(second)
    await waitFor(() => expect(second).toHaveAttribute('aria-pressed', 'true'))
    expect(screen.queryByRole('button', { name: 'Edit' })).toBeNull()

    await longPress(first)

    expect(within(first).getByRole('button', { name: 'Edit' })).toBeInTheDocument()
    expect(within(first).getByRole('button', { name: 'Delete' })).toBeInTheDocument()
    expect(within(second).queryByRole('button', { name: 'Edit' })).toBeNull()
    expect(first).toHaveAttribute('aria-pressed', 'false')
    expect(second).toHaveAttribute('aria-pressed', 'true')
    // Customer edit and delete stay hidden on Caller ID.
    expect(screen.queryByRole('button', { name: /edit customer/i })).toBeNull()
    expect(screen.queryByRole('button', { name: /delete customer/i })).toBeNull()

    // A tap on another address hides them again.
    fireEvent.click(second)
    await waitFor(() => expect(within(first).queryByRole('button', { name: 'Edit' })).toBeNull())
  })

  it('releasing before the hold ends selects and shows no actions', async () => {
    renderCallerId()
    const second = await screen.findByRole('button', { name: /Second Street 2/ })
    await act(async () => {
      fireEvent.pointerDown(second, { button: 0 })
      await new Promise((resolve) => setTimeout(resolve, 150))
    })
    fireEvent.pointerUp(second)
    fireEvent.click(second)
    await new Promise((resolve) => setTimeout(resolve, 450))

    expect(second).toHaveAttribute('aria-pressed', 'true')
    expect(screen.queryByRole('button', { name: 'Edit' })).toBeNull()
  })

  it('opens the actions from the keyboard with Shift+F10', async () => {
    renderCallerId()
    const second = await screen.findByRole('button', { name: /Second Street 2/ })
    fireEvent.keyDown(second, { key: 'F10', shiftKey: true })

    expect(await within(second).findByRole('button', { name: 'Edit' })).toBeInTheDocument()
  })

  it('leaves Enter and Space on the revealed buttons to the buttons themselves', async () => {
    renderCallerId()
    const first = await screen.findByRole('button', { name: /First Street 1/ })
    const second = screen.getByRole('button', { name: /Second Street 2/ })
    fireEvent.click(second)
    await waitFor(() => expect(second).toHaveAttribute('aria-pressed', 'true'))
    fireEvent.keyDown(first, { key: 'F10', shiftKey: true })
    const edit = await within(first).findByRole('button', { name: 'Edit' })
    const remove = within(first).getByRole('button', { name: 'Delete' })

    // fireEvent returns false when a handler called preventDefault, which would
    // stop the browser from pressing the focused button.
    expect(fireEvent.keyDown(edit, { key: 'Enter' })).toBe(true)
    expect(fireEvent.keyDown(remove, { key: ' ' })).toBe(true)
    expect(first).toHaveAttribute('aria-pressed', 'false')
    expect(second).toHaveAttribute('aria-pressed', 'true')

    // Enter on the card itself still selects it.
    expect(fireEvent.keyDown(first, { key: 'Enter' })).toBe(false)
    await waitFor(() => expect(first).toHaveAttribute('aria-pressed', 'true'))
  })

  it('edits the address in the address form and hands on the plain customer', async () => {
    const onContinueToOrderType = renderCallerId()
    const second = await screen.findByRole('button', { name: /Second Street 2/ })
    await longPress(second)
    fireEvent.click(within(second).getByRole('button', { name: 'Edit' }))

    const formProps = mocks.addCustomerModalProps.mock.lastCall?.[0]
    expect(formProps).toEqual(expect.objectContaining({
      isOpen: true,
      mode: 'editAddress',
      initialCustomer: expect.objectContaining({ id: customer.id, editAddressId: secondAddress.id }),
    }))

    const editedAddress = { ...secondAddress, street_address: 'Second Street 20' }
    await act(async () => {
      formProps.onCustomerAdded({
        ...customer,
        addresses: [firstAddress, editedAddress],
        editAddressId: secondAddress.id,
        delivery_destination_unchanged: true,
        selected_address_id: secondAddress.id,
      })
    })

    const edited = await screen.findByRole('button', { name: /Second Street 20/ })
    expect(edited).toHaveAttribute('aria-pressed', 'true')
    fireEvent.click(screen.getByRole('button', { name: 'Delivery' }))

    await waitFor(() => expect(onContinueToOrderType).toHaveBeenCalledTimes(1))
    const handedOn = onContinueToOrderType.mock.calls[0][0]
    expect(handedOn).toEqual(expect.objectContaining({
      id: customer.id,
      address: 'Second Street 20',
      selected_address_id: secondAddress.id,
    }))
    expect(handedOn).not.toHaveProperty('editAddressId')
    expect(handedOn).not.toHaveProperty('delivery_destination_unchanged')
  })

  it('deletes after confirmation, and the address stays gone when add address is cancelled', async () => {
    mocks.deleteAddress.mockResolvedValue({ success: true, data: { id: secondAddress.id, deleted: true } })
    renderCallerId()
    const second = await screen.findByRole('button', { name: /Second Street 2/ })
    await longPress(second)
    fireEvent.click(within(second).getByRole('button', { name: 'Delete' }))

    expect(mocks.deleteAddress).not.toHaveBeenCalled()
    expect(mocks.toast).toHaveBeenCalledTimes(1)
    const renderConfirmation = mocks.toast.mock.calls[0][0] as (toast: { id: string }) => React.ReactNode
    const confirmation = render(<>{renderConfirmation({ id: 'toast-1' })}</>)
    await act(async () => {
      fireEvent.click(within(confirmation.container).getByRole('button', { name: 'Delete' }))
    })
    confirmation.unmount()

    expect(mocks.deleteAddress).toHaveBeenCalledWith(customer.id, secondAddress.id)
    await waitFor(() => expect(screen.queryByRole('button', { name: /Second Street 2/ })).toBeNull())
    expect(mocks.toast.success).toHaveBeenCalledWith('Address deleted')

    fireEvent.click(screen.getByRole('button', { name: 'Add address' }))
    const formProps = mocks.addCustomerModalProps.mock.lastCall?.[0]
    expect(formProps.mode).toBe('addAddress')
    await act(async () => {
      formProps.onClose()
    })

    expect(await screen.findByRole('button', { name: /First Street 1/ })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: /Second Street 2/ })).toBeNull()
  })
})
