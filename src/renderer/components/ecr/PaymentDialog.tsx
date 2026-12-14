import React, { useState, useEffect, useCallback } from 'react'
import { useTranslation } from 'react-i18next'
import {
  CreditCard,
  CheckCircle,
  XCircle,
  AlertTriangle,
  Loader2,
  X,
} from 'lucide-react'
import { formatCurrency } from '../../utils/format'
import { renderModalPortal } from '../../utils/render-modal-portal'
import { useSupportPaymentCritical } from '../../hooks/useSupportPaymentCritical'

type TransactionStatus =
  | 'pending'
  | 'processing'
  | 'approved'
  | 'declined'
  | 'error'
  | 'timeout'
  | 'cancelled'

interface TransactionResponse {
  transactionId: string
  status: TransactionStatus
  authorizationCode?: string
  cardType?: string
  cardLastFour?: string
  errorMessage?: string
}

interface Props {
  isOpen: boolean
  amount: number
  currency?: string
  onClose: () => void
  onComplete: (response: TransactionResponse) => void
  onCancel: () => void
  processPayment: (amount: number) => Promise<TransactionResponse>
}

export const PaymentDialog: React.FC<Props> = ({
  isOpen,
  amount,
  currency,
  onClose,
  onComplete,
  onCancel,
  processPayment,
}) => {
  const { t } = useTranslation()
  const supportPayment = useSupportPaymentCritical(isOpen)
  const [status, setStatus] = useState<TransactionStatus>('pending')
  const [message, setMessage] = useState('')
  const [response, setResponse] = useState<TransactionResponse | null>(null)
  const [isProcessing, setIsProcessing] = useState(false)

  const formatAmount = (cents: number) => formatCurrency(cents / 100, currency)

  const handleProcess = useCallback(async () => supportPayment.run(async () => {
    if (isProcessing) return

    setIsProcessing(true)
    setStatus('processing')
    setMessage(t('ecr.payment.presentCard', 'Please present card...'))

    try {
      const result = await processPayment(amount)
      setResponse(result)
      setStatus(result.status)
      setIsProcessing(false)

      if (result.status === 'approved') {
        setMessage(t('ecr.payment.approved', 'Payment approved'))
        await new Promise(resolve => setTimeout(resolve, 2000))
        await onComplete(result)
      } else {
        setMessage(result.errorMessage || t('ecr.payment.failed', 'Payment failed'))
      }
    } catch (error) {
      setStatus('error')
      setMessage(
        error instanceof Error
          ? error.message
          : t('ecr.payment.error', 'An error occurred')
      )
    } finally {
      setIsProcessing(false)
    }
  }), [supportPayment, amount, isProcessing, onComplete, processPayment, t])

  const handleCancel = () => {
    supportPayment.close()
    if (isProcessing) {
      onCancel()
    }
    onClose()
  }

  useEffect(() => {
    if (isOpen && status === 'pending') {
      handleProcess()
    }
  }, [isOpen, status, handleProcess])

  // Reset state when dialog closes
  useEffect(() => {
    if (!isOpen) {
      setStatus('pending')
      setMessage('')
      setResponse(null)
      setIsProcessing(false)
    }
  }, [isOpen])

  if (!isOpen) return null

  const statusIcons: Record<TransactionStatus, React.ReactNode> = {
    pending: <CreditCard className="w-16 h-16 text-gray-400" />,
    processing: <Loader2 className="w-16 h-16 text-amber-700 dark:text-amber-400 animate-spin" />,
    approved: <CheckCircle className="w-16 h-16 text-green-700 dark:text-green-400" />,
    declined: <XCircle className="w-16 h-16 text-red-700 dark:text-red-400" />,
    error: <AlertTriangle className="w-16 h-16 text-red-700 dark:text-red-400" />,
    timeout: <AlertTriangle className="w-16 h-16 text-yellow-700 dark:text-yellow-400" />,
    cancelled: <XCircle className="w-16 h-16 text-gray-400" />,
  }

  const statusColors: Record<TransactionStatus, string> = {
    pending: 'text-gray-600 dark:text-gray-300',
    processing: 'text-amber-700 dark:text-amber-400',
    approved: 'text-green-700 dark:text-green-400',
    declined: 'text-red-700 dark:text-red-400',
    error: 'text-red-700 dark:text-red-400',
    timeout: 'text-yellow-700 dark:text-yellow-400',
    cancelled: 'text-gray-600 dark:text-gray-400',
  }

  return renderModalPortal(
    <div className="fixed inset-0 z-1200 flex items-center justify-center">
      {/* Backdrop */}
      <div
        className="absolute inset-0 pos-glass-scrim"
        onClick={status !== 'processing' ? handleCancel : undefined}
      />

      {/* Dialog */}
      <div className="pos-dialog-glass relative w-full max-w-md max-h-[92dvh] overflow-y-auto mx-4 p-6 border text-(--pos-s-fg)">
        {/* Close button */}
        {status !== 'processing' && (
          <button
            onClick={handleCancel}
            aria-label={t('common.actions.close', 'Close')}
            className="liquid-glass-modal-close absolute top-4 right-4"
          >
            <X className="h-5 w-5" aria-hidden="true" />
          </button>
        )}

        {/* Content */}
        <div className="flex flex-col items-center text-center">
          {/* Icon */}
          <div className="mb-6">{statusIcons[status]}</div>

          {/* Amount */}
          <div className="text-4xl font-bold tabular-nums mb-2">
            {formatAmount(amount)}
          </div>

          {/* Status message */}
          <p className={`text-lg mb-6 ${statusColors[status]}`}>{message}</p>

          {/* Card info (if approved) */}
          {status === 'approved' && response && (
            <div className="pos-glass-form-card w-full mb-5">
              <div className="flex items-center justify-between text-sm">
                <span className="text-(--pos-s-muted)">
                  {t('ecr.payment.card', 'Card')}
                </span>
                <span className="font-mono font-semibold">
                  {response.cardType} •••• {response.cardLastFour}
                </span>
              </div>
              {response.authorizationCode && (
                <div className="flex items-center justify-between text-sm mt-2">
                  <span className="text-(--pos-s-muted)">
                    {t('ecr.payment.authCode', 'Auth Code')}
                  </span>
                  <span className="font-mono font-semibold">
                    {response.authorizationCode}
                  </span>
                </div>
              )}
            </div>
          )}

          {/* Actions */}
          {status === 'processing' ? (
            <button
              onClick={handleCancel}
              className="w-full pos-solid-btn pos-solid-btn--md pos-solid-btn--danger"
            >
              {t('ecr.payment.cancel', 'Cancel')}
            </button>
          ) : status === 'approved' ? (
            <button
              onClick={() => { if (response) { void supportPayment.run(async () => { await onComplete(response) }) } }}
              className="w-full pos-solid-btn pos-solid-btn--md pos-solid-btn--primary"
            >
              {t('common.done', 'Done')}
            </button>
          ) : (
            <div className="flex gap-3 w-full">
              <button
                onClick={handleProcess}
                className="flex-1 pos-solid-btn pos-solid-btn--md pos-solid-btn--primary"
              >
                {t('ecr.payment.retry', 'Retry')}
              </button>
              <button
                onClick={handleCancel}
                className="flex-1 pos-solid-btn pos-solid-btn--md"
              >
                {t('common.close', 'Close')}
              </button>
            </div>
          )}
        </div>
      </div>
    </div>
  )
}
