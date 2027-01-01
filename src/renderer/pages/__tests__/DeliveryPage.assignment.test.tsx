import React from 'react'
import { toast } from 'react-hot-toast'
import workflow from '../../../locales/overlays/en.room-workflow-fixes.json'
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import DeliveryPage, { DriverAssignmentModal } from '../DeliveryPage'
import { getBridge } from '../../../lib'
import { resetDriverAcceptance, setDriverAssignmentRead } from '../../features/delivery-dispatch/driver-acceptance-store'

vi.mock('react-i18next', async () => {
  const { useTranslationEn } = await import('../../test/en-translate')
  return { useTranslation: () => ({
    t: (key: string, options?: any) => key === 'roomWorkflow.moduleRequired'
      ? workflow.roomWorkflow.moduleRequired : useTranslationEn().t(key, options),
  }) }
})
vi.mock('react-hot-toast', () => ({ toast: { success: vi.fn(), error: vi.fn() } }))
vi.mock('../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', setLanguage: vi.fn(), t: (key: string) => key }),
}))
vi.mock('../../utils/render-modal-portal', () => ({ renderModalPortal: (node: React.ReactNode) => node }))
vi.mock('../../../lib', () => ({ getBridge: vi.fn(), onEvent: vi.fn(), offEvent: vi.fn(), emitCompatEvent: vi.fn() }))
vi.mock('../../hooks/useTerminalSettings', () => ({ useTerminalSettings: () => ({ getSetting: () => undefined }) }))
vi.mock('../../utils/format', () => ({ formatCurrency: (value: number) => String(value) }))
vi.mock('../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }))

afterEach(() => {
  cleanup()
  resetDriverAcceptance()
})

describe('delivery page driver assignment', () => {
  it('shows the existing module message on a refused delivery update', async () => {
    vi.mocked(getBridge).mockReturnValue({
      orders: {
        getAll: async () => [{ id: 'local-order', status: 'out_for_delivery', order_type: 'delivery',
          driver_id: 'driver', customer_name: 'Maria', order_number: '53' }],
        updateStatus: async () => ({ success: false, error: 'MODULE_REQUIRED: delivery' }),
      },
      terminalConfig: { getBranchId: async () => 'branch' },
      drivers: { getActive: async () => [] },
    } as unknown as ReturnType<typeof getBridge>)
    render(<DeliveryPage />)
    fireEvent.click(await screen.findByRole('button', { name: /mark.*delivered/i }))
    await waitFor(() => expect(toast.error).toHaveBeenCalledWith(workflow.roomWorkflow.moduleRequired))
  })

  it('reads the acceptance line by the server order ID on the active deliveries card', async () => {
    vi.mocked(getBridge).mockReturnValue({
      orders: { getAll: async () => [{
        id: 'local-order', supabase_id: 'server-order', status: 'out_for_delivery', order_type: 'delivery',
        driver_id: 'driver', driver_name: 'Stelios', customer_name: 'Maria', order_number: '53',
      }] },
      terminalConfig: { getBranchId: async () => 'branch' },
      drivers: { getActive: async () => [] },
    } as unknown as ReturnType<typeof getBridge>)
    const received = Date.now()
    setDriverAssignmentRead({
      server_time: new Date(received - 3_600_000).toISOString(), received_at_ms: received,
      assignments: [{
        order_id: 'server-order', earning_id: 'earning', driver_staff_id: 'driver', staff_shift_id: 'shift',
        assigned_at: new Date(received - 15_000).toISOString(), accepted_at: null, has_live_device: true,
      }],
    })
    render(<DeliveryPage />)
    const line = await screen.findByText('Waiting for acceptance · 0:15')
    expect(line.parentElement).toHaveTextContent('Stelios')
    act(() => setDriverAssignmentRead(null))
    await waitFor(() => expect(screen.queryByText('Waiting for acceptance · 0:15')).toBeNull())
  })

  it('asks before giving the order to a driver who is off duty on the phone', async () => {
    setDriverAssignmentRead({
      server_time: new Date().toISOString(), received_at_ms: Date.now(), assignments: [],
      drivers: [{ staff_id: 'driver-1', state: 'off_duty' }],
    })
    const assign = vi.fn().mockResolvedValue(true)
    const close = vi.fn()
    render(<DriverAssignmentModal isOpen onClose={close} delivery={{ id: 'order-1', orderNumber: '001' } as any}
      drivers={[{ id: 'driver-1', name: 'Test Driver', status: { isAvailable: true, activeAssignments: 0 } } as any]}
      onAssign={assign} isDark={false} />)
    expect(screen.getByRole('button', { name: /Test Driver/ })).toHaveTextContent('Off duty')
    fireEvent.click(screen.getByText('Test Driver'))
    const submit = screen.getByRole('button', { name: 'Assign Selected Driver' })
    fireEvent.click(submit)
    await screen.findByText('Test Driver is off duty. Assign anyway?')
    fireEvent.click(screen.getByRole('button', { name: 'Another driver' }))
    expect(assign).not.toHaveBeenCalled()
    fireEvent.click(submit)
    fireEvent.click(await screen.findByRole('button', { name: 'Assign' }))
    await waitFor(() => expect(close).toHaveBeenCalledTimes(1))
    expect(assign).toHaveBeenCalledTimes(1)
    expect(assign).toHaveBeenCalledWith('order-1', 'driver-1')
  })

  // Founder, 06/12/2026 (dispatch trial, finding 13): an order the platform's
  // own rider carries never goes to a store driver. The card offered "Assign
  // Driver" for it, in English, and the native command then refused.
  it('offers no store driver for an order the platform rider carries, in the till language', async () => {
    const now = new Date().toISOString()
    vi.mocked(getBridge).mockReturnValue({
      orders: { getAll: async () => [
        { id: 'phone-order', status: 'pending', order_type: 'delivery', customer_name: 'Maria',
          order_number: '61', created_at: now, items: [{ name: 'Pita', quantity: 2 }, { name: 'Salad', quantity: 1 }] },
        { id: 'rider-order', status: 'pending', order_type: 'delivery', customer_name: 'Nikos',
          order_number: '62', created_at: now, platform: 'efood',
          ghost_metadata: JSON.stringify({ food_delivery: { delivery_provider: 'platform_delivery' } }) },
      ] },
      terminalConfig: { getBranchId: async () => 'branch' },
      drivers: { getActive: async () => [] },
    } as unknown as ReturnType<typeof getBridge>)
    render(<DeliveryPage />)
    await screen.findByText('Nikos')
    expect(screen.getAllByRole('button', { name: 'Assign Driver' })).toHaveLength(1)
    expect(screen.getAllByText('0m ago')).toHaveLength(2)
    expect(screen.getByText('2 items')).toBeTruthy()
  })

  it('retains the driver on refusal and ignores repeat submit/close while pending', async () => {
    let finish!: (value: boolean) => void
    const assign = vi.fn().mockImplementationOnce(() => new Promise(resolve => { finish = resolve })).mockResolvedValue(true)
    const close = vi.fn()
    render(<DriverAssignmentModal isOpen onClose={close} delivery={{ id: 'order-1', orderNumber: '001' } as any}
      drivers={[{ id: 'driver-1', name: 'Test Driver', status: { isAvailable: true, activeAssignments: 0 } } as any]}
      onAssign={assign} isDark={false} />)
    fireEvent.click(screen.getByText('Test Driver'))
    const submit = screen.getByRole('button', { name: 'Assign Selected Driver' })
    fireEvent.click(submit)
    fireEvent.click(submit)
    fireEvent.click(screen.getByRole('button', { name: 'Close' }))
    expect(assign).toHaveBeenCalledTimes(1)
    expect(close).not.toHaveBeenCalled()
    await act(async () => finish(false))
    expect(screen.getByRole('button', { name: /Test Driver/ }).getAttribute('aria-pressed')).toBe('true')
    fireEvent.click(submit)
    await waitFor(() => expect(close).toHaveBeenCalledTimes(1))
    expect(assign).toHaveBeenLastCalledWith('order-1', 'driver-1')
  })
})
