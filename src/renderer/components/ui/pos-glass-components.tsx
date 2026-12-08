'use client'

import { X } from 'lucide-react';
import React from 'react'
import {
  applyModalOrigin,
  installModalOriginTracking,
  registerOpenGlassModal,
  takeOverBackdrop,
  type OpenGlassModal,
} from './modal-origin'
import ReactDOM from 'react-dom'
import { cn } from '../../utils/cn'
import { useI18n } from '../../contexts/i18n-context'
import { CashierRecoveryContext, useCashierOperationsLocked, useCashierPortalProps } from '../../contexts/cashier-gate-context'
import { useBlockerRegistration } from '../../hooks/useBlockerRegistration'

// Import the glassmorphism CSS
import '../../styles/glassmorphism.css'

// Note: cn utility function is imported above

/**
 * True when the webview itself holds focus. When a native OS menu (e.g. the Tauri
 * app menu bar / Edit dropdown) opens over the webview, the webview loses focus
 * (`document.hasFocus()` is false) yet an Escape keydown can still reach our
 * document-level listener and wrongly dismiss the React modal behind the native
 * menu. Escape must dismiss only the native menu in that case. Treat a missing
 * `hasFocus` (SSR/tests) as focused so we never suppress normal Escape behavior.
 */
const webviewHasFocus = (): boolean => {
  if (typeof document === 'undefined' || typeof document.hasFocus !== 'function') {
    return true
  }
  return document.hasFocus()
}

/**
 * Shared background accessibility isolation for open glass modals.
 *
 * Live QA found that with a glass modal open (e.g. Settings via LiquidGlassModal),
 * the Windows accessibility tree still exposed the background POS app (sidebar,
 * order tabs, order rows, New Order) before/around the modal — breaking modal
 * containment. While ANY glass modal (POSGlassModal / LiquidGlassModal) is mounted,
 * every `document.body` child that is NOT a modal viewport root is hidden from
 * assistive tech (`aria-hidden`) and made unfocusable (`inert`, where supported).
 *
 * Multiple/nested modals are handled with a module-level ref count plus a saved-state
 * map: the original `aria-hidden`/`inert` of each touched element is captured exactly
 * once and only restored when the LAST glass modal releases — so closing a nested
 * dialog never un-hides the app while another glass modal is still open, and we never
 * restore a state that a different modal imposed. Modal viewport roots carry
 * `data-liquid-glass-modal-viewport` and are always skipped, so sibling/nested dialogs
 * stay reachable.
 */
// Exported so other app-level modals (e.g. TableActionModal) can mark their own portal
// root as a viewport root and reuse the shared isolation below instead of duplicating it.
export const MODAL_VIEWPORT_ATTR = 'data-liquid-glass-modal-viewport'

// Body children above every window that take presses while one is open: the till's notices, whose press fell
// through to the window's backdrop and closed the window (07/12/2026), and the support bar, whose End button
// staff may press at any moment.
const ABOVE_WINDOWS = '[data-till-notices], [data-support-banner-host]'

interface SavedBackgroundA11yState {
  ariaHidden: string | null
  inert: boolean
}

let backgroundIsolationCount = 0
const backgroundIsolationSaved = new Map<HTMLElement, SavedBackgroundA11yState>()

const supportsInert = (): boolean =>
  typeof HTMLElement !== 'undefined' && 'inert' in HTMLElement.prototype

const getInert = (node: HTMLElement): boolean =>
  (node as HTMLElement & { inert?: boolean }).inert === true

const setInert = (node: HTMLElement, value: boolean): void => {
  ;(node as HTMLElement & { inert?: boolean }).inert = value
}

// Hide every non-modal body child from AT + focus. Idempotent: a child already saved
// by an earlier modal is left as-is (its ORIGINAL state stays captured), and modal
// viewport roots are never touched. Re-scans on each call so a modal that mounts after
// the first one also isolates any body children that appeared in the meantime.
const applyBackgroundIsolation = (): void => {
  if (typeof document === 'undefined' || !document.body) return
  const canInert = supportsInert()
  Array.from(document.body.children).forEach((node) => {
    if (!(node instanceof HTMLElement)) return
    if (node.hasAttribute(MODAL_VIEWPORT_ATTR)) return
    if (node.matches(ABOVE_WINDOWS)) return
    if (backgroundIsolationSaved.has(node)) return
    backgroundIsolationSaved.set(node, {
      ariaHidden: node.getAttribute('aria-hidden'),
      inert: canInert ? getInert(node) : false,
    })
    node.setAttribute('aria-hidden', 'true')
    if (canInert) setInert(node, true)
  })
}

// Restore every touched element to its captured state and clear the map.
const restoreBackgroundIsolation = (): void => {
  const canInert = supportsInert()
  backgroundIsolationSaved.forEach((saved, node) => {
    if (saved.ariaHidden === null) {
      node.removeAttribute('aria-hidden')
    } else {
      node.setAttribute('aria-hidden', saved.ariaHidden)
    }
    if (canInert) setInert(node, saved.inert)
  })
  backgroundIsolationSaved.clear()
}

const acquireBackgroundIsolation = (): void => {
  backgroundIsolationCount += 1
  document.body.classList.add('pos-modal-open')
  applyBackgroundIsolation()
}

const releaseBackgroundIsolation = (): void => {
  backgroundIsolationCount = Math.max(0, backgroundIsolationCount - 1)
  if (backgroundIsolationCount === 0) {
    document.body.classList.remove('pos-modal-open')
    restoreBackgroundIsolation()
  }
}

/**
 * Isolates the background app from assistive tech while a glass modal is active.
 * Acquires on mount/activation and releases on cleanup; the ref count keeps the app
 * isolated until the last glass modal closes.
 */
export const useBackgroundAccessibilityIsolation = (active: boolean): void => {
  React.useEffect(() => {
    if (!active || typeof document === 'undefined') return
    acquireBackgroundIsolation()
    return () => {
      releaseBackgroundIsolation()
    }
  }, [active])
}

// POS Glass Card Component - Optimized for touch
interface POSGlassCardProps extends React.HTMLAttributes<HTMLDivElement> {
  children: React.ReactNode
  variant?: 'primary' | 'secondary' | 'success' | 'warning' | 'error' | 'info' | 'pending' | 'preparing' | 'ready'
  size?: 'compact' | 'default' | 'large'
  className?: string
  onClick?: (e: React.MouseEvent<HTMLDivElement>) => void
  isSelected?: boolean
  isLoading?: boolean
}

