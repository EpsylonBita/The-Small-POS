import { repairSettlementMatchesQuote, type RepairDeliveryQuote } from '../../../../../shared/types/repair-estimate-state'
import { repairCardHints } from '../../../../../shared/types/repair-board'
import { dashboardRepairSession } from './useDashboardRepairs'
import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'

import type { RepairCapabilitiesSnapshot, RepairStatus } from './contracts'
import type { RepairConnectivity } from './policy'
import {
  repairMoneyApiService,
  type RepairFinancialProjection,
  type RepairFiscalReadiness,
  type RepairFiscalReadinessCode,
} from '../../services/RepairMoneyApiService'
import { createSecureRepairId } from './secure-id'
import { CentsMoneyInput } from '../../components/ui/CentsMoneyInput'

export type RepairMoneyService = Pick<typeof repairMoneyApiService,
  | 'getSettlement'
  | 'getFiscalReadiness'
  | 'createOrRefreshSettlement'
  | 'recordPayment'
  | 'recordRefund'
  | 'fiscalize'
  | 'deliver'
>

const READINESS_BLOCKED_CODE_KEYS: Record<Exclude<RepairFiscalReadinessCode, 'ready'>, { key: string; defaultValue: string }> = {
  setup_required: { key: 'repairs.money.readiness.setupRequired', defaultValue: 'Fiscal setup for this branch is incomplete.' },
  country_required: { key: 'repairs.money.readiness.countryRequired', defaultValue: 'A branch country is required before this action.' },
  provider_required: { key: 'repairs.money.readiness.providerRequired', defaultValue: 'A fiscal provider is required for fiscal actions.' },
  certification_required: { key: 'repairs.money.readiness.certificationRequired', defaultValue: 'Fiscal certification is required for fiscal actions.' },
  transport_unavailable: { key: 'repairs.money.readiness.transportUnavailable', defaultValue: 'Fiscal document submission is not available for this integration.' },
  status_unavailable: { key: 'repairs.money.readiness.statusUnavailable', defaultValue: 'Fiscal readiness could not be determined.' },
}

export interface RepairMoneyPanelProps {
  repairId: string
  repairVersion: number
  repairStatus: RepairStatus
  currency: string
  capabilities: RepairCapabilitiesSnapshot
  allowedTransitions: RepairStatus[]
  acceptedQuote: RepairDeliveryQuote | null
  requiresReissue?: boolean
  pendingEstimateVersion?: number | null
  rejectedWithoutAcceptance?: boolean
  onOpenEstimate?: () => void
  repairDepositSupported: boolean
  connectivity: RepairConnectivity
  hasActiveShift: boolean
  isBusy: boolean
  moneyService?: RepairMoneyService
  onBusyChange: (busy: boolean) => void
  onAuthoritativeRefresh: (repairId: string) => Promise<void>
}

interface StableOperation {
  operationId: string
  occurredAt: string
}

const MAX_REPAIR_MONEY_MINOR = 999_999_999_999
const PROVIDER_REFERENCE_PATTERN = /^[A-Za-z0-9._:-]+$/

function toMinor(value: string): number | null {
  if (!/^\d+(?:\.\d{1,2})?$/.test(value.trim())) return null
  const amount = Number(value)
  if (!Number.isFinite(amount) || amount <= 0) return null
  const minor = Math.round(amount * 100)
  return minor <= MAX_REPAIR_MONEY_MINOR ? minor : null
}


/** #169: tenders in words (the till's own payment words), never the stored key. */
export const REPAIR_PAYMENT_METHODS = ['cash', 'card', 'digital_wallet', 'other'] as const
export function repairTenderKey(method: string): string {
  if (method === 'cash') return 'payment.methods.cash'
  if (method === 'card') return 'payment.methods.card'
  if (method === 'digital_wallet') return 'payment.methods.mobile'
  return 'payment.methods.other'
}

/** #168 / #172: staff read what to do, never the server's code. */
export function repairMoneyFailureKey(code: string): string {
  switch (code) {
    case 'REPAIR_TERMINAL_NOT_PROVISIONED': return 'repairs.money.terminalNotProvisioned'
    case 'REPAIR_DELIVERY_BALANCE_DUE': return 'repairs.money.balanceDue'
    case 'REPAIR_CHECK_QUOTE_AND_PAYMENT': return 'repairs.money.checkQuoteAndPayment'
    case 'REPAIR_INVALID_STATE': return 'repairs.messages.invalidState'
    default: return code.startsWith('REPAIR_FINANCIAL_') ? 'repairs.money.loadFailed' : 'repairs.money.actionFailed'
  }
}

