import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import React, { useState, useEffect } from 'react'
import { LiquidGlassModal } from '../ui/pos-glass-components'
import { useTranslation } from 'react-i18next'
import { Delete as DeleteIcon, LockKeyhole, ShieldCheck } from 'lucide-react'

interface PINLoginModalProps {
  isOpen: boolean
  onClose: () => void
  onSubmit: (pin: string) => Promise<boolean> | boolean
  title?: string
  subtitle?: string
  /** Availability and pause states keep the dialog open without collecting a PIN. */
  blockedMessage?: string
  keepSubtitleWhenBlocked?: boolean
  errorMessage?: string
}

export const PINLoginModal: React.FC<PINLoginModalProps> = ({
  isOpen,
  onClose,
  onSubmit,
  title,
  subtitle,
  blockedMessage,
  keepSubtitleWhenBlocked,
  errorMessage,
}) => {
  const [pin, setPin] = useState('')
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState('')
  const { t } = useTranslation()
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  const titleToShow = title ?? t('auth.login.title')
  const subtitleToShow = subtitle ?? t('auth.login.subtitle')
  const maskChar = '\u2022'
  const pinSlots = Array.from({ length: 6 }, (_, index) => index)

  const handleNumber = (n: string) => {
    if (pin.length < 6 && !loading && !blockedMessage) {
      setPin(prev => prev + n)
      setError('')
    }
  }

  const handleBack = () => {
    if (loading) return
    setPin(prev => prev.slice(0, -1))
    setError('')
  }

  const handleClear = () => {
    if (loading) return
    setPin('')
    setError('')
  }

  const handleSubmit = async () => {
    if (blockedMessage) return
    if (!pin || loading) {
      if (!pin) setError(t('auth.login.enterPin'))
      return
    }

    setLoading(true)
    try {
      const ok = await onSubmit(pin)
      if (!ok) setError(t('auth.login.error'))
    } catch (error: any) {
      setError(error?.message || t('auth.login.error'))
    } finally {
      setPin('')
      setLoading(false)
    }
  }

  useEffect(() => {
    if (!isOpen || blockedMessage) {
      setPin('')
      setError('')
      setLoading(false)
      return
    }

    const handleKeyDown = (e: KeyboardEvent) => {
      if (loading) return

      const target = e.target as HTMLElement
      if (target.tagName === 'INPUT' || target.tagName === 'TEXTAREA') {
        return
      }

      if (e.key >= '0' && e.key <= '9') {
        e.preventDefault()
        e.stopPropagation()
        handleNumber(e.key)
      } else if (e.key === 'Backspace') {
        e.preventDefault()
        e.stopPropagation()
        handleBack()
      } else if (e.key === 'Delete') {
        e.preventDefault()
        e.stopPropagation()
        handleClear()
      } else if (e.key === 'Enter') {
        e.preventDefault()
        e.stopPropagation()
        handleSubmit()
      }
    }

    document.addEventListener('keydown', handleKeyDown, true)

    return () => {
      document.removeEventListener('keydown', handleKeyDown, true)
    }
  }, [isOpen, pin, loading, blockedMessage])

  return (
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={onClose}
      title={titleToShow}
      size="sm"
      closeOnBackdrop={false}
      className="max-w-[400px]! max-h-[calc(100dvh-1.5rem)] [&_.liquid-glass-modal-header]:border-b-0"
      contentClassName="space-y-3"
    >
      <AnimatePresence initial={false}>{(!blockedMessage || keepSubtitleWhenBlocked) && <motion.div key="glass-reveal-1" {...revealMotion}><div className="pos-glass-form-card px-3! py-2.5! liquid-glass-modal-text">
        <div className="flex items-start gap-3">
          <div className="mt-0.5 flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-emerald-700 dark:text-emerald-300">
            <ShieldCheck size={16} aria-hidden="true" />
          </div>
          <div className="min-w-0">
            <p className="text-sm font-semibold">
              {t('auth.login.pinConfirmationRequired', 'PIN confirmation required')}
            </p>
            <p className="mt-1 text-sm leading-4 liquid-glass-modal-text-muted [overflow-wrap:anywhere]">
              {subtitleToShow}
            </p>
          </div>
        </div>
      </div></motion.div>}</AnimatePresence>

      {blockedMessage ? (
        <p role="status" className="pos-glass-form-card p-3! text-sm liquid-glass-modal-text">
          {blockedMessage}
        </p>
      ) : <>
      <div data-support-secret
        aria-label={t('auth.login.pinEntry', 'PIN entry')}
        className="pos-glass-form-card p-3! text-center"
      >
        <div className="mb-2 flex items-center justify-center gap-2 text-sm font-semibold liquid-glass-modal-text-muted">
          <LockKeyhole size={16} aria-hidden="true" />
          <span>{t('auth.login.enterPin', 'Enter PIN')}</span>
        </div>
        <div className="grid grid-cols-6 gap-1.5">
          {pinSlots.map(slot => {
            const filled = slot < pin.length

            return (
              <div
                key={slot}
                className={[
                  'flex h-9 items-center justify-center rounded-md border text-lg font-semibold',
                  filled
                    ? 'border-(--pos-s-sel-bg) bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) shadow-xs'
                    : 'pos-glass-field liquid-glass-modal-text-muted',
                ].join(' ')}
              >
                {filled ? maskChar : ''}
              </div>
            )
          })}
        </div>
      </div>

      <AnimatePresence initial={false}>{(errorMessage || error) && (
        <motion.div key="glass-reveal-2" {...revealMotion}><div
          role="alert"
          className="pos-glass-form-card border-red-600! px-3! py-2! text-center text-sm font-semibold text-red-700 dark:text-red-200"
        >
          {errorMessage || error}
        </div></motion.div>
      )}</AnimatePresence>

      <div className="grid grid-cols-3 gap-2">
        {[...'123456789'].map(n => (
          <button
            key={n}
            type="button"
            onClick={() => handleNumber(n)}
            disabled={loading}
            className="pos-glass-field inline-flex min-h-[48px] items-center justify-center text-center text-lg font-semibold transition disabled:cursor-not-allowed disabled:opacity-60"
          >
            {n}
          </button>
        ))}
        <button
          type="button"
          onClick={handleClear}
          disabled={loading || !pin}
          className="pos-glass-field inline-flex min-h-[48px] items-center justify-center px-2 text-center text-sm font-semibold transition disabled:cursor-not-allowed disabled:opacity-50"
        >
          {t('common.clear', 'Clear')}
        </button>
        <button
          type="button"
          onClick={() => handleNumber('0')}
          disabled={loading}
          className="pos-glass-field inline-flex min-h-[48px] items-center justify-center text-center text-lg font-semibold transition disabled:cursor-not-allowed disabled:opacity-60"
        >
          0
        </button>
        <button
          type="button"
          onClick={handleBack}
          disabled={loading || !pin}
          aria-label={t('common.actions.backspace', 'Backspace')}
          className="pos-glass-field inline-flex min-h-[48px] items-center justify-center text-center transition disabled:cursor-not-allowed disabled:opacity-50"
        >
          <DeleteIcon size={20} className="shrink-0" aria-hidden="true" />
        </button>
      </div>

      <button
        type="button"
        onClick={handleSubmit}
        disabled={!pin || loading}
        className="inline-flex min-h-[48px] w-full items-center justify-center rounded-xl bg-(--pos-s-yellow) px-4 py-2.5 text-center text-base font-semibold text-black shadow-xs transition active:scale-[0.99] disabled:cursor-not-allowed disabled:bg-slate-300 disabled:text-slate-600 dark:disabled:bg-slate-700 dark:disabled:text-slate-300"
      >
        {loading
          ? t('auth.login.loading')
          : t('common.actions.confirm', { defaultValue: 'Confirm' })}
      </button>
      </>}
    </LiquidGlassModal>
  )
}

export default PINLoginModal