export const POSGlassCard = React.forwardRef<HTMLDivElement, POSGlassCardProps>(
  ({
    children,
    variant = 'primary',
    size = 'default',
    className = '',
    onClick,
    isSelected = false,
    isLoading = false,
    ...props
  }, ref) => {
    const baseClasses = 'liquid-glass-modal-card'
    const variantClass = `liquid-glass-modal-${variant}`
    const interactiveClass = onClick ? 'pos-glass-interactive' : ''
    const selectedClass = isSelected ? 'ring-2 ring-(--pos-s-sel-bg)' : ''
    const loadingClass = isLoading ? 'animate-pulse' : ''
    const sizeClasses = {
      compact: 'p-3',
      default: 'p-4',
      large: 'p-6'
    }

    const combinedClasses = cn(
      baseClasses,
      variantClass,
      interactiveClass,
      selectedClass,
      loadingClass,
      sizeClasses[size],
      className
    )

    return (
      <div
        ref={ref}
        className={combinedClasses}
        onClick={onClick}
        role={onClick ? 'button' : undefined}
        tabIndex={onClick ? 0 : undefined}
        onKeyDown={
          onClick
            ? e => {
              if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault()
                onClick(e as unknown as React.MouseEvent<HTMLDivElement>)
              }
            }
            : undefined
        }
        {...props}
      >
        {isLoading && (
          <div className="absolute inset-0 flex items-center justify-center bg-white bg-opacity-20 rounded-inherit">
            <div className="w-6 h-6 border-2 border-white border-t-transparent rounded-full animate-spin"></div>
          </div>
        )}
        {children}
      </div>
    )
  }
)

POSGlassCard.displayName = 'POSGlassCard'

// POS Glass Button Component - Touch-optimized
interface POSGlassButtonProps extends React.ButtonHTMLAttributes<HTMLButtonElement> {
  children: React.ReactNode
  variant?: 'primary' | 'secondary' | 'success' | 'warning' | 'error' | 'info'
  size?: 'default' | 'large' | 'xl'
  loading?: boolean
  className?: string
  icon?: React.ReactNode
  fullWidth?: boolean
}

export const POSGlassButton = React.forwardRef<HTMLButtonElement, POSGlassButtonProps>(
  (
    {
      children,
      variant = 'primary',
      size = 'default',
      disabled = false,
      loading = false,
      className = '',
      icon,
      fullWidth = false,
      ...props
    },
    ref
  ) => {
    const baseClasses = 'liquid-glass-modal-button'
    const variantClass = variant !== 'primary' ? `liquid-glass-modal-${variant}` : ''
    const sizeClasses = {
      default: 'liquid-glass-modal-button',
      large: 'liquid-glass-modal-button-large',
      xl: 'liquid-glass-modal-button-xl'
    }
    const widthClass = fullWidth ? 'w-full' : ''

    const combinedClasses = cn(
      sizeClasses[size],
      variantClass,
      widthClass,
      className
    )

    return (
      <button
        ref={ref}
        className={combinedClasses}
        disabled={disabled || loading}
        aria-disabled={disabled || loading}
        {...props}
      >
        {loading && (
          <div className="w-5 h-5 border-2 border-current border-t-transparent rounded-full animate-spin"></div>
        )}
        {!loading && icon && <span className="shrink-0">{icon}</span>}
        {/* No flex-1 on the label: a growing span fills the button and defeats the
            base `justify-content: center`, pinning the icon left. Content-sized span
            lets icon + label center as one optical group (command-button alignment).
            Icon↔label spacing comes from the base `.liquid-glass-modal-button` gap. */}
        <span className="min-w-0">{children}</span>
      </button>
    )
  }
)

POSGlassButton.displayName = 'POSGlassButton'

// POS Glass Input Component - Touch-friendly
interface POSGlassInputProps extends React.InputHTMLAttributes<HTMLInputElement> {
  className?: string
  label?: string
  error?: string
  icon?: React.ReactNode
}

export const POSGlassInput = React.forwardRef<HTMLInputElement, POSGlassInputProps>(
  ({ className = '', label, error, icon, ...props }, ref) => {
    return (
      <div className="space-y-2">
        {label && (
          <label className="block text-sm font-medium pos-glass-text-primary">
            {label}
          </label>
        )}
        <div className="relative">
          {icon && (
            <div className="absolute left-3 top-1/2 transform -translate-y-1/2 pos-glass-text-muted">
              {icon}
            </div>
          )}
          <input
            ref={ref}
            className={cn(
              'liquid-glass-modal-input',
              icon ? 'pl-10' : undefined,
              error ? 'border-red-500 focus:border-red-500' : undefined,
              className
            )}
            {...props}
          />
        </div>
        {error && (
          <p className="text-sm text-red-600">{error}</p>
        )}
      </div>
    )
  }
)

POSGlassInput.displayName = 'POSGlassInput'

// POS Glass PIN Input Component - Specialized for PIN entry
interface POSGlassPINInputProps {
  value: string
  onChange: (value: string) => void
  length?: number
  className?: string
  disabled?: boolean
}

export const POSGlassPINInput: React.FC<POSGlassPINInputProps> = ({
  value,
  onChange,
  length = 4,
  className = '',
  disabled = false
}) => {
  const inputRefs = React.useRef<(HTMLInputElement | null)[]>([])

  const handleChange = (index: number, inputValue: string) => {
    if (inputValue.length > 1) return

    const newValue = value.split('')
    newValue[index] = inputValue

    const finalValue = newValue.join('').slice(0, length)
    onChange(finalValue)

    // Move to next input
    if (inputValue && index < length - 1) {
      inputRefs.current[index + 1]?.focus()
    }
  }

  const handleKeyDown = (index: number, e: React.KeyboardEvent) => {
    if (e.key === 'Backspace' && !value[index] && index > 0) {
      inputRefs.current[index - 1]?.focus()
    }
  }

  return (
    <div data-support-secret className={cn("flex gap-3 justify-center", className)}>
      {Array.from({ length }, (_, index) => (
        <input
          key={index}
          ref={el => { inputRefs.current[index] = el }}
          type="tel"
          maxLength={1}
          value={value[index] || ''}
          onChange={e => handleChange(index, e.target.value)}
          onKeyDown={e => handleKeyDown(index, e)}
          className="liquid-glass-modal-input text-center"
          disabled={disabled}
          inputMode="numeric"
          pattern="[0-9]*"
        />
      ))}
    </div>
  )
}

