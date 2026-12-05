import React from 'react'
import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import DeliveryPage, { DriverAssignmentModal } from '../DeliveryPage'
import { getBridge } from '../../../lib'
import { resetDriverAcceptance, setDriverAssignmentRead } from '../../features/delivery-dispatch/driver-acceptance-store'

vi.mock('react-i18next', async () => {
  const { useTranslationEn } = await import('../../test/en-translate')
  return { useTranslation: useTranslationEn }
})
vi.mock('../../utils/render-modal-portal', () => ({ renderModalPortal: (node: React.ReactNode) => node }))
vi.mock('../../../lib', () => ({ getBridge: vi.fn(), onEvent: vi.fn(), offEvent: vi.fn() }))
vi.mock('../../hooks/useTerminalSettings', () => ({ useTerminalSettings: () => ({ getSetting: () => undefined }) }))
vi.mock('../../utils/format', () => ({ formatCurrency: (value: number) => String(value) }))
vi.mock('../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }))

afterEach(() => {
  cleanup()
  resetDriverAcceptance()
})

describe('delivery page driver assignment', () => {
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
    expect(screen.queryByText('Waiting for acceptance · 0:15')).toBeNull()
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
