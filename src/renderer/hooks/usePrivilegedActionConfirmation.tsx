import React, { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { getBridge } from '../../lib'
import type { MoneyApproval, MoneyOperation, PrivilegedActionConfirmRequest, PrivilegedActionScope } from '../../lib/ipc-contracts'
import PINLoginModal from '../components/auth/PINLoginModal'
import { extractPrivilegedActionError } from '../utils/privileged-actions'
import { managerApprovalAvailable } from '../services/manager-approval'

interface PrivilegedActionRequest<T> {
  scope: PrivilegedActionScope
  action: (pin?: string) => Promise<T>
  title?: string
  subtitle?: string
  /**
   * Why a manager's own PIN is asked, when the caller knows better than the
   * default "nobody is checked in" (07/10/2026: a paid cancellation asks it
   * while a cashier without the right is on shift).
   */
  approvalSubtitle?: string
  onPinRefused?: () => Promise<void> | void
}

interface PendingPrivilegedAction<T> extends PrivilegedActionRequest<T> {
  resolve: (value: T) => void
  reject: (error: unknown) => void
  /**
   * The till asked for a manager's own PIN (nobody is on shift at this
   * terminal, fix review 30/09/2026): what the manager approves.
   */
  approval?: MoneyApproval | null
  moneyOperation?: MoneyOperation
  moneyReason?: string
  refusal?: { error: unknown; message: string }
}

const moneyOperations = {
  refund: 'refund',
  void_payment: 'voidPayment',
  correct_payment_method: 'correctPaymentMethod',
  close_held_correction: 'closeHeldCorrection',
  set_aside_checkout: 'setAsideCheckout',
  record_missing_payment: 'recordMissingPayment',
  set_aside_refused_record: 'setAsideRefusedRecord',
  restore_refused_record: 'restoreRefusedRecord',
  cancel_order: 'cancelOrder',
  clear_refused_table_cancellation: 'clearRefusedTableCancellation',
  correct_delivery_driver: 'correctDeliveryDriver',
  record_payment_returned: 'recordPaymentReturned',
  record_twint_return: 'recordTwintReturn',
  confirm_shift_currency: 'confirmShiftCurrency',
  release_cash_handover: 'releaseCashHandover',
  close_phone_shift_without_handover: 'closePhoneShiftWithoutHandover',
} as const satisfies Record<MoneyOperation, string>

function usesLocalApproval(operation: MoneyOperation | undefined): boolean {
  return operation === 'refund' || operation === 'void_payment' || operation === 'correct_payment_method'
}

// The operation's own caution, kept after the reason (9.3): the held close
// still asks to check the bank POS and the drawer first.
const moneyNotes: Partial<Record<MoneyOperation, string>> = {
  close_held_correction: 'closeHeldCorrection',
  set_aside_checkout: 'setAsideCheckout',
  record_missing_payment: 'recordMissingPayment',
  clear_refused_table_cancellation: 'clearRefusedTableCancellation',
  record_payment_returned: 'recordPaymentReturned',
  record_twint_return: 'recordPaymentReturned',
  release_cash_handover: 'cashHandover',
  close_phone_shift_without_handover: 'cashHandover',
}

function isMoneyOperation(operation: unknown): operation is MoneyOperation {
  return typeof operation === 'string' && Object.prototype.hasOwnProperty.call(moneyOperations, operation)
}

interface MoneyConfirmationDetails {
  operation: MoneyOperation
  operationKey: (typeof moneyOperations)[MoneyOperation]
  reasonKey: string
}

function moneyConfirmationDetails(error: unknown): MoneyConfirmationDetails | undefined {
  // The held-close command and checkout store both carry native errors as
  // JSON text. The shared approval parser handles the legacy fields.
  let payload: unknown = error instanceof Error ? error.message : error
  if (typeof payload === 'string') {
    try {
      payload = JSON.parse(payload)
    } catch {
      return undefined
    }
  }
  if (!payload || typeof payload !== 'object' || !('operation' in payload) || !('reasonCode' in payload)) {
    return undefined
  }
  const { operation, reasonCode } = payload
  if (!isMoneyOperation(operation)) {
    return undefined
  }
  const operationKey = moneyOperations[operation]
  switch (reasonCode) {
    case 'till_pin_stale':
      return { operation, operationKey, reasonKey: 'tillPinStale' }
    case 'approver_required':
      return { operation, operationKey, reasonKey: `approverRequired.${operationKey}` }
    case 'no_eligible_shift':
      return { operation, operationKey, reasonKey: 'noEligibleShift' }
    case 'shift_unavailable':
      return { operation, operationKey, reasonKey: 'shiftUnavailable' }
    case 'session_not_signed_in':
      return { operation, operationKey, reasonKey: 'sessionNotSignedIn' }
  }
}

export function usePrivilegedActionConfirmation() {
  const bridge = getBridge()
  const { t } = useTranslation()
  const [pendingAction, setPendingAction] = useState<PendingPrivilegedAction<unknown> | null>(null)
  const pendingRef = useRef<PendingPrivilegedAction<unknown> | null>(null)
  const [approvalState, setApprovalState] = useState<'checking' | 'ready' | 'noApprover' | 'paused'>('checking')
  const [permission, setPermission] = useState('')
  const [pinRefused, setPinRefused] = useState(false)
  const [pausedUntil, setPausedUntil] = useState(0)
  const [minutes, setMinutes] = useState(0)

  useEffect(() => {
    if (!pendingAction?.approval) return
    if (usesLocalApproval(pendingAction.moneyOperation)) return
    let cancelled = false
    setApprovalState('checking')
    managerApprovalAvailable(pendingAction.approval).then(result => {
      if (cancelled) return
      setPermission(result.permission)
      setApprovalState(result.available ? 'ready' : 'noApprover')
    }, () => {
      // Confirmation refreshes and checks the directory again. A failed
      // preflight must not invent a missing right or retain a PIN.
      if (!cancelled) setApprovalState('ready')
    })
    return () => { cancelled = true }
  }, [pendingAction])

  useEffect(() => {
    if (approvalState !== 'paused' || !pendingAction) return
    const update = () => {
      const remaining = Math.max(0, Math.ceil((pausedUntil - Date.now()) / 60_000))
      setMinutes(remaining)
      if (!remaining) {
        setPinRefused(false)
        setApprovalState('ready')
      }
    }
    update()
    const timer = setInterval(update, 1000)
    return () => clearInterval(timer)
  }, [approvalState, pausedUntil, pendingAction])

  const runWithPrivilegedConfirmation = async <T,>({
    scope,
    action,
    title,
    subtitle,
    approvalSubtitle,
    onPinRefused,
  }: PrivilegedActionRequest<T>): Promise<T> => {
    try {
      return await action()
    } catch (error) {
      const privilegedError = extractPrivilegedActionError(error, scope)

      if (!privilegedError) {
        throw error
      }

      const money = moneyConfirmationDetails(error)
      const reasonKey = money?.reasonKey === 'noEligibleShift' && usesLocalApproval(money.operation)
        ? 'noEligiblePaymentShift' : money?.reasonKey
      const moneyReason = reasonKey ? String(t(`auth.moneyConfirmation.reason.${reasonKey}`)) : undefined
      const refusal = moneyReason && (
        privilegedError.code === 'AUTH_SESSION_REQUIRED' ||
        (money?.reasonKey === 'shiftUnavailable' &&
          (privilegedError.code === 'UNAUTHORIZED' || privilegedError.code === 'AUTH_SESSION_EXPIRED'))
      ) ? { error, message: moneyReason } : undefined
      const noteKey = money && !refusal ? moneyNotes[money.operation] : undefined
      const ownPinReason = money?.reasonKey === 'noEligibleShift' && privilegedError.approval
        ? String(t(`auth.moneyConfirmation.reason.approverRequired.${money.operationKey}`))
        : undefined
      const moneyText = [
        moneyReason,
        ownPinReason,
        noteKey ? String(t(`auth.moneyConfirmation.note.${noteKey}`)) : undefined,
      ].filter(Boolean).join(' ') || undefined

      if (!refusal && privilegedError.code === 'UNAUTHORIZED') {
        if (privilegedError.reason === 'Active session required') {
          throw { ...privilegedError, code: 'AUTH_SESSION_REQUIRED' }
        }
        throw new Error(privilegedError.reason || 'Unauthorized')
      } else if (!refusal && privilegedError.code !== 'REAUTH_REQUIRED' && privilegedError.code !== 'AUTH_SESSION_EXPIRED' && privilegedError.code !== 'AUTH_GRANT_EXPIRED') {
        throw error
      }

      return await new Promise<T>((resolve, reject) => {
        setPinRefused(false)
        setApprovalState(usesLocalApproval(money?.operation) ? 'ready' : 'checking')
        setPermission(privilegedError.approval === 'void_orders' ? 'pos.orders.cancel' : 'pos.refunds.process')
        const pending: PendingPrivilegedAction<unknown> = {
          scope,
          action,
          resolve: resolve as (value: unknown) => void,
          reject,
          title: money ? String(t(`auth.moneyConfirmation.title.${money.operationKey}`)) : title,
          subtitle: privilegedError.code === 'AUTH_SESSION_EXPIRED'
            ? t('orderSyncNotice.sessionExpired', { defaultValue: 'The till sign-in has expired. Enter the till PIN again.' })
            : privilegedError.code === 'AUTH_GRANT_EXPIRED'
              ? t('recovery.actionStatus.grantExpired')
              : subtitle,
          approvalSubtitle,
          onPinRefused,
          approval: refusal ? null : privilegedError.approval ?? null,
          moneyOperation: money?.operation,
          moneyReason: moneyText,
          refusal,
        }
        pendingRef.current = pending
        setPendingAction(pending)
      })
    }
  }

  const handleClose = () => {
    if (!pendingAction || pendingRef.current !== pendingAction) {
      return
    }

    pendingRef.current = null
    pendingAction.reject(pendingAction.refusal?.error ?? new Error('AUTH_CONFIRMATION_CANCELLED'))
    setPendingAction(null)
  }

  const handleSubmit = async (pin: string): Promise<boolean> => {
    if (!pendingAction || pendingAction.refusal || (pendingAction.approval && approvalState !== 'ready')) {
      return false
    }

    try {
      const request: PrivilegedActionConfirmRequest = {
        pin,
        scope: pendingAction.scope,
        ...(pendingAction.approval ? { approval: pendingAction.approval } : {}),
        ...(pendingAction.approval && pendingAction.moneyOperation ? { operation: pendingAction.moneyOperation } : {}),
      }
      await bridge.auth.confirmPrivilegedAction(request)
    } catch (error) {
      if (pendingRef.current !== pendingAction) return true
      const privilegedError = extractPrivilegedActionError(error, pendingAction.scope)
      if (pendingAction.approval) {
        if (privilegedError?.permission) setPermission(privilegedError.permission)
        if (privilegedError?.code === 'NO_APPROVER_IN_STORE') {
          setApprovalState('noApprover')
          return false
        }
        if (privilegedError?.code === 'APPROVALS_PAUSED') {
          const remaining = privilegedError.minutes ?? 5
          setMinutes(remaining)
          setPausedUntil(Date.now() + remaining * 60_000)
          setApprovalState('paused')
          return false
        }
        if (privilegedError?.code === 'MANAGER_PIN_REFUSED' ||
            (privilegedError?.code === 'UNAUTHORIZED' && privilegedError.reason === 'Invalid PIN')) {
          setPinRefused(true)
          return false
        }
      }
      if (privilegedError?.code === 'AUTH_PIN_WRONG' ||
          (privilegedError?.code === 'UNAUTHORIZED' && privilegedError.reason === 'Invalid PIN')) {
        await pendingAction.onPinRefused?.()
        return false
      }

      pendingAction.reject(privilegedError ?? error)
      pendingRef.current = null
      setPendingAction(null)
      return true
    }

    if (pendingRef.current !== pendingAction) return true
    // Once the PIN is accepted, the action may commit. Dismiss the prompt
    // before starting it so closing the prompt cannot report a cancellation.
    pendingRef.current = null
    setPendingAction(null)
    try {
      // Only the current callback receives the PIN. It is never retained in
      // pending state, storage, logs, or an offline operation payload.
      const result = await pendingAction.action(pin)
      pendingAction.resolve(result)
    } catch (error) {
      pendingAction.reject(error)
    }

    return true
  }

  // Nobody is on shift at this terminal: a manager approves with their own
  // PIN (the shared terminal PIN does not), so the prompt says so, unless the
  // caller says why it is asked.
  const legacySubtitle = pendingAction?.approval
    ? pendingAction.approvalSubtitle ??
      String(
        t('auth.managerApproval.subtitle', {
          defaultValue:
            'Nobody is checked in on this till. A manager with the right to approve it enters their own PIN. Nothing is charged.',
        })
      )
    : pendingAction?.subtitle

  const confirmationModal = (
    <PINLoginModal
      isOpen={Boolean(pendingAction)}
      onClose={handleClose}
      onSubmit={handleSubmit}
      title={pendingAction?.title}
      subtitle={pendingAction?.moneyReason ?? legacySubtitle}
      keepSubtitleWhenBlocked={Boolean(pendingAction?.moneyReason && !pendingAction.refusal)}
      blockedMessage={pendingAction?.refusal?.message ?? (pendingAction?.approval && approvalState !== 'ready'
        ? String(t(`auth.managerApproval.${approvalState === 'checking' ? 'checking' : approvalState === 'paused' ? 'paused' : 'noApprover'}`, {
            right: t(permission === 'pos.orders.cancel' ? 'auth.managerApproval.rights.cancelOrders' : 'auth.managerApproval.rights.voidPayments'),
            minutes,
          }))
        : undefined)}
      errorMessage={pendingAction?.approval && pinRefused
        ? String(t('auth.managerApproval.pinRefused', {
            right: t(permission === 'pos.orders.cancel' ? 'auth.managerApproval.rights.cancelOrders' : 'auth.managerApproval.rights.voidPayments'),
          })) : undefined}
    />
  )

  return {
    runWithPrivilegedConfirmation,
    confirmationModal,
    confirmationOpen: Boolean(pendingAction),
  }
}