export function RepairMoneyPanel({
  repairId,
  repairVersion,
  repairStatus,
  currency,
  capabilities,
  acceptedQuote,
  requiresReissue = false,
  pendingEstimateVersion = null,
  rejectedWithoutAcceptance = false,
  onOpenEstimate,
  repairDepositSupported,
  connectivity,
  hasActiveShift,
  isBusy,
  moneyService = repairMoneyApiService,
  onBusyChange,
  onAuthoritativeRefresh,
}: RepairMoneyPanelProps) {
  const { t, i18n } = useTranslation()
  const [projection, setProjection] = useState<RepairFinancialProjection | null>(null)
  const [isLoading, setIsLoading] = useState(false)
  const [isRunning, setIsRunning] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [paymentMode, setPaymentMode] = useState<'full' | 'partial' | null>(null)
  const [paymentAmount, setPaymentAmount] = useState('')
  const [paymentMethod, setPaymentMethod] = useState<'cash' | 'card' | 'digital_wallet' | 'other'>('cash')
  const [providerReference, setProviderReference] = useState('')
  const [refundPaymentId, setRefundPaymentId] = useState('')
  const [refundAmount, setRefundAmount] = useState('')
  const [refundMethod, setRefundMethod] = useState<'cash' | 'card'>('cash')
  const [refundReason, setRefundReason] = useState('')
  const [deliveryReason, setDeliveryReason] = useState('')
  const [readiness, setReadiness] = useState<{ repairId: string; readiness: RepairFiscalReadiness } | null>(null)
  const [isReadinessLoading, setIsReadinessLoading] = useState(false)
  const [readinessError, setReadinessError] = useState(false)
  const operations = useRef(new Map<string, StableOperation>())
  const projectionRequest = useRef(0)
  const readinessRequest = useRef(0)
  const activeRepairId = useRef(repairId)
  activeRepairId.current = repairId
  const activeHasActiveShift = useRef(hasActiveShift)
  activeHasActiveShift.current = hasActiveShift
  const activeConnectivity = useRef(connectivity)
  activeConnectivity.current = connectivity
  const activeProjection = projection?.repair_id === repairId ? projection : null

  const onlineReadReady = connectivity === 'online'
  const onlineActionReady = onlineReadReady && hasActiveShift
  const busy = isBusy || isRunning

  const formatMoney = useMemo(() => new Intl.NumberFormat(i18n.language, {
    style: 'currency',
    currency,
  }), [currency, i18n.language])

  const loadProjection = useCallback(async () => {
    const requestedRepairId = repairId
    const requestId = ++projectionRequest.current
    if (!onlineReadReady) {
      setProjection(null)
      return
    }
    setIsLoading(true)
    setError(null)
    try {
      const nextProjection = await moneyService.getSettlement(requestedRepairId)
      if (
        projectionRequest.current !== requestId
        || activeRepairId.current !== requestedRepairId
      ) return
      if (nextProjection.currency !== currency) {
        throw new Error('REPAIR_FINANCIAL_CURRENCY_MISMATCH')
      }
      setProjection(nextProjection)
    } catch (loadError) {
      if (
        projectionRequest.current !== requestId
        || activeRepairId.current !== requestedRepairId
      ) return
      setProjection(null)
      setError(loadError instanceof Error
        ? loadError.message
        : 'REPAIR_FINANCIAL_PROJECTION_UNAVAILABLE')
    } finally {
      if (projectionRequest.current === requestId) setIsLoading(false)
    }
  }, [currency, moneyService, onlineReadReady, repairId])

  useEffect(() => {
    setPaymentMode(null)
    setPaymentMethod('cash')
    setProviderReference('')
  }, [repairId, currency, hasActiveShift, connectivity])

  useEffect(() => {
    setProjection(null)
    operations.current.clear()
    setPaymentAmount('')
    setRefundAmount('')
    setRefundPaymentId('')
    setRefundReason('')
    setDeliveryReason('')
    void loadProjection()
    return () => { projectionRequest.current += 1 }
  }, [loadProjection, repairVersion])

  const loadReadiness = useCallback(async () => {
    const requestedRepairId = repairId
    const requestedHasActiveShift = hasActiveShift
    const requestedConnectivity = connectivity
    const requestId = ++readinessRequest.current
    setReadiness(null)
    setReadinessError(false)
    if (!onlineReadReady) {
      setIsReadinessLoading(false)
      return
    }
    setIsReadinessLoading(true)
    const isStale = () => readinessRequest.current !== requestId
      || activeRepairId.current !== requestedRepairId
      || activeHasActiveShift.current !== requestedHasActiveShift
      || activeConnectivity.current !== requestedConnectivity
    try {
      const nextReadiness = await moneyService.getFiscalReadiness()
      if (isStale()) return
      setReadiness({ repairId: requestedRepairId, readiness: nextReadiness })
    } catch {
      if (isStale()) return
      setReadiness(null)
      setReadinessError(true)
    } finally {
      if (readinessRequest.current === requestId) setIsReadinessLoading(false)
    }
  }, [connectivity, hasActiveShift, moneyService, onlineReadReady, repairId])

  useEffect(() => {
    void loadReadiness()
    return () => { readinessRequest.current += 1 }
  }, [loadReadiness])

  const activeReadiness = readiness?.repairId === repairId ? readiness.readiness : null
  const readinessCollectAllowed = activeReadiness !== null && activeReadiness.capabilities.collectPayments
  const readinessRefundAllowed = activeReadiness !== null && activeReadiness.capabilities.refundPayments
  const readinessFiscalizeAllowed = activeReadiness !== null && activeReadiness.capabilities.fiscalize
  const readinessBlocked = activeReadiness !== null && !activeReadiness.ready
    ? READINESS_BLOCKED_CODE_KEYS[activeReadiness.code as Exclude<RepairFiscalReadinessCode, 'ready'>]
    : null
  const readinessNonFiscalInfo = activeReadiness !== null && activeReadiness.ready && activeReadiness.fiscalMode === 'non_fiscal'

  const stableOperation = (key: string): StableOperation | null => {
    const existing = operations.current.get(key)
    if (existing) return existing
    const operationId = createSecureRepairId()
    if (!operationId) return null
    const created = { operationId, occurredAt: new Date().toISOString() }
    operations.current.set(key, created)
    return created
  }

  const run = async (
    key: string,
    execute: (operation: StableOperation) => Promise<{ success: boolean; error?: string }>,
    onSuccess?: () => void,
  ) => {
    if (!onlineActionReady || busy) return
    const actionRepairId = repairId
    const operation = stableOperation(key)
    if (!operation) {
      setError('REPAIR_SECURE_OPERATION_ID_UNAVAILABLE')
      return
    }
    setError(null)
    setIsRunning(true)
    onBusyChange(true)
    try {
      const result = await execute(operation)
      if (!result.success) throw new Error(result.error || 'REPAIR_MONEY_ACTION_FAILED')
      operations.current.delete(key)
      if (activeRepairId.current !== actionRepairId) return
      onSuccess?.()
      // After confirmation the previous balance cannot authorize another collection.
      try {
        await onAuthoritativeRefresh(actionRepairId)
      } catch {
        if (activeRepairId.current === actionRepairId) {
          setProjection(null)
          setError('REPAIR_FINANCIAL_PROJECTION_UNAVAILABLE')
        }
        return
      }
      if (activeRepairId.current === actionRepairId) await loadProjection()
    } catch (actionError) {
      // Keep the complete operation identity for an explicit retry after an
      // ambiguous transport result. The server owns replay detection.
      if (activeRepairId.current === actionRepairId) {
        const code = actionError instanceof Error ? actionError.message : 'REPAIR_MONEY_ACTION_FAILED'
        setError((key.startsWith('delivery:') || key.startsWith('settlement:'))
          && (code === 'REPAIR_INVALID_STATE' || code === 'REPAIR_VALIDATION_FAILED')
          ? 'REPAIR_CHECK_QUOTE_AND_PAYMENT'
          : code)
      }
    } finally {
      setIsRunning(false)
      onBusyChange(false)
    }
  }

  const baseIntent = (operation: StableOperation) => ({
    operation_id: operation.operationId,
    repair_id: repairId,
    expected_version: repairVersion,
    occurred_at: operation.occurredAt,
  })

  const isOperationalOrder = (order: { id: string; fiscal_state: string } | null): boolean => {
    if (!order || !activeProjection) return false
    if (order.fiscal_state !== 'deferred' && order.fiscal_state !== 'recognized_non_fiscal') return false
    const hasCompletedPayment = activeProjection.payments.some((payment) => (
      payment.order_id === order.id && payment.status === 'completed'
    ))
    if (!hasCompletedPayment) return false
    return !activeProjection.fiscal_commands.some((command) => command.order_id === order.id)
  }
  const primaryOrder = activeProjection?.orders.find((order) => order.role === 'primary') ?? null
  const orderBalance = (order: RepairFinancialProjection['orders'][number]): number => {
    const paid = activeProjection?.payments.reduce((total, payment) => total + (
      payment.order_id === order.id && payment.status === 'completed' ? payment.amount_minor : 0
    ), 0) ?? 0
    const refunded = activeProjection?.adjustments.reduce((total, adjustment) => total + (
      adjustment.order_id === order.id ? adjustment.amount_minor : 0
    ), 0) ?? 0
    return Math.max(0, order.total_minor - paid + refunded)
  }
  // Mirror the server's outstanding primary, then issued supplement target.
  const paymentOrder = primaryOrder && orderBalance(primaryOrder) > 0
    ? primaryOrder
    : activeProjection?.orders.find((order) => order.role === 'supplement'
      && order.fiscal_state === 'issued' && orderBalance(order) > 0) ?? null
  const paymentBalance = paymentOrder ? orderBalance(paymentOrder) : 0
  const hasFiscalHistory = (order: { id: string; fiscal_state: string } | null): boolean => !!order && (
    !['deferred', 'recognized_non_fiscal'].includes(order.fiscal_state)
    || activeProjection?.fiscal_commands.some((command) => command.order_id === order.id) === true
  )
  const paymentOperationalOverride = isOperationalOrder(paymentOrder)
  const paymentOperationalMode = (activeReadiness?.ready === true
    && activeReadiness.fiscalMode === 'non_fiscal' && !hasFiscalHistory(paymentOrder))
    || paymentOperationalOverride
  const partialAvailable = repairDepositSupported || paymentOperationalMode

  // A supplement can have its own balance. Only the current payable order is
  // collected in full, while the preview covers the entire repair.
  const paymentMinor = paymentMode === 'full' ? paymentBalance : toMinor(paymentAmount)
  // #169: a provider reference belongs to card and wallet payments only; a hidden field never travels.
  const normalizedProviderReference = paymentMethod === 'card' || paymentMethod === 'digital_wallet' ? providerReference.trim() : ''
  const providerReferenceAllowed = normalizedProviderReference.length === 0
    || (normalizedProviderReference.length <= 200
      && PROVIDER_REFERENCE_PATTERN.test(normalizedProviderReference))
  const paymentAllowed = onlineActionReady
    && capabilities.collectPayments
    && (readinessCollectAllowed || paymentOperationalOverride)
    && paymentOrder !== null
    && ['deferred', 'recognized_non_fiscal', 'issued'].includes(paymentOrder.fiscal_state)
    && (!hasFiscalHistory(paymentOrder) || activeReadiness?.fiscalMode === 'fiscal')
    && Boolean(acceptedQuote)
    && activeProjection !== null
    && paymentMinor !== null
    && paymentMinor <= paymentBalance
    && providerReferenceAllowed
    && (paymentMinor === paymentBalance || partialAvailable)
  const selectedPayment = activeProjection?.payments.find((payment) => payment.id === refundPaymentId) ?? null
  const selectedPaymentOrder = selectedPayment
    ? activeProjection?.orders.find((order) => order.id === selectedPayment.order_id) ?? null
    : null
  const refundOperationalOverride = isOperationalOrder(selectedPaymentOrder)
  const refundMinor = toMinor(refundAmount)
  const refundAllowed = onlineActionReady
    && capabilities.refundPayments
    && (readinessRefundAllowed || refundOperationalOverride)
    && selectedPaymentOrder !== null
    && ['deferred', 'recognized_non_fiscal', 'issued'].includes(selectedPaymentOrder.fiscal_state)
    && (!hasFiscalHistory(selectedPaymentOrder) || activeReadiness?.fiscalMode === 'fiscal')
    && selectedPayment !== null
    && refundMinor !== null
    && refundMinor <= selectedPayment.refundable_minor
    && refundReason.trim().length > 0
    && refundReason.trim().length <= 1_000
  const missingSettlement = acceptedQuote !== null && activeProjection?.orders.length === 0
  const settlementMismatch = Boolean(acceptedQuote && activeProjection?.orders.length
    && !repairSettlementMatchesQuote(acceptedQuote, activeProjection))
  const totalMinor = missingSettlement ? acceptedQuote.totalMinor : activeProjection?.total_minor
  const balanceMinor = missingSettlement ? acceptedQuote.totalMinor : activeProjection?.balance_minor ?? null
  const deliveryHasBalance = balanceMinor !== null && balanceMinor > 0
  const decisionPending = pendingEstimateVersion !== null
  const preparePayment = missingSettlement || (settlementMismatch && !paymentOrder)
  const canApplyQuote = !!acceptedQuote && !decisionPending && !requiresReissue && capabilities.update
  const needsQuoteOnly = preparePayment && (acceptedQuote?.totalMinor === 0 || !capabilities.collectPayments)
  const showPaymentForm = paymentMode !== null && paymentOrder !== null
  const remainingMinor = balanceMinor !== null && paymentMinor !== null && paymentMinor <= paymentBalance
    ? Math.max(0, balanceMinor - paymentMinor)
    : null
  const closePayment = () => {
    setPaymentMode(null)
    setPaymentAmount('')
    setPaymentMethod('cash')
    setProviderReference('')
  }
  // Link a missing quote on explicit entry only. If there is already a payable
  // order (including a supplement), updating a stale quote stays separate.
  const applyQuote = (continueToPayment: boolean) => {
    void run(`settlement:${repairVersion}`, (operation) => moneyService.createOrRefreshSettlement({
      ...baseIntent(operation), payload: {},
    }), () => {
      if (continueToPayment) setPaymentMode('full')
    })
  }
  const deliveryAllowed = onlineActionReady
    && capabilities.update
    && repairStatus === 'ready'
    && !decisionPending
    && !rejectedWithoutAcceptance
    && !requiresReissue
    && !settlementMismatch
    && balanceMinor !== null
    && (!deliveryHasBalance
      || (capabilities.overrideDeliveryBalance && deliveryReason.trim().length > 0))
    && deliveryReason.trim().length <= 1_000
  const fiscalizeAllowed = onlineActionReady
    && capabilities.fiscalize
    && readinessFiscalizeAllowed
    && !!activeProjection?.orders.length

  const showDeliveryFirst = deliveryAllowed && balanceMinor === 0
  useEffect(() => {
    const confirmed = activeProjection?.orders.length && !decisionPending && !requiresReissue && !settlementMismatch
    repairCardHints.recordBalance(dashboardRepairSession(), repairId, repairVersion, confirmed ? balanceMinor : null, currency)
  }, [activeProjection, balanceMinor, currency, decisionPending, repairId, repairVersion, requiresReissue, settlementMismatch])

  const deliveryControls = (
    <fieldset className="space-y-3 rounded-xl border border-slate-200 p-3 dark:border-white/10">
        <legend className="px-1 font-semibold">{t('repairs.money.delivery', { defaultValue: 'Delivery' })}</legend>
        {deliveryHasBalance && capabilities.overrideDeliveryBalance && !decisionPending && !requiresReissue && !settlementMismatch && <label className="block text-sm font-semibold">{t('repairs.money.deliveryReason', { defaultValue: 'Delivery override reason' })}<input aria-label={t('repairs.money.deliveryReason', { defaultValue: 'Delivery override reason' })} value={deliveryReason} onChange={(event) => setDeliveryReason(event.target.value)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-transparent px-3 dark:border-white/15" /></label>}
        <button
          type="button"
          disabled={busy || !deliveryAllowed}
          onClick={() => void run(
            `delivery:${repairVersion}:${deliveryReason.trim()}`,
            (operation) => moneyService.deliver({
              ...baseIntent(operation),
              payload: { reason: deliveryReason.trim() || null },
            }),
          )}
          className="pos-raised pos-raised--yellow min-h-11 rounded-xl bg-(--pos-s-yellow) px-4 font-semibold text-black disabled:opacity-45"
        >
          {t('repairs.money.deliver', { defaultValue: 'Deliver repair' })}
        </button>
      </fieldset>
  )

  return (
    <section className="space-y-5" aria-label={t('repairs.money.title', { defaultValue: 'Repair payments' })}>
      {connectivity !== 'online' && (
        <p className="rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) p-3 text-sm">
          {t('repairs.money.onlineRequired', { defaultValue: 'Payments require an online connection.' })}
        </p>
      )}
      {connectivity === 'online' && !hasActiveShift && (
        <p className="rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) p-3 text-sm">
          {t('repairs.money.activeShiftRequired', { defaultValue: 'Open a shift to perform repair money actions.' })}
        </p>
      )}
      {isLoading && <p role="status">{t('repairs.money.loading', { defaultValue: 'Loading payments…' })}</p>}
      {error && <p role="alert" className="rounded-xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-3 text-sm text-red-800 dark:text-red-200">{t(repairMoneyFailureKey(error))}</p>}

      {decisionPending && (
        <div className="space-y-2" role="status">
          <p>{t('repairs.money.estimateDecisionPending', { version: pendingEstimateVersion })}</p>
          {onOpenEstimate && <button type="button" onClick={onOpenEstimate} className="min-h-11 rounded-xl bg-yellow-400 px-4 font-semibold text-slate-950 active:bg-yellow-500">{t('repairs.money.openEstimateDecision')}</button>}
        </div>
      )}
      {requiresReissue && <div className="space-y-2" role="status">
        <p>{t('repairs.money.reissueAfterTransfer')}</p>
        {onOpenEstimate && <button type="button" onClick={onOpenEstimate} className="min-h-11 rounded-xl bg-yellow-400 px-4 font-semibold text-slate-950 active:bg-yellow-500">{t('repairs.money.openEstimateDecision')}</button>}
      </div>}
      {!requiresReissue && rejectedWithoutAcceptance && <p role="status">{t('repairs.money.estimateRequiredForDelivery')}</p>}
      {!decisionPending && settlementMismatch && <p role="status">{t('repairs.money.checkQuoteAndPayment')}</p>}
      {repairStatus === 'ready' && deliveryHasBalance && !missingSettlement && !settlementMismatch
        && !decisionPending && !requiresReissue && !capabilities.overrideDeliveryBalance
        && <p role="status">{t('repairs.money.balanceDue')}</p>}
      {activeProjection && (
        <dl className="grid gap-3 sm:grid-cols-3">
          <div><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.money.total', { defaultValue: 'Total' })}</dt><dd className={totalMinor === 0 ? "font-semibold text-slate-500" : "font-semibold"}>{formatMoney.format((totalMinor ?? 0) / 100)}</dd></div>
          <div><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.money.paid', { defaultValue: 'Paid' })}</dt><dd className={activeProjection.paid_minor === activeProjection.refunded_minor ? "font-semibold text-slate-500" : "font-semibold"}>{formatMoney.format((activeProjection.paid_minor - activeProjection.refunded_minor) / 100)}</dd></div>
          <div><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.money.balance', { defaultValue: 'Balance' })}</dt><dd className={balanceMinor === 0 ? "font-semibold text-slate-500" : "font-semibold"}>{formatMoney.format((balanceMinor ?? 0) / 100)}</dd></div>
        </dl>
      )}
      {showDeliveryFirst && deliveryControls}

      {showPaymentForm ? (
        <fieldset disabled={busy} className="space-y-4 rounded-2xl border border-(--pos-s-border) p-4">
          <legend className="px-1 font-semibold">{t('repairs.money.payment')}</legend>
          <div className="grid gap-3 sm:grid-cols-2">
            {(['full', 'partial'] as const).map(mode => (
              <button
                key={mode}
                type="button"
                aria-pressed={paymentMode === mode}
                disabled={mode === 'partial' && !partialAvailable}
                onClick={() => setPaymentMode(mode)}
                className="min-h-12 rounded-xl border border-(--pos-s-border) px-4 font-semibold aria-pressed:border-transparent aria-pressed:bg-(--pos-s-sel-bg) aria-pressed:text-(--pos-s-sel-fg) disabled:opacity-45"
              >
                {t(mode === 'full' ? 'repairs.money.fullPayment' : 'repairs.money.partialPayment')}
              </button>
            ))}
          </div>
          <div className="grid gap-3 sm:grid-cols-2">
            {paymentMode === 'partial' ? (
              <label className="text-sm font-semibold">
                {t('repairs.money.paymentAmount')}
                <CentsMoneyInput
                  aria-label={t('repairs.money.paymentAmount')}
                  value={paymentAmount}
                  onValueChange={setPaymentAmount}
                  placeholder="0,00"
                  className="mt-1 min-h-12 w-full rounded-xl border border-(--pos-s-border) bg-transparent px-3 text-lg"
                />
              </label>
            ) : (
              <div className="text-sm font-semibold">
                {t('repairs.money.paymentAmount')}
                <div className="mt-1 flex min-h-12 items-center text-xl tabular-nums">
                  {formatMoney.format(paymentBalance / 100)}
                </div>
              </div>
            )}
            <label className="text-sm font-semibold">{t('repairs.money.paymentMethod', { defaultValue: 'Payment method' })}<select aria-label={t('repairs.money.paymentMethod', { defaultValue: 'Payment method' })} value={paymentMethod} onChange={(event) => setPaymentMethod(event.target.value as typeof paymentMethod)} className="mt-1 min-h-12 w-full rounded-xl border border-slate-300 bg-white px-3 dark:border-white/15 dark:bg-zinc-900">{REPAIR_PAYMENT_METHODS.map((method) => <option key={method} value={method}>{t(repairTenderKey(method))}</option>)}</select></label>
            {(paymentMethod === 'card' || paymentMethod === 'digital_wallet') && <label className="text-sm font-semibold">{t('repairs.money.providerReference', { defaultValue: 'Provider reference' })}<input value={providerReference} onChange={(event) => setProviderReference(event.target.value)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-transparent px-3 dark:border-white/15" /></label>}
          </div>
          {!partialAvailable && <p className="text-sm text-blue-800 dark:text-blue-200">{t('repairs.money.depositUnsupported')}</p>}
          {(paymentMode === 'partial' || (remainingMinor ?? 0) > 0) && (
            <p role="status" className="flex items-baseline justify-between gap-3 font-semibold">
              {t('repairs.money.remainingAfter')}
              <span className="text-lg tabular-nums">{remainingMinor === null ? '—' : formatMoney.format(remainingMinor / 100)}</span>
            </p>
          )}
          <div className="flex flex-wrap gap-3">
            <button type="button" className="min-h-12 rounded-xl border border-(--pos-s-border) px-5 font-semibold" onClick={closePayment}>
              {t('common.back')}
            </button>
            <button
              type="button"
              disabled={busy || !paymentAllowed}
              onClick={() => paymentAllowed && paymentMinor !== null && void run(
                `payment:${repairVersion}:${paymentMinor}:${paymentMethod}:${normalizedProviderReference}`,
                (operation) => moneyService.recordPayment({
                  ...baseIntent(operation),
                  payload: {
                    amount_minor: paymentMinor,
                    payment_method: paymentMethod,
                    ...(normalizedProviderReference ? { provider_reference: normalizedProviderReference } : {}),
                  },
                }),
                closePayment,
              )}
              className="pos-raised pos-raised--yellow min-h-12 flex-1 rounded-xl bg-(--pos-s-sel-bg) px-4 font-semibold text-(--pos-s-sel-fg) disabled:opacity-45"
            >
              {t('repairs.money.collect', { defaultValue: 'Collect payment' })}
            </button>
          </div>
        </fieldset>
      ) : (preparePayment || paymentOrder || !activeProjection) && (
        <button
          type="button"
          disabled={busy || !onlineActionReady || (preparePayment ? !canApplyQuote : !paymentOrder || !capabilities.collectPayments || !acceptedQuote)}
          onClick={() => preparePayment ? applyQuote(!needsQuoteOnly) : setPaymentMode('full')}
          className="pos-raised pos-raised--yellow min-h-12 w-full rounded-xl bg-(--pos-s-sel-bg) px-5 font-semibold text-(--pos-s-sel-fg) disabled:opacity-45"
        >
          {t(needsQuoteOnly ? 'repairs.money.applyQuote' : 'repairs.money.payment')}
        </button>
      )}

      <div className="flex flex-wrap gap-2">
        {settlementMismatch && paymentOrder && !showPaymentForm && canApplyQuote && (
          <button type="button" disabled={busy || !onlineActionReady} onClick={() => applyQuote(false)}
            className="min-h-11 rounded-xl border border-(--pos-s-border) px-4 font-semibold disabled:opacity-45">
            {t('repairs.money.applyQuote')}
          </button>
        )}
        <button
          type="button"
          disabled={busy || !fiscalizeAllowed}
          onClick={() => fiscalizeAllowed && void run(`fiscalize:${repairVersion}`, (operation) => moneyService.fiscalize({
            ...baseIntent(operation), payload: {},
          }))}
          className="min-h-11 rounded-xl border border-blue-500 px-4 font-semibold disabled:opacity-45"
        >
          {t('repairs.money.fiscalize', { defaultValue: 'Issue fiscal document' })}
        </button>
      </div>

      {isReadinessLoading && (
        <p role="status">{t('repairs.money.readiness.loading', { defaultValue: 'Checking fiscal readiness…' })}</p>
      )}
      {!isReadinessLoading && readinessError && (
        <p role="alert" className="rounded-xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-3 text-sm text-red-800 dark:text-red-200">
          {t('repairs.money.readiness.statusUnavailable', { defaultValue: 'Fiscal readiness could not be determined.' })}
          {' '}
          <button type="button" onClick={() => void loadReadiness()} className="font-semibold underline">
            {t('repairs.money.readiness.retry', { defaultValue: 'Retry' })}
          </button>
        </p>
      )}
      {!isReadinessLoading && !readinessError && readinessBlocked && (
        <p role="alert" className="rounded-xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-3 text-sm text-red-800 dark:text-red-200">
          {t(readinessBlocked.key, { defaultValue: readinessBlocked.defaultValue })}
          {' '}
          <button type="button" onClick={() => void loadReadiness()} className="font-semibold underline">
            {t('repairs.money.readiness.retry', { defaultValue: 'Retry' })}
          </button>
        </p>
      )}
      {!isReadinessLoading && !readinessError && readinessNonFiscalInfo && (
        <p className="rounded-xl border border-slate-200 bg-slate-500/5 p-3 text-sm dark:border-white/10">
          {t('repairs.money.readiness.nonFiscalInfo', { defaultValue: 'myDATA is optional. Repair payments can be recorded without the plugin.' })}
        </p>
      )}

      <fieldset className="space-y-3 rounded-xl border border-slate-200 p-3 dark:border-white/10">
        <legend className="px-1 font-semibold">{t('repairs.money.refund', { defaultValue: 'Refund payment' })}</legend>
        <div className="grid gap-3 sm:grid-cols-2">
          <label className="text-sm font-semibold">{t('repairs.money.refundPayment', { defaultValue: 'Payment to refund' })}<select aria-label={t('repairs.money.refundPayment', { defaultValue: 'Payment to refund' })} value={refundPaymentId} onChange={(event) => setRefundPaymentId(event.target.value)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-white px-3 dark:border-white/15 dark:bg-zinc-900"><option value="">—</option>{activeProjection?.payments.filter((payment) => payment.refundable_minor > 0).map((payment) => <option key={payment.id} value={payment.id}>{formatMoney.format(payment.refundable_minor / 100)} · {t(repairTenderKey(payment.payment_method))}</option>)}</select></label>
          <label className="text-sm font-semibold">{t('repairs.money.refundAmount', { defaultValue: 'Refund amount' })}<CentsMoneyInput aria-label={t('repairs.money.refundAmount', { defaultValue: 'Refund amount' })} value={refundAmount} onValueChange={setRefundAmount} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-transparent px-3 dark:border-white/15" /></label>
          <label className="text-sm font-semibold">{t('repairs.money.refundMethod', { defaultValue: 'Refund method' })}<select value={refundMethod} onChange={(event) => setRefundMethod(event.target.value as typeof refundMethod)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-white px-3 dark:border-white/15 dark:bg-zinc-900"><option value="cash">{t(repairTenderKey('cash'))}</option><option value="card">{t(repairTenderKey('card'))}</option></select></label>
          <label className="text-sm font-semibold">{t('repairs.money.refundReason', { defaultValue: 'Refund reason' })}<input aria-label={t('repairs.money.refundReason', { defaultValue: 'Refund reason' })} value={refundReason} onChange={(event) => setRefundReason(event.target.value)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-transparent px-3 dark:border-white/15" /></label>
        </div>
        <button
          type="button"
          disabled={busy || !refundAllowed}
          onClick={() => refundAllowed && selectedPayment && refundMinor !== null && void run(
            `refund:${repairVersion}:${selectedPayment.id}:${refundMinor}:${refundMethod}:${refundReason.trim()}`,
            (operation) => moneyService.recordRefund({
              ...baseIntent(operation),
              payload: {
                payment_id: selectedPayment.id,
                amount_minor: refundMinor,
                refund_method: refundMethod,
                reason: refundReason.trim(),
              },
            }),
          )}
          className="min-h-11 rounded-xl border border-blue-500 px-4 font-semibold disabled:opacity-45"
        >
          {t('repairs.money.refund', { defaultValue: 'Refund payment' })}
        </button>
      </fieldset>

      {!showDeliveryFirst && deliveryControls}
    </section>
  )
}
