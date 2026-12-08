import React from 'react'
import { createPortal } from 'react-dom'
import { Toaster } from 'react-hot-toast'

type PortaledToasterProps = React.ComponentProps<typeof Toaster>

/**
 * Keeps app notifications outside transformed layout stacking contexts.
 * Settings modals are portaled to document.body, so their diagnostics must be
 * portaled to the same root in order for the configured z-index to take effect.
 */
export const PortaledToaster: React.FC<PortaledToasterProps> = (props) => {
  if (typeof document === 'undefined') return null
  // `data-till-notices` keeps the notices pressable over an open window. The press takes no focus, so the caret
  // stays in the field being typed in; no notice holds a field of its own.
  return createPortal(
    <div data-till-notices onMouseDown={event => event.preventDefault()}>
      <Toaster {...props} />
    </div>,
    document.body,
  )
}

export default PortaledToaster