// POS Glass Modal Component - Touch-optimized
interface POSGlassModalProps {
  isOpen: boolean
  onClose: () => void
  title?: string
  children: React.ReactNode
  className?: string
  size?: 'sm' | 'md' | 'lg' | 'xl' | 'full'
  closeOnBackdrop?: boolean
}

export const POSGlassModal: React.FC<POSGlassModalProps> = ({
  isOpen,
  onClose,
  title,
  children,
  className = '',
  size = 'md',
  closeOnBackdrop = true
}) => {
  const { t } = useI18n();
  const cashierPortalProps = useCashierPortalProps();
  const previousOverflowRef = React.useRef<string>('');
  const blockerId = React.useId();
  const titleId = React.useId();
  const blockerMetadata = React.useMemo(
    () => ({
      size,
      title: title || null,
      closeOnBackdrop,
    }),
    [closeOnBackdrop, size, title],
  );

  useBlockerRegistration({
    id: `pos-glass-modal:${blockerId}`,
    label: title ? `POSGlassModal:${title}` : 'POSGlassModal',
    source: 'shared-modal',
    active: isOpen,
    metadata: blockerMetadata,
  });

  // Handle escape key
  React.useEffect(() => {
    if (!isOpen || cashierPortalProps.inert) return;
    const handleEscape = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && isOpen && webviewHasFocus()) {
        onClose()
      }
    }

    if (isOpen) {
      document.addEventListener('keydown', handleEscape)
      // Store previous overflow value and prevent body scroll when modal is open
      previousOverflowRef.current = document.body.style.overflow
      document.body.style.overflow = 'hidden'
    }

    return () => {
      document.removeEventListener('keydown', handleEscape)
      // Restore previous overflow value
      document.body.style.overflow = previousOverflowRef.current
    }
  }, [isOpen, onClose, cashierPortalProps.inert])

  // While open, hide the background POS app from assistive tech + focus (shared, ref-counted).
  useBackgroundAccessibilityIsolation(isOpen && !cashierPortalProps.inert)

  if (!isOpen || typeof document === 'undefined') return null

  const sizeClasses = {
    sm: 'max-w-lg', // Increased from md
    md: 'max-w-2xl', // Increased from lg
    lg: 'max-w-4xl', // Increased from 2xl
    xl: 'max-w-6xl', // Increased from 4xl
    full: 'max-w-[96vw] max-h-[92vh]' // Slightly larger
  }

  const modalContent = (
    <div {...cashierPortalProps} className="liquid-glass-modal-viewport" data-liquid-glass-modal-viewport>
      <div
        className="liquid-glass-modal-backdrop"
        onClick={closeOnBackdrop ? onClose : undefined}
        aria-hidden="true"
      />

      <div
        className={cn('liquid-glass-modal-shell p-6', sizeClasses[size], className)}
        role="dialog"
        aria-modal="true"
        aria-labelledby={title ? titleId : undefined}
      >
        {title && (
          <div className="flex items-center justify-between mb-4">
            <h2 id={titleId} className="text-2xl font-bold pos-glass-text-primary">
              {title}
            </h2>
            <button
              onClick={onClose}
              className="liquid-glass-modal-close"
              aria-label={t('common.actions.close')}
            >
              <X className="h-5 w-5" aria-hidden="true" />
            </button>
          </div>
        )}
        {children}
      </div>
    </div>
  )

  return ReactDOM.createPortal(modalContent, document.body)
}

/**
 * LiquidGlassModal - Enhanced modal component with liquid glass effects and full accessibility
 * 
 * A modern modal component featuring:
 * - Liquid glassmorphism design with advanced blur and saturation effects
 * - Automatic focus trap with keyboard navigation (Tab/Shift+Tab, Escape)
 * - Smooth enter/exit animations
 * - Theme-aware styling (responds to light/dark theme automatically)
 * - Full accessibility support (ARIA attributes, role="dialog", focus management)
 * - Body scroll lock when open
 * - Configurable backdrop and escape key behavior
 * 
 * @component
 * @example
 * ```tsx
 * import { LiquidGlassModal } from './pos-glass-components';
 * 
 * function MyComponent() {
 *   const [isOpen, setIsOpen] = useState(false);
 * 
 *   return (
 *     <>
 *       <button onClick={() => setIsOpen(true)}>Open Modal</button>
 *       
 *       <LiquidGlassModal
 *         isOpen={isOpen}
 *         onClose={() => setIsOpen(false)}
 *         title={t('examples.customerDetails')}
 *         size="md"
 *         closeOnBackdrop={true}
 *         closeOnEscape={true}
 *       >
 *         <div className="space-y-4">
 *           <p>Modal content goes here</p>
 *           <button onClick={() => setIsOpen(false)}>Close</button>
 *         </div>
 *       </LiquidGlassModal>
 *     </>
 *   );
 * }
 * ```
 * 
 * @example
 * ```tsx
 * // Modal without title (custom header)
 * <LiquidGlassModal isOpen={isOpen} onClose={onClose}>
 *   <div className="mb-6">
 *     <h2 className="text-2xl font-bold">Custom Header</h2>
 *     <p className="text-sm text-gray-500">With subtitle</p>
 *   </div>
 *   <div>Content...</div>
 * </LiquidGlassModal>
 * ```
 * 
 * @example
 * ```tsx
 * // Large modal with custom styling
 * <LiquidGlassModal
 *   isOpen={isOpen}
 *   onClose={onClose}
 *   title={t('examples.orderDetails')}
 *   size="xl"
 *   className="max-h-[90vh]"
 *   closeOnBackdrop={false}
 * >
 *   <div className="overflow-y-auto">
 *     [Scrollable content]
 *   </div>
 * </LiquidGlassModal>
 * ```
 * 
 * @see {@link https://www.w3.org/WAI/ARIA/apg/patterns/dialog-modal/} ARIA Dialog Pattern
 * @see {@link ../../styles/glassmorphism.css} Liquid Glass CSS Styles
 */
