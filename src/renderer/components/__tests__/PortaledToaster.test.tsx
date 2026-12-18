import React from 'react'
import { act, cleanup, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { toast } from 'react-hot-toast'
import PortaledToaster from '../PortaledToaster'
import { TOAST_OPTIONS } from '../toastOptions'

describe('PortaledToaster', () => {
  beforeEach(() => {
    vi.stubGlobal('matchMedia', () => ({ matches: false }))
  })
  afterEach(() => {
    cleanup()
    toast.remove()
    vi.unstubAllGlobals()
  })

  it('escapes transformed app content so settings modals cannot cover diagnostics', () => {
    const { container } = render(
      <div style={{ transform: 'translateZ(0)' }}>
        <PortaledToaster />
      </div>,
    )

    const toaster = document.querySelector('[data-rht-toaster]')!
    expect(container).not.toContainElement(toaster)
    expect(toaster.parentElement?.parentElement).toBe(document.body)
  })

  it('uses the shared glass surface for standard chips and keeps custom recovery views independent', () => {
    render(<PortaledToaster toastOptions={TOAST_OPTIONS} />)
    act(() => {
      toast.success('Το μενού συγχρονίστηκε')
      toast.custom(<section data-testid="custom-recovery">Recovery</section>)
    })
    const chip = screen.getByRole('status').parentElement!
    expect(chip.style.borderRadius).toBe('26px')
    expect(chip.style.boxShadow).toBe('var(--toast-glass-shadow)')
    expect(screen.getByTestId('custom-recovery').style.boxShadow).toBe('')
  })

  it('shows the confirmation mark only for a reported success, even when updating the same toast', () => {
    render(<PortaledToaster toastOptions={{ success: { iconTheme: { primary: '#10B981', secondary: 'white' } } }} />)
    const options = { id: 'save' }
    act(() => { toast.loading('Saving', options) })
    expect(document.querySelector('.pos-toast-success')).toBeNull()
    act(() => { toast.error('Failed', options) })
    expect(document.querySelector('.pos-toast-success')).toBeNull()
    act(() => { toast.success('Saved', options) })
    expect(screen.getByRole('status')).toHaveTextContent('Saved')
    expect(document.querySelector('.pos-toast-success circle')).toHaveAttribute('fill', '#10B981')
    act(() => { toast.success('Sent', { ...options, icon: <span>Custom</span> }) })
    expect(screen.getByText('Custom')).toBeInTheDocument()
    expect(document.querySelector('.pos-toast-success')).toBeNull()
  })
})
