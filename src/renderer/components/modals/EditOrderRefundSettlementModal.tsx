import { formatCurrency } from '../../utils/format';
import React, { useEffect, useMemo, useState } from 'react';
import { roundMoney } from '@shared/utils/money';
import { AlertTriangle, RotateCcw } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import toast from 'react-hot-toast';

import type {
  OrderEditSettlementPreview,
  OrderEditSettlementRefund,
} from '../../../lib/ipc-adapter';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { CentsMoneyInput } from '../ui/CentsMoneyInput';
import { resolveEditSettlementRefundAmount } from '../../utils/editSettlementFinancials';
import {
  RefundAttributionFields,
  refundRouteForTender,
  type CashRefundHandler,
  type RefundTender,
} from './RefundAttributionFields';

interface EditOrderRefundSettlementModalProps {
  isOpen: boolean;
  orderNumber?: string;
  preview: OrderEditSettlementPreview | null;
  onConfirm: (refunds: OrderEditSettlementRefund[]) => Promise<void>;
}

interface RefundDraft {
  amount: string;
  reason: string;
  /**
   * The tender the refund names (shared rule R5): the payment's own by
   * default (cash, card or other); `null` never records.
   */
  refundMethod: RefundTender | null;
}

// Module audit closure (2026-09-16): one rounding rule for the renderer. The local copy
// rounded on the binary product, so it sent 1.005 to 1.00.
const round2 = (value: number) => roundMoney(value);