/**
 * Props for the LiquidGlassModal component
 */
interface LiquidGlassModalProps {
  modalId?: string;
  /** Only check-in/checkout, Z completion and setup/support recovery. */
  recoveryAccess?: boolean;
  /** Disable backdrop sampling for frequently used, dense POS workflows. */
  blur?: boolean;
  /**
   * Controls the visibility of the modal
   * @required
   */
  isOpen: boolean;

  /**
   * Callback function called when the modal should close
   * Triggered by:
   * - Escape key press (if closeOnEscape is true)
   * - Backdrop click (if closeOnBackdrop is true)
   * - Close button click (if title is provided)
   * @required
   */
  onClose: () => void;

  /**
   * Modal title displayed in the header
   * When provided, automatically renders a header with title and close button
   * When omitted, no header is rendered (use for custom headers)
   * @optional
   */
  title?: string;

  /**
   * Modal content
   * @required
   */
  children: React.ReactNode;

  /**
   * Custom header content. When provided, replaces the default title header.
   */
  header?: React.ReactNode;

  /**
   * Optional footer content rendered below the scrollable body.
   */
  footer?: React.ReactNode;

  /**
   * Additional CSS classes applied to the modal shell
   * Useful for custom sizing, positioning, or styling
   * @optional
   * @example className="max-h-[90vh] overflow-y-auto"
   */
  className?: string;

  /**
   * Additional CSS classes applied to the modal content wrapper
   */
  contentClassName?: string;

  /**
   * Accessible label when no title is provided
   */
  ariaLabel?: string;

  /**
   * Modal size variant
   * - 'sm': max-w-md (small forms, confirmations)
   * - 'md': max-w-lg (standard forms) [default]
   * - 'lg': max-w-2xl (complex forms, lists)
   * - 'xl': max-w-4xl (wide tables, grids)
   * - 'full': max-w-[95vw] max-h-[95vh] (full-screen experiences)
   * @optional
   * @default 'md'
   */
  size?: 'sm' | 'md' | 'lg' | 'xl' | 'full';

  /**
   * Whether clicking the backdrop (outside the modal) closes the modal
   * Set to false for critical flows (payments, data entry) to prevent accidental closes
   * @optional
   * @default true
   */
  closeOnBackdrop?: boolean;

  /**
   * Whether pressing the Escape key closes the modal
   * Set to false during processing states to prevent interruption
   * @optional
   * @default true
   */
  closeOnEscape?: boolean;

  /**
   * Controls who owns the close lifecycle.
   * `internal` runs the shared modal's exit animation before notifying `onClose`.
   * `request` notifies `onClose` immediately and leaves the dialog mounted until
   * the parent changes `isOpen`, which is useful when closing requires reconciliation.
   * @optional
   * @default 'internal'
   */
  closeMode?: 'internal' | 'request';

  /**
   * Prevents every user-driven close path while keeping the dialog mounted.
   * The header close control remains visible but is disabled for accessibility.
   * @optional
   * @default false
   */
  closeDisabled?: boolean;

  /**
   * Runs synchronously when a user close is accepted (backdrop, Escape or the
   * default header control), before the exit animation or `onClose`, so a caller
   * can fence held work at the moment of intent. Omitted by default.
   * @optional
   */
  onCloseIntent?: () => void;

  /**
   * Optional element ref that should receive focus when the modal opens.
   * Falls back to the first focusable element when not provided.
   */
  initialFocusRef?: React.RefObject<HTMLElement | null>;

  /**
   * Optional primary action to run when Enter is pressed inside the modal.
   * Textareas and focused buttons keep their native keyboard behavior.
   */
  onEnterKey?: () => void;

  /**
   * Enables the Enter primary action while the modal is open.
   * @default true
   */
  enterKeyEnabled?: boolean;
}

// Helper function to get focusable elements
const getFocusableElements = (container: HTMLElement): HTMLElement[] => {
  const selectors = [
    'button:not([disabled])',
    'a[href]',
    'input:not([disabled])',
    'textarea:not([disabled])',
    'select:not([disabled])',
    '[tabindex]:not([tabindex="-1"])'
  ]

  const elements = container.querySelectorAll(selectors.join(', '))

  // Filter to only visible elements
  return Array.from(elements).filter(
    (el) => (el as HTMLElement).offsetParent !== null
  ) as HTMLElement[]
}

// Presses are tracked from start-up, so the first window opened already knows its origin.
installModalOriginTracking()

// Exit animation (liquidModalExit) is 180 ms; this is the latest a close may settle.
const MODAL_EXIT_FALLBACK_MS = 260

