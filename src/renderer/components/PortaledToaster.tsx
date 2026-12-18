import React from 'react'
import { createPortal } from 'react-dom'
import { ToastBar, Toaster, type IconTheme } from 'react-hot-toast'

type PortaledToasterProps = React.ComponentProps<typeof Toaster>

function SuccessMark({ theme }: { theme?: IconTheme }) {
  return (
    <svg className="pos-toast-success" aria-hidden="true" width="20" height="20" viewBox="0 0 20 20">
      <circle cx="10" cy="10" r="10" fill={theme?.primary ?? '#16a34a'} />
      <path d="m5.5 10 3 3 6-6" fill="none" stroke={theme?.secondary ?? 'white'}
        strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  )
}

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
      <Toaster {...props}>
        {props.children ?? ((toast) => (
          <ToastBar
            toast={toast.type === 'success' && toast.icon === undefined
              ? { ...toast, icon: <SuccessMark theme={toast.iconTheme} /> }
              : toast}
            position={toast.position ?? props.position}
            // Let the library measure the hidden bar before starting its entrance.
            style={toast.height ? {
              willChange: 'auto',
              animation: toast.visible ? 'var(--pos-toast-in, none)' : 'var(--pos-toast-out, none)',
              opacity: toast.visible ? 1 : 0,
            } : undefined}
          />
        ))}
      </Toaster>
    </div>,
    document.body,
  )
}

export default PortaledToaster
