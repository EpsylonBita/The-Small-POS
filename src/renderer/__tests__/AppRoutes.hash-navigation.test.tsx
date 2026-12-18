import React, { Suspense } from 'react'
import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { HashRouter, Link, useNavigate } from 'react-router-dom'
import { afterEach, expect, it, vi } from 'vitest'
import { AppRoutes } from '../AppRoutes'
import { CashierGateContext } from '../contexts/cashier-gate-context'

vi.mock('../components/RefactoredMainLayout', () => ({
  default: () => <Link to="/new-order?table=4">New order</Link>,
}))
vi.mock('../pages/NewOrderPage', () => ({
  default: () => {
    const navigate = useNavigate()
    return <button onClick={() => navigate(-1)}>Back to dashboard</button>
  },
}))
vi.mock('../components/ui/PageLoadMotion', () => ({
  default: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}))
vi.mock('../components/ShiftManager', () => ({ ShiftManager: () => null }))
vi.mock('../hooks/useCashierDayGate', () => ({ useCashierDayGate: vi.fn() }))
vi.mock('../hooks/useEndOfDayStatus', () => ({ useEndOfDayStatus: vi.fn() }))
vi.mock('../hooks/useFeatures', () => ({ useFeatures: vi.fn() }))

function routes(locked: boolean) {
  return (
    <CashierGateContext.Provider value={locked}>
      <HashRouter>
        <Suspense fallback={null}>
          <AppRoutes onLogout={vi.fn()} onOpenConnectionSettings={vi.fn()} />
        </Suspense>
      </HashRouter>
    </CashierGateContext.Provider>
  )
}

afterEach(() => {
  cleanup()
  window.history.replaceState(null, '', '/')
})

it('preserves the table query and the dashboard history when taking an order', async () => {
  window.history.replaceState(null, '', '/#/dashboard')
  render(routes(false))
  fireEvent.click(await screen.findByRole('link', { name: 'New order' }))
  const back = await screen.findByRole('button', { name: 'Back to dashboard' })
  expect(window.location.hash).toBe('#/new-order?table=4')
  fireEvent.click(back)
  expect(await screen.findByRole('link', { name: 'New order' })).toBeInTheDocument()
  expect(window.location.hash).toBe('#/dashboard')
})

it('keeps a direct new-order link behind the existing cashier boundary until it unlocks', async () => {
  window.history.replaceState(null, '', '/#/new-order?table=4')
  const view = render(routes(true))
  const page = await screen.findByText('Back to dashboard')
  const boundary = page.closest('[data-cashier-operational]')
  expect(boundary).toHaveAttribute('inert')
  expect(boundary).toHaveAttribute('aria-hidden', 'true')
  view.rerender(routes(false))
  expect(boundary).not.toHaveAttribute('inert')
  expect(screen.getByRole('button', { name: 'Back to dashboard' })).toBe(page)
})