export const LiquidGlassModal: React.FC<LiquidGlassModalProps> = ({
  modalId,
  recoveryAccess = false,
  isOpen,
  blur = true,
  onClose,
  title,
  children,
  header,
  footer,
  className = '',
  contentClassName = '',
  size = 'md',
  closeOnBackdrop = true,
  closeOnEscape = true,
  closeMode = 'internal',
  closeDisabled = false,
  onCloseIntent,
  initialFocusRef,
  ariaLabel,
  onEnterKey,
  enterKeyEnabled = true
}) => {
  const { t } = useI18n()
  const inheritedRecovery = React.useContext(CashierRecoveryContext)
  const cashierLocked = useCashierOperationsLocked()
  const isRecovery = recoveryAccess || inheritedRecovery
  const isServerRender = typeof document === 'undefined'
  const containerRef = React.useRef<HTMLDivElement>(null)
  const backdropRef = React.useRef<HTMLDivElement>(null)
  const previousActiveElementRef = React.useRef<HTMLElement | null>(null)
  const previousOverflowRef = React.useRef<string>('')
  const externalClosingRef = React.useRef<boolean>(false)
  const closeFinalizedRef = React.useRef<boolean>(false)
  const enterActionRef = React.useRef(onEnterKey)
  const enterKeyEnabledRef = React.useRef(enterKeyEnabled)
  const closeActionRef = React.useRef(onClose)
  const closeIntentRef = React.useRef(onCloseIntent)
  const closeModeRef = React.useRef(closeMode)
  const closeDisabledRef = React.useRef(closeDisabled)

  const isTopMostDialog = React.useCallback(() => {
    if (cashierLocked && !isRecovery) return false
    if (!containerRef.current) {
      return false
    }

    const dialogs = Array.from(document.querySelectorAll('[role="dialog"]'))
    return dialogs.length === 0 || dialogs[dialogs.length - 1] === containerRef.current
  }, [cashierLocked, isRecovery])

  // Internal state for closing animation
  const [isClosing, setIsClosing] = React.useState(false)
  const [mounted, setMounted] = React.useState(isServerRender ? isOpen : false)
  // True when this window replaced one that was closing: its backdrop skips the fade-in so the
  // dim and blur stay constant across the two (founder 11/11/2026, see modal-origin.ts).
  const [backdropContinued, setBackdropContinued] = React.useState(false)
  const isOpenRef = React.useRef(isOpen)
  isOpenRef.current = isOpen
  const openEntry = React.useMemo<OpenGlassModal>(
    () => ({ isOpen: () => isOpenRef.current, backdrop: () => backdropRef.current }),
    [],
  )
  const blockerId = React.useId()
  const titleId = React.useId()
  const blockerMetadata = React.useMemo(
    () => ({
      size,
      title: title || null,
      ariaLabel: ariaLabel || null,
      closeOnBackdrop,
      closeOnEscape,
    }),
    [ariaLabel, closeOnBackdrop, closeOnEscape, size, title],
  )

  useBlockerRegistration({
    id: `liquid-glass-modal:${blockerId}`,
    label: title ? `LiquidGlassModal:${title}` : 'LiquidGlassModal',
    source: 'shared-modal',
    active: mounted,
    metadata: blockerMetadata,
  })

  // While mounted (incl. the closing animation), hide the background POS app from assistive
  // tech + focus. Shared + ref-counted, so nested glass modals stay reachable and the app is
  // only un-hidden once the last one closes.
  useBackgroundAccessibilityIsolation(mounted && !isServerRender && (!cashierLocked || isRecovery))

  React.useEffect(() => {
    enterActionRef.current = onEnterKey
    enterKeyEnabledRef.current = enterKeyEnabled
  }, [enterKeyEnabled, onEnterKey])

  React.useEffect(() => {
    closeActionRef.current = onClose
    closeIntentRef.current = onCloseIntent
    closeModeRef.current = closeMode
    closeDisabledRef.current = closeDisabled
  }, [closeDisabled, closeMode, onClose, onCloseIntent])

  // Handle close with animation
  // Close intent is read from refs so this callback keeps a stable identity. It is a
  // dependency of the focus/keyboard effect below, and callers overwhelmingly pass an
  // inline `onClose` arrow (101 call sites) -- depending on those props directly made
  // the effect tear down and re-subscribe on every parent render, re-arming the focus
  // timer and yanking the caret out of whatever field was being typed into.
  const handleClose = React.useCallback(() => {
    if (isClosing || closeDisabledRef.current) return

    // An accepted user close: the caller fences held work before any animation.
    closeIntentRef.current?.()

    if (closeModeRef.current === 'request') {
      closeActionRef.current()
      return
    }

    closeFinalizedRef.current = false
    externalClosingRef.current = false
    setIsClosing(true)
  }, [isClosing])

  // Settle a close exactly once, from the exit animation's end or the fallback below.
  const finalizeClose = React.useCallback(() => {
    if (closeFinalizedRef.current) return
    closeFinalizedRef.current = true
    const externallyClosed = externalClosingRef.current
    externalClosingRef.current = false
    setIsClosing(false)
    setMounted(false)
    if (!externallyClosed) closeActionRef.current()
  }, [])

  // Handle animation end
  const handleAnimationEnd = React.useCallback((event: React.AnimationEvent<HTMLDivElement>) => {
    // Only the shell owns close settlement. Ignore descendant animations and
    // finalize once so a parent-driven transition can never become a user close.
    if (event.target !== event.currentTarget || !isClosing) return
    finalizeClose()
  }, [isClosing, finalizeClose])

  // The exit animation is 180 ms. If its animationend never arrives (a hidden or
  // throttled window, a stylesheet override), the close still settles: a modal must
  // never stay on screen, or hold up the next step, because of an animation.
  React.useEffect(() => {
    if (!isClosing) return
    const timer = window.setTimeout(finalizeClose, MODAL_EXIT_FALLBACK_MS)
    return () => window.clearTimeout(timer)
  }, [isClosing, finalizeClose])

  // While mounted, this window is known to the others (backdrop take-over).
  React.useEffect(() => {
    if (!mounted || isServerRender) return
    return registerOpenGlassModal(openEntry)
  }, [mounted, isServerRender, openEntry])

  // Before the first paint: grow out of the control that was pressed, and take over the backdrop
  // of a window this one replaces.
  React.useLayoutEffect(() => {
    if (isServerRender) return
    if (!mounted) {
      setBackdropContinued(false)
      return
    }
    installModalOriginTracking()
    if (containerRef.current) applyModalOrigin(containerRef.current)
    if (takeOverBackdrop(openEntry)) setBackdropContinued(true)
  }, [mounted, isServerRender, openEntry])

  // Sync mounted state with isOpen
  React.useEffect(() => {
    if (isOpen) {
      closeFinalizedRef.current = false
      externalClosingRef.current = false
      setMounted(true)
      setIsClosing(false)
    }
  }, [isOpen])

  // Handle external isOpen changes (parent-driven closure)
  React.useEffect(() => {
    if (!isOpen && mounted && !isClosing) {
      closeFinalizedRef.current = false
      externalClosingRef.current = true
      setIsClosing(true)
    }
  }, [isOpen, mounted, isClosing])

  // Focus management and keyboard navigation
  React.useEffect(() => {
    if (mounted && !isClosing && (!cashierLocked || isRecovery)) {
      // Store currently focused element
      previousActiveElementRef.current = document.activeElement as HTMLElement

      // Store current overflow value
      previousOverflowRef.current = document.body.style.overflow

      // True while a descendant already holds the caret.
      const modalOwnsFocus = () => {
        const active = document.activeElement
        return (
          active instanceof HTMLElement &&
          active !== containerRef.current &&
          containerRef.current?.contains(active) === true
        )
      }

      // Where focus should land when the shell claims it: the caller's preferred field
      // if it is on screen, otherwise the first focusable control.
      const focusPreferredTarget = () => {
        const container = containerRef.current
        if (!container) return

        const preferredFocus = initialFocusRef?.current
        if (preferredFocus && preferredFocus.offsetParent !== null) {
          preferredFocus.focus()
          return
        }

        const focusableElements = getFocusableElements(container)
        if (focusableElements.length > 0) {
          focusableElements[0]?.focus()
        } else {
          container.focus()
        }
      }

      // Focus first focusable element after a brief delay
      const focusTimer = setTimeout(() => {
        // A descendant may already own the caret by now: React applies `autoFocus`
        // during the mount commit, and some panels focus their own field from a layout
        // effect -- both land before this 50ms timer. Firing unconditionally stole
        // focus off a half-typed field and parked it on the header's close button (the
        // first focusable in the shell), so the operator's first keystroke registered
        // and every one after it went nowhere. Only claim focus if nothing inside has it.
        if (modalOwnsFocus()) return
        focusPreferredTarget()
      }, 50)

      // Handle Escape key
      const handleEscape = (e: KeyboardEvent) => {
        if (e.key !== 'Escape' || !closeOnEscape || !isTopMostDialog() || !webviewHasFocus()) return

        e.preventDefault()
        handleClose()
      }

      // Handle Tab key for focus trap on document
      const handleTabKey = (e: KeyboardEvent) => {
        if (e.key !== 'Tab') return

        if (!containerRef.current) return

        const focusableElements = getFocusableElements(containerRef.current)
        if (focusableElements.length === 0) return

        const firstElement = focusableElements[0]
        const lastElement = focusableElements[focusableElements.length - 1]
        const activeElement = document.activeElement

        // Shift+Tab on first element: focus last element
        if (e.shiftKey && activeElement === firstElement) {
          e.preventDefault()
          lastElement?.focus()
        }
        // Tab on last element: focus first element
        else if (!e.shiftKey && activeElement === lastElement) {
          e.preventDefault()
          firstElement?.focus()
        }
      }

      const handleEnterKey = (e: KeyboardEvent) => {
        if (
          e.key !== 'Enter' ||
          e.repeat ||
          e.defaultPrevented ||
          e.altKey ||
          e.ctrlKey ||
          e.metaKey ||
          e.shiftKey ||
          !isTopMostDialog()
        ) {
          return
        }

        const enterAction = enterActionRef.current
        if (!enterKeyEnabledRef.current || !enterAction) {
          return
        }

        const target = e.target
        if (!(target instanceof HTMLElement) || !containerRef.current?.contains(target)) {
          return
        }

        if (
          target instanceof HTMLTextAreaElement ||
          target instanceof HTMLButtonElement ||
          target instanceof HTMLAnchorElement ||
          target instanceof HTMLSelectElement ||
          target.isContentEditable
        ) {
          return
        }

        e.preventDefault()
        e.stopPropagation()
        enterAction()
      }

      // Handle focusin to redirect focus back to modal if it escapes
      const handleFocusIn = (e: FocusEvent) => {
        const container = containerRef.current
        if (!container) return

        const target = e.target as Node;

        // Don't trap focus if target is in another modal (nested modals)
        const isInAnotherModal = target instanceof Element &&
          target.closest('[role="dialog"]') &&
          !container.contains(target);

        if (isInAnotherModal) {
          return; // Let the nested modal handle its own focus
        }

        if (container.contains(target)) return

        e.preventDefault();
        e.stopPropagation();

        // Focus falls to the body whenever the focused control is merely removed -- which
        // a modal does to itself on every step swap (the check-in panes animate in and
        // out). Re-arming the close button there put a destructive control under the
        // operator's next Enter, mid-form. Park focus on the dialog instead: still
        // trapped, nothing armed, and Tab still walks into the first field.
        if (target === document.body) {
          container.focus()
          return
        }

        focusPreferredTarget()
      }

      // Add event listeners
      document.addEventListener('keydown', handleEscape)
      document.addEventListener('keydown', handleTabKey)
      document.addEventListener('keydown', handleEnterKey)
      document.addEventListener('focusin', handleFocusIn)

      // Set body scroll lock
      document.body.style.overflow = 'hidden'

      return () => {
        clearTimeout(focusTimer)
        document.removeEventListener('keydown', handleEscape)
        document.removeEventListener('keydown', handleTabKey)
        document.removeEventListener('keydown', handleEnterKey)
        document.removeEventListener('focusin', handleFocusIn)
        document.body.style.overflow = previousOverflowRef.current
        // Parent-owned dialogs can be removed in the same commit as their action.
        // In that case the !mounted branch never runs. Restore after the commit,
        // allowing any replacement dialog to claim focus first.
        const previous = previousActiveElementRef.current
        setTimeout(() => {
          if (previous?.isConnected && document.querySelectorAll('[role="dialog"]').length === 0 &&
              (!document.activeElement || document.activeElement === document.body)) {
            previous.focus()
          }
        }, 0)
      }
    } else if (!mounted) {
      const activeElement = document.activeElement as HTMLElement | null
      const focusAlreadyInsideDialog =
        activeElement instanceof Element && Boolean(activeElement.closest('[role="dialog"]'))
      const anotherDialogIsOpen =
        document.querySelectorAll('[role="dialog"]').length > 0

      // Do not steal focus from another modal that is already open and focused.
      if (!focusAlreadyInsideDialog && !anotherDialogIsOpen) {
        previousActiveElementRef.current?.focus()
      }
    }
  }, [mounted, isClosing, closeOnEscape, handleClose, initialFocusRef, isTopMostDialog, cashierLocked, isRecovery])

  // Early return if not mounted
  if (!mounted) return null

  // Size classes mapping - Larger modals for better UX
  const sizeClasses = {
    sm: 'max-w-lg', // Increased from md
    md: 'max-w-2xl', // Increased from lg
    lg: 'max-w-4xl', // Increased from 2xl
    xl: 'max-w-6xl', // Increased from 4xl
    full: 'max-w-[96vw] max-h-[92vh]' // Slightly larger
  }

  const showDefaultHeader = !header && !!title;

  const modalContent = (
    <div className={cn('liquid-glass-modal-viewport', !blur && 'liquid-glass-modal-viewport--solid')} data-liquid-glass-modal-viewport
      data-cashier-recovery={isRecovery ? 'true' : undefined}
      inert={cashierLocked && !isRecovery}
      aria-hidden={cashierLocked && !isRecovery || undefined}
      style={{ zIndex: isRecovery ? 2147483100 : undefined, visibility: cashierLocked && !isRecovery ? 'hidden' : undefined }}>
      {/* Backdrop */}
      <div
        ref={backdropRef}
        className={cn(
          'liquid-glass-modal-backdrop',
          backdropContinued && 'liquid-glass-modal-backdrop--continued',
          isClosing && 'leaving',
        )}
        onClick={closeOnBackdrop ? handleClose : undefined}
        aria-hidden="true"
      />

      {/* Modal container */}
      <div
        ref={containerRef}
        id={modalId}
        className={cn('liquid-glass-modal-shell flex flex-col', sizeClasses[size], isClosing && 'leaving', className)}
        role="dialog"
        aria-modal="true"
        aria-labelledby={showDefaultHeader ? titleId : undefined}
        aria-label={!showDefaultHeader ? (ariaLabel || title) : undefined}
        tabIndex={-1}
        onAnimationEnd={handleAnimationEnd}
      >
        {/* Title section - fixed at top */}
        {/* Title section - fixed at top */}
        {showDefaultHeader && (
          <div className="liquid-glass-modal-header">
            <h2
              id={titleId}
              className="liquid-glass-modal-title"
            >
              {title}
            </h2>
            <button
              onClick={handleClose}
              disabled={closeDisabled}
              aria-disabled={closeDisabled}
              className="liquid-glass-modal-close disabled:cursor-not-allowed disabled:opacity-50"
              aria-label={t('common.actions.close')}
            >
              <svg className="w-5 h-5" fill="none" stroke="currentColor" viewBox="0 0 24 24">
                <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M6 18L18 6M6 6l12 12" />
              </svg>
            </button>
          </div>
        )}
        {header && header}

        {/* Content wrapper with scroll - prevent horizontal overflow from button hover effects */}
        <div className={cn("liquid-glass-modal-content scrollbar-hide overflow-x-hidden", !title && !header && "pt-8", contentClassName)}>
          {/* Children content */}
          {children}
        </div>

        {footer && (
          <div className="shrink-0">
            {footer}
          </div>
        )}
      </div>
    </div>
  )

  if (isServerRender) {
    return modalContent
  }

  return ReactDOM.createPortal(<CashierRecoveryContext.Provider value={isRecovery}>{modalContent}</CashierRecoveryContext.Provider>, document.body)
}