export const EditOrderRefundSettlementModal: React.FC<EditOrderRefundSettlementModalProps> = ({
  isOpen,
  orderNumber,
  preview,
  onConfirm,
}) => {
  const { t } = useTranslation();
  const [drafts, setDrafts] = useState<Record<string, RefundDraft>>({});
  const [isSubmitting, setIsSubmitting] = useState(false);
  const paymentUnits = new Set((preview?.completedPayments ?? []).map(payment => payment.currency || null));
  const originalCurrency = paymentUnits.size === 1 ? [...paymentUnits][0] : null;
  const originalMoney = (amount: number) => formatCurrency(amount, originalCurrency);

  const totalRequired = useMemo(() => preview ? resolveEditSettlementRefundAmount(preview) : 0, [preview]);
  const totalReduced = (preview?.nextTotal || 0) < (preview?.originalTotal || 0) - 0.01;
  // Shared rule R2: who hands a cash refund back is the till's rule (the
  // courier while their earning on the order is unsettled, else the drawer),
  // shown here and never chosen: the till records the rule's answer.
  const cashHandlerByRule: CashRefundHandler | null =
    preview?.cashHandlerByRule === 'driver_shift' || preview?.cashHandlerByRule === 'cashier_drawer'
      ? preview.cashHandlerByRule
      : null;
  // Shared rule R1: the platform's settlement row is never refunded here.
  const refundablePayments = useMemo(
    () => (preview?.completedPayments ?? []).filter((payment) => payment.platformSettlement !== true),
    [preview],
  );

  useEffect(() => {
    if (!isOpen || !preview) {
      return;
    }

    const nextDrafts: Record<string, RefundDraft> = {};
    for (const payment of refundablePayments) {
      // R5 (round 3): the payment's own tender (cash, card or other); an
      // `other` tender is never guessed as cash.
      nextDrafts[payment.id] = {
        amount:
          refundablePayments.length === 1
            ? round2(Math.min(totalRequired, payment.remainingRefundable || 0)).toFixed(2)
            : '',
        reason: '',
        refundMethod: refundRouteForTender(payment.method),
      };
    }

    setDrafts(nextDrafts);
  }, [isOpen, preview, refundablePayments, totalRequired]);

  const cashHandlers = new Map<string, CashRefundHandler>();
  let available = preview?.driverCashAvailableCents;
  if (available != null) {
    for (const payment of refundablePayments) {
      const leg = drafts[payment.id];
      if (leg?.refundMethod !== 'cash') continue;
      const cents = Math.round(Number(leg.amount) * 100);
      const driver = cents > 0 && cents <= available;
      cashHandlers.set(payment.id, driver ? 'driver_shift' : 'cashier_drawer');
      if (driver) available -= cents;
    }
  }

  const allocatedTotal = useMemo(() => round2(
    Object.values(drafts).reduce((sum, draft) => sum + (Number.parseFloat(draft.amount) || 0), 0),
  ), [drafts]);
  const remainingAmount = round2(totalRequired - allocatedTotal);

  const setDraft = (
    paymentId: string,
    updater: (current: RefundDraft) => RefundDraft,
  ) => {
    setDrafts((current) => ({
      ...current,
      [paymentId]: updater(
        current[paymentId] || {
          amount: '',
          reason: '',
          refundMethod: refundRouteForTender(
            preview?.completedPayments.find((candidate) => candidate.id === paymentId)?.method,
          ),
        },
      ),
    }));
  };

  const handleFillRemaining = (paymentId: string, maxAmount: number) => {
    const assignedElsewhere = round2(
      Object.entries(drafts)
        .filter(([id]) => id !== paymentId)
        .reduce((sum, [, draft]) => sum + (Number.parseFloat(draft.amount) || 0), 0),
    );
    const nextAmount = round2(Math.min(maxAmount, Math.max(0, totalRequired - assignedElsewhere)));
    setDraft(paymentId, (current) => ({ ...current, amount: nextAmount > 0 ? nextAmount.toFixed(2) : '' }));
  };

  const handleConfirm = async () => {
    if (!preview) {
      return;
    }

    const refunds: OrderEditSettlementRefund[] = [];
    for (const payment of refundablePayments) {
      const draft = drafts[payment.id];
      const amount = Number.parseFloat(draft?.amount || '');
      if (!Number.isFinite(amount) || amount <= 0) {
        continue;
      }
      if (amount > (payment.remainingRefundable || 0) + 0.01) {
        toast.error(
          t('modals.refund.exceedsBalance', {
            defaultValue: 'Amount exceeds remaining balance',
          }),
        );
        return;
      }
      if (!draft.reason.trim()) {
        toast.error(
          t('modals.refund.reasonRequired', {
            defaultValue: 'A reason is required',
          }),
        );
        return;
      }
      // Shared rule R5: a refund always names its tender.
      if (!draft.refundMethod) {
        toast.error(
          t('modals.refund.tenderRequired', {
            defaultValue: 'Choose how the refund was paid back',
          }),
        );
        return;
      }

      refunds.push({
        paymentId: payment.id,
        amount,
        reason: draft.reason.trim(),
        refundMethod: draft.refundMethod,
      });
    }

    if (Math.abs(remainingAmount) > 0.01) {
      toast.error(
        t('modals.refund.editAllocationRequired', {
          defaultValue: 'Refund allocation must match the overpaid amount exactly',
        }),
      );
      return;
    }
    if (refunds.length === 0) {
      toast.error(
        t('modals.refund.selectAllocation', {
          defaultValue: 'Allocate the refund to at least one payment',
        }),
      );
      return;
    }

    setIsSubmitting(true);
    try {
      await onConfirm(refunds);
    } catch (error) {
      const message = error instanceof Error ? error.message : t('modals.refund.refundFailed', { defaultValue: 'Refund failed' });
      toast.error(message);
    } finally {
      setIsSubmitting(false);
    }
  };

  return (
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={() => undefined}
      title={t('modals.refund.editSettlementTitle', { defaultValue: 'Settle Edit Refund' })}
      size="lg"
      className="max-w-3xl!"
      closeOnBackdrop={false}
      closeOnEscape={false}
      footer={(
        <div className="liquid-glass-modal-border flex flex-wrap items-center justify-between gap-3 border-t pt-4">
          <div className="text-sm liquid-glass-modal-text-muted">
            {t('modals.refund.requiredAmount', { defaultValue: 'Required refund' })}:{' '}
            <span className="font-semibold text-orange-800 dark:text-orange-300">{originalMoney(totalRequired)}</span>
            {' • '}
            {t('splitPayment.assigned', { defaultValue: 'Assigned' })}:{' '}
            <span className="font-semibold liquid-glass-modal-text">{originalMoney(allocatedTotal)}</span>
            {' • '}
            {t('splitPayment.remaining', { defaultValue: 'Remaining' })}:{' '}
            <span className={`font-semibold ${Math.abs(remainingAmount) <= 0.01 ? 'text-emerald-800 dark:text-emerald-300' : 'text-amber-800 dark:text-amber-300'}`}>
              {originalMoney(remainingAmount)}
            </span>
          </div>
          <button
            type="button"
            onClick={() => void handleConfirm()}
            disabled={isSubmitting}
            className="rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) px-5 py-2.5 text-sm font-semibold text-orange-800 dark:text-orange-300 transition-colors active:bg-(--pos-s-surface-2) disabled:cursor-not-allowed disabled:opacity-60"
          >
            {isSubmitting
              ? t('common.loading', { defaultValue: 'Processing...' })
              : t('modals.refund.confirmRefund', { defaultValue: 'Record Refund' })}
          </button>
        </div>
      )}
    >
      {!preview ? null : (
        <div className="space-y-4">
          <div className="rounded-2xl border border-(--pos-s-warn) bg-(--pos-s-warn-bg) p-4">
            <div className="flex items-start gap-3">
              <AlertTriangle className="mt-0.5 h-5 w-5 text-(--pos-s-warn)" />
              <div className="space-y-1">
                <h3 className="text-sm font-semibold text-amber-900 dark:text-amber-200">
                  {totalReduced
                    ? t('modals.refund.editSettlementReducedRequired', {
                        defaultValue: 'This edit reduces a paid order and requires a recorded refund',
                      })
                    : t('modals.refund.editSettlementOverpaidRequired', {
                        defaultValue: 'This edit leaves the order overpaid and requires a recorded refund',
                      })}
                </h3>
                <p className="text-sm text-amber-900 dark:text-amber-100">
                  {orderNumber
                    ? `#${orderNumber} • `
                    : ''}
                  {t('modals.refund.editSettlementHint', {
                    defaultValue: 'Choose exactly how the refunded amount was settled before the order edit can finish.',
                  })}
                </p>
                <p className="text-xs text-amber-800 dark:text-amber-100">
                  {t('modals.refund.originalVsNext', {
                    defaultValue: 'Order total changed from {{from}} to {{to}}',
                    from: originalMoney(preview.originalTotal),
                    to: originalMoney(preview.nextTotal),
                  })}
                </p>
                <p className="text-xs text-amber-800 dark:text-amber-100">
                  {t('modals.refund.netPaidAfterRefunds', {
                    defaultValue: 'Paid after previous refunds: {{amount}}',
                    amount: originalMoney(preview.paidTotal),
                  })}
                </p>
              </div>
            </div>
          </div>

          <div className="space-y-3">
            {preview.completedPayments
              .filter((payment) => payment.platformSettlement === true)
              .map((payment) => (
                <div
                  key={payment.id}
                  data-testid={`edit-refund-platform-settlement-${payment.id}`}
                  className="liquid-glass-modal-inset rounded-2xl px-3 py-2 text-xs liquid-glass-modal-text-muted"
                >
                  {t('modals.refund.platformSettlementLocked', {
                    defaultValue:
                      "The delivery platform's settlement: it is never voided or refunded at the till. The server decides what becomes of it.",
                  })}
                </div>
              ))}
            {refundablePayments.map((payment) => {
              const draft = drafts[payment.id] || {
                amount: '',
                reason: '',
                refundMethod: refundRouteForTender(payment.method),
              };
              const currentAmount = Number.parseFloat(draft.amount || '');
              const hasAmount = Number.isFinite(currentAmount) && currentAmount > 0;

              return (
                <div
                  key={payment.id}
                  className="liquid-glass-modal-inset space-y-3 rounded-2xl p-4"
                >
                  <div className="flex items-start justify-between gap-3">
                    <div>
                      <div className="text-sm font-semibold capitalize liquid-glass-modal-text">
                        {payment.method || 'Payment'}
                      </div>
                      <div className="text-xs liquid-glass-modal-text-muted">
                        {t('modals.refund.remaining', { defaultValue: 'Remaining' })}: {formatCurrency(Number(payment.remainingRefundable || 0), payment.currency ?? null)}
                      </div>
                    </div>
                    <button
                      type="button"
                      onClick={() => handleFillRemaining(payment.id, Number(payment.remainingRefundable || 0))}
                      className="liquid-glass-modal-button rounded-2xl px-3 py-1.5 text-xs font-semibold"
                    >
                      {t('modals.refund.useRemaining', { defaultValue: 'Use Remaining' })}
                    </button>
                  </div>

                  <div className="grid gap-3 md:grid-cols-[140px_1fr]">
                    <label className="space-y-1">
                      <span className="text-xs font-semibold uppercase tracking-wider liquid-glass-modal-text-muted">
                        {t('modals.refund.amount', { defaultValue: 'Amount' })}
                      </span>
                      <div className="relative">
                        <span className="liquid-glass-modal-text-muted absolute left-3 top-1/2 -translate-y-1/2 text-sm">{payment.currency ?? '—'}</span>
                        <CentsMoneyInput
                          aria-label={t('modals.refund.amount', { defaultValue: 'Amount' })}
                          value={draft.amount}
                          onValueChange={(amount) => setDraft(payment.id, (current) => ({ ...current, amount }))}
                          className="liquid-glass-modal-input w-full rounded-2xl py-2 pl-12 pr-3 text-sm focus:border-orange-600 focus:outline-hidden"
                          placeholder="0,00"
                        />
                      </div>
                    </label>

                    <label className="space-y-1">
                      <span className="text-xs font-semibold uppercase tracking-wider liquid-glass-modal-text-muted">
                        {t('modals.refund.reason', { defaultValue: 'Reason' })}
                      </span>
                      <textarea
                        rows={2}
                        value={draft.reason}
                        onChange={(event) => setDraft(payment.id, (current) => ({ ...current, reason: event.target.value }))}
                        className="liquid-glass-modal-input w-full rounded-2xl px-3 py-2 text-sm focus:border-orange-600 focus:outline-hidden"
                        placeholder={t('modals.refund.reasonPlaceholder', { defaultValue: 'Enter refund reason...' })}
                      />
                    </label>
                  </div>

                  {hasAmount ? (
                    <RefundAttributionFields
                      refundMethod={draft.refundMethod}
                      onRefundMethodChange={(value) => setDraft(payment.id, (current) => ({ ...current, refundMethod: value }))}
                      allowOtherTender={refundRouteForTender(payment.method) === 'other'}
                      cashHandler={cashHandlers.get(payment.id) ?? cashHandlerByRule}
                      disabled={isSubmitting}
                    />
                  ) : (
                    <div className="liquid-glass-modal-inset rounded-2xl px-3 py-2 text-xs liquid-glass-modal-text-muted">
                      <RotateCcw className="mr-2 inline h-3.5 w-3.5" />
                      {t('modals.refund.enterAmountFirst', {
                        defaultValue: 'Enter a refund amount to choose how this payment was settled.',
                      })}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        </div>
      )}
    </LiquidGlassModal>
  );
};
