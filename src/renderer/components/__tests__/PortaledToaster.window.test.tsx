/**
 * Founder, 07/12/2026: a notice shown over an open window could not be pressed. The press fell through it to the
 * window's backdrop and closed the window.
 */
import React from 'react'
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { toast } from 'react-hot-toast'
import { afterEach, expect, it, vi } from 'vitest'

vi.mock('../../contexts/i18n-context', () => ({ useI18n: () => ({ t: (key: string) => key }) }))
vi.mock('../../hooks/useBlockerRegistration', () => ({ useBlockerRegistration: () => undefined }))

import PortaledToaster from '../PortaledToaster'
import { LiquidGlassModal } from '../ui/pos-glass-components'

// The notices ask it about reduced motion; jsdom has none.
vi.stubGlobal('matchMedia', () => ({ matches: true }))

const onNotice = vi.fn()
const onClose = vi.fn()

// What a body child of the till is while a window is open: closed off (inert + hidden from assistive tech) or not.
const closedOff = (node: Element) => [node.hasAttribute('aria-hidden'), (node as HTMLElement).inert === true]

function Till({ windows }: { windows: number }) {
  return <>
    <button type="button">Behind</button>
    <PortaledToaster />
    {Array.from({ length: windows }, (_, index) => (
      <LiquidGlassModal key={index} isOpen onClose={onClose} title={`Window ${index + 1}`}>
        <input aria-label={`Field ${index + 1}`} />
      </LiquidGlassModal>
    ))}
  </>
}

async function open(windows: number) {
  const supportBar = document.createElement('div')
  supportBar.setAttribute('data-support-banner-host', '')
  document.body.append(supportBar)
  // jsdom has no `inert`; the till's webview does.
  Object.defineProperty(HTMLElement.prototype, 'inert', { configurable: true, writable: true, value: false })
  const { container, rerender } = render(<Till windows={0} />)
  act(() => { toast.custom(() => <div><p>Notice</p><button type="button" onClick={onNotice}>OK</button></div>, { id: 'notice', duration: Infinity }) })
  const notice = await screen.findByText('OK')
  rerender(<Till windows={windows} />)
  const bodyChild = [...document.body.children].find(node => node.contains(notice))!
  return { app: container, bodyChild, notice, supportBar, close: () => rerender(<Till windows={0} />) }
}

afterEach(() => {
  act(() => toast.remove())
  cleanup()
  document.querySelector('[data-support-banner-host]')?.remove()
  delete (HTMLElement.prototype as { inert?: boolean }).inert
  vi.clearAllMocks()
})

it.each([1, 2])('keeps a notice pressable over %i open window(s) and everything else closed off', async windows => {
  const { app, bodyChild, notice, supportBar } = await open(windows)
  expect(closedOff(app)).toEqual([true, true])
  expect(closedOff(bodyChild)).toEqual([false, false])
  // Staff can end a support session at any moment, also with a window open.
  expect(closedOff(supportBar)).toEqual([false, false])

  fireEvent.click(notice)
  expect(onNotice).toHaveBeenCalledTimes(1)
  expect(onClose).not.toHaveBeenCalled()
  expect(screen.getAllByRole('dialog')).toHaveLength(windows)
})

it('leaves the caret where it was: a press on a notice takes no focus', async () => {
  const { notice } = await open(1)
  const field = screen.getByLabelText('Field 1')
  field.focus()
  // A cancelled mousedown moves no focus, so the window's own focus rules never run.
  expect(fireEvent.mouseDown(notice)).toBe(false)
  expect(document.activeElement).toBe(field)
})