LiquidGlassModal.displayName = 'LiquidGlassModal'

/**
 * Implementation Notes:
 * 
 * Focus Management:
 * - Stores the previously focused element on mount
 * - Focuses the first focusable element in the modal after a 50ms delay
 * - Restores focus to the previous element on unmount
 * - Traps focus within the modal using Tab/Shift+Tab handlers
 * - Redirects escaped focus back to the modal using focusin listener
 * 
 * Keyboard Navigation:
 * - Escape key: Closes modal (if closeOnEscape is true)
 * - Tab: Cycles forward through focusable elements
 * - Shift+Tab: Cycles backward through focusable elements
 * - Focus wraps from last to first element and vice versa
 * 
 * Animations:
 * - Uses internal isClosing state for exit animations
 * - Animations defined in glassmorphism.css (.leaving class)
 * - onAnimationEnd triggers actual unmount after animation completes
 * 
 * Body Scroll Lock:
 * - Sets document.body.style.overflow = 'hidden' when modal opens
 * - Stores previous overflow value to restore on close
 * - Prevents background scrolling while modal is open
 * 
 * Theme Awareness:
 * - No manual theme handling required
 * - CSS variables in glassmorphism.css respond to .dark class on document root
 * - Theme changes are reflected immediately via CSS
 * 
 * Accessibility:
 * - role="dialog" and aria-modal="true" for screen readers
 * - aria-labelledby links to title element (if title provided)
 * - Focus trap prevents keyboard users from accessing background content
 * - Escape key provides standard close mechanism
 * - Close button has aria-label for screen readers
 */

