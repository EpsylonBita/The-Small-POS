import { cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'

import * as OrderDashboardModule from '../OrderDashboard'
import { readFileSync } from 'node:fs'

// Vitest stubs CSS imports. Use the actual portal rules for visibility assertions.
const orbStyles = readFileSync('src/renderer/components/ui/water-orb.css', 'utf8')

vi.mock('../../contexts/i18n-context', () => ({
  useI18n: () => ({ t: (key: string) => key }),
}))

afterEach(() => cleanup())

type LauncherProps = {
  canOpen: boolean
  pickerOpen?: boolean
  onOpen: () => void
}

function getLauncher(): React.ComponentType<LauncherProps> | undefined {
  return (OrderDashboardModule as unknown as {
    OrderPrimaryActionLauncher?: React.ComponentType<LauncherProps>
  }).OrderPrimaryActionLauncher
}

// The (+) is a plain trigger for the unified "new work" picker: the cards
// (delivery, pickup, table, room, appointment, repair, quick service) are
// resolved by resolveNewWorkCards and rendered by the dashboard modal. The
// former intermediate «Νέο» chooser is gone (founder, 05/09/2026).
describe('OrderDashboard (+) launcher', () => {
  it('opens the picker directly when something can be started', () => {
    const Launcher = getLauncher()
    expect(Launcher).toBeDefined()
    if (!Launcher) return
    const onOpen = vi.fn()

    render(<Launcher canOpen onOpen={onOpen} />)
    fireEvent.click(screen.getByTestId('tauri-primary-action-trigger'))

    expect(onOpen).toHaveBeenCalledTimes(1)
    // No chooser of its own: nothing but the trigger is rendered.
    expect(screen.queryByTestId('tauri-primary-action-new_sale')).toBeNull()
  })

  it('is disabled when nothing is launchable (sales-only store without a shift)', () => {
    const Launcher = getLauncher()
    expect(Launcher).toBeDefined()
    if (!Launcher) return
    const onOpen = vi.fn()

    render(<Launcher canOpen={false} onOpen={onOpen} />)
    const trigger = screen.getByTestId('tauri-primary-action-trigger')

    expect(trigger).toBeDisabled()
    fireEvent.click(trigger)
    expect(onOpen).not.toHaveBeenCalled()
  })

  it('hides an externally opened picker’s trigger immediately and keeps its stored position', () => {
    const Launcher = OrderDashboardModule.OrderPrimaryActionLauncher
    const onOpen = vi.fn()
    const key = 'pos-orders-new-order-fab-position'
    const position = JSON.stringify({ xRatio: .21, yRatio: .49 })
    localStorage.setItem(key, position)
    const view = (open: boolean) => (
      <><style>{orbStyles}</style><Launcher canOpen pickerOpen={open} onOpen={onOpen} /></>
    )
    try {
      const { rerender } = render(view(true))
      const trigger = screen.getByTestId('tauri-primary-action-trigger')
      const anchor = trigger.parentElement!
      const left = anchor.style.left
      expect(left).not.toBe('')
      expect(trigger).not.toBeVisible()
      expect(trigger).toBeDisabled()
      expect(trigger).toHaveAttribute('inert')
      fireEvent.click(trigger)
      fireEvent.click(anchor)
      expect(onOpen).not.toHaveBeenCalled()
      expect(document.querySelector('.pos-water-splash')).toBeNull()
      rerender(view(false))
      expect(trigger).toBeVisible()
      expect(trigger).toBeEnabled()
      expect(trigger).not.toHaveAttribute('inert')
      expect(anchor.style.left).toBe(left)
      expect(localStorage.getItem(key)).toBe(position)
    } finally {
      localStorage.removeItem(key)
    }
  })

  it('never reforms behind the picker, even on a quick close and a retargeted second tap', async () => {
    const Launcher = OrderDashboardModule.OrderPrimaryActionLauncher
    const onOpen = vi.fn()
    const view = (open: boolean) => (
      <><style>{orbStyles}</style><Launcher canOpen pickerOpen={open} onOpen={onOpen} /></>
    )
    const { rerender } = render(view(false))
    const trigger = screen.getByTestId('tauri-primary-action-trigger')
    const anchor = trigger.parentElement!
    const original = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'animate')
    const settle: (() => void)[] = []
    vi.stubGlobal('matchMedia', () => ({ matches: false }))
    vi.spyOn(anchor, 'getBoundingClientRect').mockReturnValue(new DOMRect(90, 20, 92, 92))
    Object.defineProperty(HTMLElement.prototype, 'animate', {
      configurable: true,
      value(this: HTMLElement) {
        expect(onOpen).toHaveBeenCalled()
        const finished = this === anchor
          ? new Promise<void>(resolve => { settle.push(resolve) })
          : Promise.resolve()
        return { finished, cancel: vi.fn() }
      },
    })
    try {
      fireEvent.click(trigger)
      rerender(view(true))
      expect(trigger).toBeDisabled()
      expect(anchor).toHaveAttribute('data-rupturing')
      rerender(view(false))
      expect(anchor).not.toHaveAttribute('data-rupturing')
      fireEvent.click(anchor)
      rerender(view(true))
      settle[0]()
      await Promise.resolve()
      expect(anchor).toHaveAttribute('data-rupturing')
      settle[1]()
      await Promise.resolve()
      expect(trigger).not.toBeVisible()
      fireEvent.click(anchor)
      expect(onOpen).toHaveBeenCalledTimes(2)
      rerender(view(true))
      expect(trigger).not.toBeVisible()
      rerender(view(false))
      expect(trigger).toBeVisible()
      expect(trigger).toBeEnabled()
    } finally {
      vi.unstubAllGlobals()
      vi.restoreAllMocks()
      if (original) Object.defineProperty(HTMLElement.prototype, 'animate', original)
      else Reflect.deleteProperty(HTMLElement.prototype, 'animate')
    }
  })
})
