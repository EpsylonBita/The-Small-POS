import React, { useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Delete, KeyRound, X } from 'lucide-react'
import { getBridge } from '../../../lib/ipc-adapter'
import { renewRepairShiftActor, type RepairShiftActorBridge } from './shift-actor'

/**
 * Repair simulation #141 (03/12/2026). Repairs act for the staff member on shift.
 * After the till's sign-out (which forgets everyone's check-in session for remote
 * support) or a check-in made offline, that person confirms with their own PIN:
 * the server check-in alone, nothing opens, closes or charges. One action, plain
 * words; touch keypad like the shift check-in.
 */
export interface RepairShiftActorRenewalProps {
  staffId: string
  staffName: string | null
  branchId: string
  bridge?: RepairShiftActorBridge
  onRenewed?: () => void
}

const KEY_CLASS = 'flex min-h-touch items-center justify-center pos-glass-field text-xl font-semibold transition active:scale-[0.97]'

export function RepairShiftActorRenewal({
  staffId,
  staffName,
  branchId,
  bridge = getBridge() as unknown as RepairShiftActorBridge,
  onRenewed,
}: RepairShiftActorRenewalProps) {
  const { t } = useTranslation()
  const [pin, setPin] = useState('')
  const [busy, setBusy] = useState(false)
  const [message, setMessage] = useState<'refused' | 'offline' | null>(null)
  const name = staffName?.trim() || t('repairs.shiftActor.staffFallback')

  const append = (digit: string) => setPin((current) => (current.length >= 4 ? current : current + digit))
  const submit = async () => {
    if (pin.length !== 4 || busy) return
    setBusy(true)
    setMessage(null)
    try {
      const outcome = await renewRepairShiftActor(bridge, { staffId, branchId, pin })
      if (outcome === 'renewed') {
        onRenewed?.()
      } else {
        setMessage(outcome)
      }
    } finally {
      setPin('')
      setBusy(false)
    }
  }

  return (
    <section
      data-testid="repair-shift-actor-renewal"
      aria-labelledby="repair-shift-actor-title"
      className="mx-4 mt-3 shrink-0 rounded-2xl border border-(--pos-s-control) p-4 liquid-glass-modal-text"
    >
      <div className="flex items-start gap-3">
        <KeyRound className="mt-0.5 h-5 w-5 shrink-0" aria-hidden="true" />
        <div className="min-w-0 flex-1">
          <h2 id="repair-shift-actor-title" className="text-base font-semibold">{t('repairs.shiftActor.title')}</h2>
          <p className="mt-1 text-sm liquid-glass-modal-text-muted">{t('repairs.shiftActor.description', { name })}</p>
        </div>
      </div>
      <div className="mx-auto mt-3 max-w-xs">
        <input
          type="password"
          inputMode="numeric"
          pattern="[0-9]*"
          maxLength={4}
          value={pin}
          onChange={(event) => setPin(event.target.value.replace(/\D/g, '').slice(0, 4))}
          onKeyDown={(event) => event.key === 'Enter' && void submit()}
          aria-label={t('repairs.shiftActor.pinLabel')}
          className="pos-glass-field min-h-[44px] w-full py-2.5 text-center text-3xl font-black tracking-[0.7em] outline-hidden"
          autoComplete="off"
          disabled={busy}
          style={{ paddingLeft: '0.7em' }}
        />
        <div className="mt-2 grid grid-cols-3 gap-1.5">
          {['1', '2', '3', '4', '5', '6', '7', '8', '9'].map((digit) => (
            <button key={digit} type="button" className={KEY_CLASS} aria-label={digit} disabled={busy} onClick={() => append(digit)}>{digit}</button>
          ))}
          <button type="button" className={`${KEY_CLASS} liquid-glass-modal-text-muted`} aria-label={t('login.clear', 'Clear')} disabled={busy} onClick={() => setPin('')}>
            <X className="h-5 w-5" />
          </button>
          <button type="button" className={KEY_CLASS} aria-label="0" disabled={busy} onClick={() => append('0')}>0</button>
          <button type="button" className={`${KEY_CLASS} liquid-glass-modal-text-muted`} aria-label={t('login.backspace', 'Backspace')} disabled={busy} onClick={() => setPin((current) => current.slice(0, -1))}>
            <Delete className="h-5 w-5" />
          </button>
        </div>
        {message ? (
          <p role="alert" className="mt-2 text-sm text-red-800 dark:text-red-200">
            {t(message === 'refused' ? 'repairs.shiftActor.refused' : 'repairs.shiftActor.offline')}
          </p>
        ) : null}
        <button
          type="button"
          data-testid="repair-shift-actor-continue"
          className="mt-3 min-h-touch w-full rounded-xl bg-[#facc15] px-4 text-base font-semibold text-black transition active:scale-[0.98] disabled:opacity-50"
          disabled={pin.length !== 4 || busy}
          onClick={() => void submit()}
        >
          {busy ? t('repairs.shiftActor.checking') : t('repairs.shiftActor.continue')}
        </button>
      </div>
    </section>
  )
}