// POS Glass Container - Generic container with glass effect
interface POSGlassContainerProps extends React.HTMLAttributes<HTMLDivElement> {
  children: React.ReactNode
  variant?: 'primary' | 'secondary'
  className?: string
  padding?: 'none' | 'sm' | 'md' | 'lg'
}

export const POSGlassContainer = React.forwardRef<HTMLDivElement, POSGlassContainerProps>(
  ({ children, variant = 'primary', className = '', padding = 'md', ...props }, ref) => {
    const baseClasses = 'liquid-glass-modal-card'
    const variantClass = `liquid-glass-modal-${variant}`
    const paddingClasses = {
      none: '',
      sm: 'p-3',
      md: 'p-4',
      lg: 'p-6'
    }

    const combinedClasses = cn(
      baseClasses,
      variantClass,
      paddingClasses[padding],
      className
    )

    return (
      <div ref={ref} className={combinedClasses} {...props}>
        {children}
      </div>
    )
  }
)

POSGlassContainer.displayName = 'POSGlassContainer'

// POS Glass Switch -- the single shared on/off switch for Settings / peripheral / payment toggles.
// ONE fixed visible geometry everywhere (58x34 pill, 28px white knob, 3px inset, 24px travel) so no
// button/native/pseudo differences can make switches look uneven across screens. ON = semantic green
// glass + soft green glow; OFF = neutral grey glass (light + dark); amber keyboard-focus ring; active
// tap scale; no hover; never a yellow ON. Rendered as a button[role=switch]; a transparent >=44px touch
// target wraps the fixed-size visible pill (the pill never changes size).
interface POSGlassSwitchProps {
  checked: boolean
  onChange?: (next: boolean) => void
  disabled?: boolean
  id?: string
  'aria-label'?: string
  'aria-labelledby'?: string
  className?: string
}

export const POSGlassSwitch: React.FC<POSGlassSwitchProps> = ({
  checked,
  onChange,
  disabled = false,
  id,
  'aria-label': ariaLabel,
  'aria-labelledby': ariaLabelledby,
  className = ''
}) => (
  <button
    type="button"
    role="switch"
    id={id}
    aria-checked={checked}
    aria-label={ariaLabel}
    aria-labelledby={ariaLabelledby}
    disabled={disabled}
    onClick={() => { if (!disabled) onChange?.(!checked) }}
    className={cn(
      'pos-glass-switch group inline-flex min-h-touch min-w-touch shrink-0 items-center justify-center border-0 bg-transparent p-0 focus:outline-hidden disabled:cursor-not-allowed disabled:opacity-50',
      className
    )}
  >
    {/* Visible pill -- fixed geometry, identical markup for every switch */}
    <span
      className={cn(
        // Solid (UI audit wave 7): opaque track; "on" is the solid brand yellow (founder 30/10), no glass.
        'relative inline-flex h-[34px] w-[58px] shrink-0 rounded-full border transition-all duration-200 group-active:scale-95 group-focus-visible:ring-2 group-focus-visible:ring-amber-700 dark:group-focus-visible:ring-amber-300',
        checked
          ? 'border-yellow-500 bg-yellow-400 dark:border-yellow-400 dark:bg-yellow-400'
          : 'border-zinc-500 bg-zinc-100 dark:border-zinc-500 dark:bg-zinc-800'
      )}
    >
      <span
        className={cn(
          // A short ease-out on the knob, no overshoot (reduce-motion turns it off with every transition).
          'absolute top-[3px] inset-s-[3px] h-7 w-7 rounded-full bg-white shadow-sm transition-transform duration-200 ease-[cubic-bezier(0.2,0.8,0.2,1)]',
          checked ? 'translate-x-[24px] rtl:translate-x-[-24px] dark:bg-zinc-900' : 'translate-x-0 dark:bg-zinc-400'
        )}
      />
    </span>
  </button>
)

POSGlassSwitch.displayName = 'POSGlassSwitch'

// POS Glass Toggle Switch - labelled row wrapper around the shared POSGlassSwitch (same visible switch).
interface POSGlassToggleProps {
  checked: boolean
  onChange: (checked: boolean) => void
  label?: string
  description?: string
  disabled?: boolean
  className?: string
}

export const POSGlassToggle: React.FC<POSGlassToggleProps> = ({
  checked,
  onChange,
  label,
  description,
  disabled = false,
  className = ''
}) => {
  return (
    <div className={cn("flex items-center justify-between", className)}>
      <div className="flex-1">
        {label && (
          <div className="font-medium pos-glass-text-primary">{label}</div>
        )}
        {description && (
          <div className="text-sm pos-glass-text-secondary">{description}</div>
        )}
      </div>
      <POSGlassSwitch checked={checked} onChange={onChange} disabled={disabled} aria-label={label} />
    </div>
  )
}

// POS Glass Badge - For status indicators
interface POSGlassBadgeProps {
  children: React.ReactNode
  variant?: 'success' | 'warning' | 'error' | 'info' | 'pending' | 'preparing' | 'ready'
  size?: 'sm' | 'md' | 'lg'
  className?: string
}

export const POSGlassBadge: React.FC<POSGlassBadgeProps> = ({
  children,
  variant = 'info',
  size = 'md',
  className = ''
}) => {
  const sizeClasses = {
    sm: 'text-xs px-2 py-1',
    md: 'text-sm px-3 py-1.5',
    lg: 'text-base px-4 py-2'
  }

  return (
    <span
      className={cn(
        'liquid-glass-modal-card',
        `liquid-glass-modal-${variant}`,
        'rounded-full font-medium inline-flex items-center',
        sizeClasses[size],
        className
      )}
    >
      {children}
    </span>
  )
}

// POS Glass Number Input - For quantities and prices
interface POSGlassNumberInputProps extends Omit<React.InputHTMLAttributes<HTMLInputElement>, 'type'> {
  label?: string
  onIncrement?: () => void
  onDecrement?: () => void
  min?: number
  max?: number
  step?: number
  className?: string
}

export const POSGlassNumberInput = React.forwardRef<HTMLInputElement, POSGlassNumberInputProps>(
  ({
    label,
    onIncrement,
    onDecrement,
    min = 0,
    max,
    step = 1,
    className = '',
    value,
    onChange,
    ...props
  }, ref) => {
    const numValue = typeof value === 'string' ? parseInt(value) || 0 : (value as number) || 0

    const handleIncrement = () => {
      if (onIncrement) {
        onIncrement()
      } else if (onChange) {
        const newValue = Math.min(numValue + step, max || Infinity)
        onChange({ target: { value: newValue.toString() } } as React.ChangeEvent<HTMLInputElement>)
      }
    }

    const handleDecrement = () => {
      if (onDecrement) {
        onDecrement()
      } else if (onChange) {
        const newValue = Math.max(numValue - step, min)
        onChange({ target: { value: newValue.toString() } } as React.ChangeEvent<HTMLInputElement>)
      }
    }

    return (
      <div className={cn("space-y-2", className)}>
        {label && (
          <label className="block text-sm font-medium pos-glass-text-primary">
            {label}
          </label>
        )}
        <div className="flex items-center">
          <button
            type="button"
            onClick={handleDecrement}
            disabled={numValue <= min}
            className="liquid-glass-modal-button p-3 min-h-0 min-w-0 rounded-r-none border-r-0"
          >
            <svg className="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24">
              <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M20 12H4" />
            </svg>
          </button>
          <input
            ref={ref}
            type="number"
            min={min}
            max={max}
            step={step}
            value={value}
            onChange={onChange}
            className="liquid-glass-modal-input rounded-none border-x-0 text-center flex-1 min-w-0"
            {...props}
          />
          <button
            type="button"
            onClick={handleIncrement}
            disabled={max !== undefined && numValue >= max}
            className="liquid-glass-modal-button p-3 min-h-0 min-w-0 rounded-l-none border-l-0"
          >
            <svg className="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24">
              <path strokeLinecap="round" strokeLinejoin="round" strokeWidth={2} d="M12 6v6m0 0v6m0-6h6m-6 0H6" />
            </svg>
          </button>
        </div>
      </div>
    )
  }
)

POSGlassNumberInput.displayName = 'POSGlassNumberInput'
