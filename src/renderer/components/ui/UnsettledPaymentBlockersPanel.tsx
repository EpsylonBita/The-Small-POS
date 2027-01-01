import { AlertTriangle, CreditCard, RotateCcw, Undo2 } from "lucide-react";
import { useEffect, useMemo, useRef } from "react";
import { useTranslation } from "react-i18next";

import type { UnsettledPaymentBlocker } from "../../../lib/ipc-contracts";
import {
  getLocalizedPaymentBlockerFix,
  getLocalizedPaymentBlockerReason,
  getLocalizedPaymentMethod,
  getLocalizedPaymentStatus,
  getPaymentBlockerOrderNumber,
  isPaymentsNeedReviewBlocker,
  isPaymentsNotSavedBlocker,
  paymentBlockerKey,
} from "../../../lib/payment-integrity";
import { formatCurrency, formatDateTime } from "../../utils/format";
import { recordedFolioCurrency } from "../../utils/folio-currency";
import { setAsideResolvingKey } from "../../utils/paymentSetAside";
import { isManualTwintRecord, unsavedResolvingKey, unsavedSavingKey } from "../../utils/unsavedPayments";
import { CashHandIcon } from '../icons/PaymentMethodIcons';

interface UnsettledPaymentBlockersPanelProps {
  blockers: UnsettledPaymentBlocker[];
  title?: string;
  helperText?: string;
  className?: string;
  onResolveBlocker?: (
    blocker: UnsettledPaymentBlocker,
    method: "cash" | "card",
  ) => void;
  /**
   * "Money given back to the customer" for a payment set aside as a possible
   * duplicate (`payments_need_review`). The caller confirms and authorizes.
   */
  onResolveSetAsidePayment?: (blocker: UnsettledPaymentBlocker, confirmedDueCents?: number) => void;
  /**
   * "Save payment again" for a card charged on this till whose payment is
   * not saved yet (`payments_not_saved`): the same write, no new charge.
   */
  onSaveUnsavedPayment?: (blocker: UnsettledPaymentBlocker) => void;
  /**
   * "Money given back to the customer" for a card charged and never saved.
   * The caller confirms and authorizes.
   */
  onResolveUnsavedPayment?: (blocker: UnsettledPaymentBlocker) => void;
  /**
   * "Returned via TWINT outside the POS" for a cashier-confirmed TWINT receipt
   * that can never be saved (fix review 06/10/2026). Offered only when its
   * last save met a lasting refusal; the caller asks a manager and a
   * reference. Never a charge or a refund here.
   */
  onResolveTwintReturned?: (blocker: UnsettledPaymentBlocker) => void;
  /**
   * "Close without recording money (manager)" for the held corrections of a
   * live or cancelled order (`edit_settlement_not_saved`). The
   * caller asks the manager approval; nothing is charged or returned.
   */
  onCloseHeldEdit?: (blocker: UnsettledPaymentBlocker) => void;
  onDiscardHeldEdit?: (blocker: UnsettledPaymentBlocker) => void;
  resolvingKey?: string | null;
  currency?: string | null;
}

/** Busy key of a held-correction close, shared with the caller. */
export const heldEditClosingKey = (orderId: string) => `held-edit:${orderId}`;

/** Native re-proves non-application before a manager can close held corrections. */
export function isHeldEdit(blocker: UnsettledPaymentBlocker): boolean {
  return blocker.reasonCode === "edit_settlement_not_saved";
}

// Never offer a tender for an uncertain capture, duplicate, cancelled order,
// or money the delivery platform already holds.
const NON_TENDER_REASON_CODES = [
    "unsupported_payment_method",
    "platform_settlement_missing",
    "platform_settlement_mismatch",
    "overpaid_order",
    "duplicate_payment",
    "payments_need_review",
    "payments_not_saved",
    "edit_settlement_not_saved",
    // A cancelled order still labelled paid (item D7, a warning): its
    // record is restored from the server or the owner decides; money
    // is never recorded on a cancelled order from here.
    "cancelled_order_claims_payment",
  ];

export function canRecordPaymentBlocker(blocker: UnsettledPaymentBlocker): boolean {
  return Number(blocker.totalAmount || 0) - Number(blocker.settledAmount || 0) > 0.009
    && blocker.platformHeld !== true
    && !NON_TENDER_REASON_CODES.includes(blocker.reasonCode);
}

function amountTone(amount: number, color = "text-(--pos-s-fg)"): string {
  return Math.abs(amount || 0) < 0.005 ? "text-(--pos-s-muted)" : color;
}

function getMethodBadgeClasses(method: string): string {
  switch (method) {
    case "cash":
      return "border-(--pos-s-border) bg-(--pos-s-surface-2) text-emerald-800 dark:text-emerald-200";
    case "card":
      return "border-(--pos-s-border) bg-(--pos-s-surface) text-(--pos-s-fg)";
    case "split":
      return "border-(--pos-s-border) bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-200";
    default:
      return "border-(--pos-s-border) bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-200";
  }
}

function getMethodIcon(method: string) {
  if (method === "cash") {
    return <CashHandIcon className="h-3.5 w-3.5" />;
  }
  if (method === "card") {
    return <CreditCard className="h-3.5 w-3.5" />;
  }
  return <AlertTriangle className="h-3.5 w-3.5" />;
}

/**
 * `payments_not_saved` for a card charged at new-order checkout whose order
 * this till has not written yet (`new_order`, `new_order_cannot_save`).
 */
export function isNewOrderCheckoutBlocker(blocker: UnsettledPaymentBlocker): boolean {
  return (
    blocker.reasonCode === "payments_not_saved" &&
    typeof blocker.reasonVariant === "string" &&
    blocker.reasonVariant.startsWith("new_order")
  );
}

export function UnsettledPaymentBlockersPanel({
  blockers,
  title,
  helperText,
  className = "",
  onResolveBlocker,
  onResolveSetAsidePayment,
  onSaveUnsavedPayment,
  onResolveUnsavedPayment,
  onResolveTwintReturned,
  onCloseHeldEdit,
  onDiscardHeldEdit,
  resolvingKey = null,
  currency,
}: UnsettledPaymentBlockersPanelProps) {
  const { t } = useTranslation();
  const reported = useRef(new Set<string>());
  const rows = useMemo(() => (Array.isArray(blockers) ? blockers : []).map((blocker) => {
    const reason = getLocalizedPaymentBlockerReason(blocker, t, formatCurrency, "");
    const fix = getLocalizedPaymentBlockerFix(blocker, t, formatCurrency, "");
    const method = getLocalizedPaymentMethod(blocker.paymentMethod, t, "");
    const status = getLocalizedPaymentStatus(blocker.paymentStatus, t, "");
    const orderNumber = getPaymentBlockerOrderNumber(blocker);
    const unsavedPayment = isPaymentsNotSavedBlocker(blocker) ? blocker.unsavedPayment : undefined;
    const twintCurrency = unsavedPayment?.currency || "CHF";
    const invalidTwintCurrency = unsavedPayment && isManualTwintRecord(unsavedPayment) &&
      !recordedFolioCurrency(twintCurrency);
    return { blocker, reason, fix, method, status, orderNumber, twintCurrency, invalidTwintCurrency };
  }), [blockers, t]);

  useEffect(() => {
    const currentDiagnostics = new Set<string>();
    for (const { blocker, reason, fix, method, status, orderNumber, twintCurrency, invalidTwintCurrency } of rows) {
      const key = paymentBlockerKey(blocker);
      const warn = (diagnostic: unknown[], message: string, details: object) => {
        const id = JSON.stringify([key, ...diagnostic]);
        if (currentDiagnostics.has(id)) return;
        currentDiagnostics.add(id);
        if (!reported.current.has(id)) console.warn(message, details);
      };
      if (!reason || !fix) {
        const wording = {
          reasonCode: blocker.reasonCode,
          reasonText: blocker.reasonText,
          suggestedFix: blocker.suggestedFix,
          orderId: blocker.orderId,
          reasonVariant: blocker.reasonVariant,
          reasonAmounts: blocker.reasonAmounts,
        };
        warn(["wording", wording], "[UnsettledPaymentBlockersPanel] Missing localized blocker wording:", wording);
      }
      for (const [field, value, label] of [
        ["paymentMethod", blocker.paymentMethod, method],
        ["paymentStatus", blocker.paymentStatus, status],
        ["orderNumber", blocker.orderNumber, orderNumber],
        ["currency", twintCurrency, !invalidTwintCurrency],
      ] as const) {
        if (!label) {
          warn([field, value], "[UnsettledPaymentBlockersPanel] Unrecognized payment detail:", {
            orderId: blocker.orderId, field, value,
          });
        }
      }
    }
    reported.current = currentDiagnostics;
  }, [rows]);

  if (!Array.isArray(blockers) || blockers.length === 0) {
    return null;
  }

  return (
    <div
      className={`rounded-2xl border border-(--pos-s-warn) bg-(--pos-s-warn-bg) p-4 ${className}`}
    >
      <div className="flex items-start gap-3">
        <div className="rounded-full border border-(--pos-s-border) bg-(--pos-s-surface-2) p-2 text-amber-800 dark:text-amber-200">
          <AlertTriangle className="h-4 w-4" />
        </div>
        <div className="min-w-0 flex-1">
          <div className="text-sm font-extrabold uppercase tracking-[0.18em] text-amber-800 dark:text-amber-200">
            {title || t("paymentIntegrity.blockersTitle")}
          </div>
          <p className="mt-1 text-sm font-medium text-amber-800 dark:text-amber-200">
            {helperText || t("paymentIntegrity.blockersHelper")}
          </p>
        </div>
      </div>

      <div className="mt-4 space-y-3">
        {rows.map(({ blocker, reason, fix, method, status, orderNumber, twintCurrency, invalidTwintCurrency }) => {
          const outstanding = Math.max(
            Number(blocker.totalAmount || 0) - Number(blocker.settledAmount || 0),
            0,
          );
          const reviewPayment = isPaymentsNeedReviewBlocker(blocker)
            ? blocker.reviewPayment
            : undefined;
          const due = blocker.reasonAmounts?.amountDue;
          const difference = reviewPayment?.reason === "exceeds_amount_due" &&
            (reviewPayment.method === "cash" || reviewPayment.method === "card") &&
            due != null && due > 0 && due < reviewPayment.amountCents
            ? reviewPayment.amountCents - due : 0;
          const unsavedPayment = isPaymentsNotSavedBlocker(blocker)
            ? blocker.unsavedPayment
            : undefined;
          const unsavedAmount = unsavedPayment && isManualTwintRecord(unsavedPayment)
            ? unsavedPayment.amountCents / 100
            : unsavedPayment?.amount || 0;
          const formatBlockerAmount = (amount: number) => unsavedPayment && isManualTwintRecord(unsavedPayment)
            ? formatCurrency(amount, invalidTwintCurrency ? null : twintCurrency)
            : formatCurrency(amount, blocker.currency ?? currency);
          const canResolveHere =
            typeof onResolveBlocker === "function" && canRecordPaymentBlocker(blocker);
          const preferredMethod =
            blocker.reasonCode === "missing_cash_payment" ||
            blocker.reasonCode === "partial_cash_payment" ||
            blocker.paymentMethod === "cash"
              ? "cash"
              : blocker.reasonCode === "missing_card_payment" ||
                  blocker.reasonCode === "partial_card_payment" ||
                  blocker.paymentMethod === "card"
                ? "card"
                : null;
          const resolveMethods = preferredMethod
            ? ([preferredMethod] as const)
            : (["cash", "card"] as const);
          return (
            <div
              key={paymentBlockerKey(blocker)}
              data-z-payment-blocker={paymentBlockerKey(blocker)}
              tabIndex={-1}
              data-testid={
                reviewPayment
                  ? `set-aside-payment-${reviewPayment.paymentId}`
                  : unsavedPayment
                    ? `unsaved-payment-${unsavedPayment.idempotencyKey}`
                    : undefined
              }
              className="rounded-2xl border border-white/10 bg-slate-950/40 p-4"
            >
              <div className="flex flex-col gap-3 xl:flex-row xl:items-start xl:justify-between">
                <div>
                  <div className="text-lg font-black text-(--pos-s-fg)">
                    {/* A card charged at new-order checkout whose order is not
                        written yet (item E): no order number exists. */}
                    {isNewOrderCheckoutBlocker(blocker)
                      ? t("payment.notSaved.newOrder", {
                          defaultValue: "New order, not saved yet",
                        })
                      : <>
                        {orderNumber || t("paymentIntegrity.orderNumberFallback")}
                        {blocker.tableNumber && <>
                          {' · '}{blocker.tableNumber}
                          <span className={amountTone(blocker.totalAmount)}>
                            {' · '}{formatBlockerAmount(blocker.totalAmount || 0)}
                          </span>
                        </>}
                      </>}
                  </div>
                  <div className="mt-1 text-xs font-semibold uppercase tracking-[0.18em] text-slate-400">
                    {t("paymentIntegrity.reasonLabel", {
                      defaultValue: "What happened",
                    })}
                  </div>
                  <div className="mt-1 text-sm font-medium text-slate-100">
                    {difference && reviewPayment && due ? (
                    <span className="flex flex-wrap gap-3 font-bold tabular-nums">
                      <span>{t("paymentReview.difference.received")} {formatBlockerAmount(reviewPayment.amountCents / 100)}</span>
                      <span>{t("paymentReview.difference.forOrder")} {formatBlockerAmount(due / 100)}</span>
                      <span>{t("paymentReview.difference.giveBack")} {formatBlockerAmount(difference / 100)}</span>
                    </span>
                  ) : reason || (orderNumber
                      ? t("paymentIntegrity.blockerReasonFallback", { orderNumber })
                      : t("paymentIntegrity.blockerReasonFallbackWithoutNumber"))}
                  </div>
                </div>

                {reviewPayment ? (
                <div className="grid gap-2 sm:grid-cols-3 xl:min-w-[330px]">
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {t("paymentIntegrity.setAsidePaymentLabel", {
                        defaultValue: "Set-aside payment",
                      })}
                    </div>
                    <div className={`mt-2 text-sm font-bold ${amountTone(reviewPayment.amount, "text-amber-800 dark:text-amber-200")}`}>
                      {formatBlockerAmount(reviewPayment.amount || 0)}
                    </div>
                  </div>
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {t("paymentIntegrity.takenAtLabel", {
                        defaultValue: "Taken at",
                      })}
                    </div>
                    <div className="mt-2 text-sm font-bold text-(--pos-s-fg)">
                      {reviewPayment.takenAt
                        ? formatDateTime(reviewPayment.takenAt, {
                            day: "2-digit",
                            month: "2-digit",
                            hour: "2-digit",
                            minute: "2-digit",
                          })
                        : "-"}
                    </div>
                  </div>
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {t("paymentIntegrity.totalLabel", {
                        defaultValue: "Total",
                      })}
                    </div>
                    <div className={`mt-2 text-sm font-bold ${amountTone(blocker.totalAmount)}`}>
                      {formatBlockerAmount(blocker.totalAmount || 0)}
                    </div>
                  </div>
                </div>
                ) : unsavedPayment ? (
                <div className="grid gap-2 sm:grid-cols-3 xl:min-w-[330px]">
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {unsavedPayment.method === 'twint' ? t('twintPayment.receiptNotSaved') : t("paymentIntegrity.unsavedPaymentLabel", {
                        defaultValue: "Charged, not saved",
                      })}
                    </div>
                    <div className={`mt-2 text-sm font-bold ${amountTone(unsavedAmount, "text-red-800 dark:text-red-200")}`}>
                      {formatBlockerAmount(unsavedAmount)}
                    </div>
                  </div>
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {unsavedPayment.method === 'twint' ? t('twintPayment.receiptConfirmedAt') : t("paymentIntegrity.chargedAtLabel", {
                        defaultValue: "Charged at",
                      })}
                    </div>
                    <div className="mt-2 text-sm font-bold text-(--pos-s-fg)">
                      {unsavedPayment.capturedAt
                        ? formatDateTime(unsavedPayment.capturedAt, {
                            day: "2-digit",
                            month: "2-digit",
                            hour: "2-digit",
                            minute: "2-digit",
                          })
                        : "-"}
                    </div>
                  </div>
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {t("paymentIntegrity.totalLabel", {
                        defaultValue: "Total",
                      })}
                    </div>
                    <div className={`mt-2 text-sm font-bold ${amountTone(blocker.totalAmount)}`}>
                      {formatBlockerAmount(blocker.totalAmount || 0)}
                    </div>
                  </div>
                </div>
                ) : (
                <div className="grid gap-2 sm:grid-cols-3 xl:min-w-[330px]">
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {t("paymentIntegrity.totalLabel", {
                        defaultValue: "Total",
                      })}
                    </div>
                    <div className={`mt-2 text-sm font-bold ${amountTone(blocker.totalAmount)}`}>
                      {formatBlockerAmount(blocker.totalAmount || 0)}
                    </div>
                  </div>
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {t("paymentIntegrity.settledLabel", {
                        defaultValue: "Payment recorded",
                      })}
                    </div>
                    <div className="mt-2 text-sm font-bold text-emerald-800 dark:text-emerald-200">
                      {formatCurrency(blocker.settledAmount || 0)}
                    </div>
                  </div>
                  <div className="rounded-2xl border border-white/10 bg-white/4 px-3 py-3">
                    <div className="text-[11px] font-semibold uppercase tracking-[0.18em] text-slate-400">
                      {t("paymentIntegrity.outstandingLabel", {
                        defaultValue: "Amount missing from the record",
                      })}
                    </div>
                    <div className="mt-2 text-sm font-bold text-amber-800 dark:text-amber-200">
                      {formatBlockerAmount(outstanding)}
                    </div>
                  </div>
                </div>
                )}
              </div>

              <div className="mt-4 flex flex-col gap-3 xl:flex-row xl:items-center xl:justify-between">
                <div className="flex flex-wrap items-center gap-2">
                  <span
                    className={`inline-flex items-center gap-1 rounded-full border px-2.5 py-1 text-xs font-semibold uppercase tracking-wide ${getMethodBadgeClasses(
                      blocker.paymentMethod || "",
                    )}`}
                  >
                    {getMethodIcon(blocker.paymentMethod || "")}
                    {method || t("paymentIntegrity.methods.unknown")}
                  </span>
                  <span className="inline-flex rounded-full border border-slate-400/20 bg-slate-500/10 px-2.5 py-1 text-xs font-semibold uppercase tracking-wide text-slate-200">
                    {reviewPayment
                      ? getLocalizedPaymentStatus("duplicate_review", t)
                      : unsavedPayment
                        ? getLocalizedPaymentStatus("not_saved", t)
                        : status || t("paymentIntegrity.statuses.unknown")}
                  </span>
                </div>

                <div className="rounded-2xl border border-(--pos-s-border) bg-(--pos-s-surface-2) px-3 py-2 text-sm font-medium text-amber-800 dark:text-amber-200 xl:max-w-[60%]">
                  <span className="mr-2 text-xs font-bold uppercase tracking-[0.18em] text-amber-800 dark:text-amber-200">
                    {t("paymentIntegrity.fixLabel", {
                      defaultValue: "What to do",
                    })}
                  </span>
                  {difference && reviewPayment ? t("paymentReview.difference.quote",
                    { amount: formatBlockerAmount(difference / 100) }) : fix || t("paymentIntegrity.blockerFixFallback")}
                </div>
              </div>

              {reviewPayment && typeof onResolveSetAsidePayment === "function" && (
                <div className="mt-4 flex flex-wrap gap-2">
                  <button
                    type="button"
                    disabled={Boolean(resolvingKey)}
                    onClick={() => onResolveSetAsidePayment(blocker)}
                    className={`inline-flex min-h-touch items-center gap-2 rounded-2xl border border-transparent bg-amber-400 px-3 py-2 text-sm font-semibold text-slate-950 transition-transform active:scale-[0.98] active:bg-amber-300 ${
                      resolvingKey ? "cursor-not-allowed opacity-60" : ""
                    }`}
                    aria-busy={resolvingKey === setAsideResolvingKey(reviewPayment.paymentId)}
                  >
                    <Undo2 className="h-4 w-4" />
                    {resolvingKey === setAsideResolvingKey(reviewPayment.paymentId)
                      ? t("paymentIntegrity.setAsideResolving", {
                          defaultValue: "Recording...",
                        })
                      : t("paymentIntegrity.setAsideReturnedAction", {
                          defaultValue: "Money given back to the customer",
                        })}
                  </button>
                  {difference > 0 && (
                    <button type="button" data-testid="return-difference" disabled={Boolean(resolvingKey)}
                      onClick={() => onResolveSetAsidePayment(blocker, due)}
                      className="min-h-touch rounded-2xl bg-(--pos-s-yellow) px-3 py-2 text-sm font-semibold text-black active:scale-[0.98]">
                      {t("paymentReview.difference.action")}
                    </button>
                  )}
                </div>
              )}

              {unsavedPayment && (
                <div className="mt-4 flex flex-wrap gap-2">
                  {unsavedPayment.canSaveAgain && typeof onSaveUnsavedPayment === "function" && (
                    <button
                      type="button"
                      disabled={Boolean(resolvingKey)}
                      onClick={() => onSaveUnsavedPayment(blocker)}
                      className={`inline-flex min-h-touch items-center gap-2 rounded-2xl border border-transparent bg-(--pos-s-yellow) px-3 py-2 text-sm font-semibold text-black transition-transform active:scale-[0.98] ${
                        resolvingKey ? "cursor-not-allowed opacity-60" : ""
                      }`}
                      aria-busy={resolvingKey === unsavedSavingKey(unsavedPayment.idempotencyKey)}
                    >
                      <RotateCcw className="h-4 w-4" />
                      {resolvingKey === unsavedSavingKey(unsavedPayment.idempotencyKey)
                        ? t("paymentIntegrity.unsavedSaving", {
                            defaultValue: "Saving...",
                          })
                        : isManualTwintRecord(unsavedPayment) ? t('twintPayment.saveOriginal') : t("paymentIntegrity.unsavedSaveAgainAction", {
                            defaultValue: "Save payment again",
                          })}
                    </button>
                  )}
                  {typeof onResolveUnsavedPayment === "function" && unsavedPayment.method !== 'twint' && (
                    <button
                      type="button"
                      disabled={Boolean(resolvingKey)}
                      onClick={() => onResolveUnsavedPayment(blocker)}
                      className={`inline-flex min-h-touch items-center gap-2 rounded-2xl border border-(--pos-s-border) bg-(--pos-s-surface-2) px-3 py-2 text-sm font-semibold text-amber-800 dark:text-amber-200 transition-transform active:scale-[0.98] active:bg-(--pos-s-surface-2) ${
                        resolvingKey ? "cursor-not-allowed opacity-60" : ""
                      }`}
                      aria-busy={resolvingKey === unsavedResolvingKey(unsavedPayment.idempotencyKey)}
                    >
                      <Undo2 className="h-4 w-4" />
                      {resolvingKey === unsavedResolvingKey(unsavedPayment.idempotencyKey)
                        ? t("paymentIntegrity.unsavedResolving", {
                            defaultValue: "Recording...",
                          })
                        : t("paymentIntegrity.unsavedReturnedAction", {
                            defaultValue: "Money given back to the customer",
                          })}
                    </button>
                  )}
                  {typeof onResolveTwintReturned === "function" && isManualTwintRecord(unsavedPayment) && !unsavedPayment.canSaveAgain && (
                    <button
                      type="button"
                      disabled={Boolean(resolvingKey)}
                      onClick={() => onResolveTwintReturned(blocker)}
                      data-testid={`twint-returned-${unsavedPayment.idempotencyKey}`}
                      className={`inline-flex min-h-touch items-center gap-2 rounded-2xl border border-(--pos-s-border) bg-(--pos-s-surface-2) px-3 py-2 text-sm font-semibold text-amber-800 dark:text-amber-200 transition-transform active:scale-[0.98] active:bg-(--pos-s-surface-2) ${
                        resolvingKey ? "cursor-not-allowed opacity-60" : ""
                      }`}
                      aria-busy={resolvingKey === unsavedResolvingKey(unsavedPayment.idempotencyKey)}
                    >
                      <Undo2 className="h-4 w-4" />
                      {resolvingKey === unsavedResolvingKey(unsavedPayment.idempotencyKey)
                        ? t("paymentIntegrity.unsavedResolving", {
                            defaultValue: "Recording...",
                          })
                        : t("twintPayment.returned.button", {
                            defaultValue: "Returned via TWINT outside the POS",
                          })}
                    </button>
                  )}
                </div>
              )}

              {typeof onCloseHeldEdit === "function" && isHeldEdit(blocker) && (
                <div className="mt-4 flex flex-wrap gap-2">
                  <p className="w-full text-sm text-amber-800 dark:text-amber-200">
                    {t("modals.zReport.heldEditApprovalSubtitle")}
                  </p>
                  <button
                    type="button"
                    disabled={Boolean(resolvingKey)}
                    onClick={() => onCloseHeldEdit(blocker)}
                    data-testid={`close-held-edit-${blocker.orderId}`}
                    className={`inline-flex min-h-touch items-center gap-2 rounded-2xl border border-(--pos-s-border) bg-(--pos-s-surface-2) px-3 py-2 text-sm font-semibold text-amber-800 dark:text-amber-200 transition-transform active:scale-[0.98] active:bg-(--pos-s-surface-2) ${
                      resolvingKey ? "cursor-not-allowed opacity-60" : ""
                    }`}
                    aria-busy={resolvingKey === heldEditClosingKey(blocker.orderId)}
                  >
                    <Undo2 className="h-4 w-4" />
                    {resolvingKey === heldEditClosingKey(blocker.orderId)
                      ? t("paymentIntegrity.heldEditClosing", {
                          defaultValue: "Closing...",
                        })
                      : t("paymentIntegrity.heldEditCloseAction", {
                          defaultValue: "Close without recording money (manager)",
                        })}
                  </button>
                  {onDiscardHeldEdit && <button type="button" disabled={Boolean(resolvingKey)}
                    onClick={() => onDiscardHeldEdit(blocker)} data-testid={`discard-held-edit-${blocker.orderId}`}
                    className="min-h-11 rounded-2xl border px-3 py-2 text-sm font-semibold">
                    {t('modals.menu.editDiscard')}
                  </button>}
                </div>
              )}

              {canResolveHere && (
                <div className="mt-4 flex flex-wrap gap-2">
                  {resolveMethods.map((method) => {
                    const buttonKey = `${blocker.orderId}:${method}`;
                    const isResolving = resolvingKey === buttonKey;
                    const isBusy = Boolean(resolvingKey) && resolvingKey !== buttonKey;
                    const isPreferred = preferredMethod === method;
                    // Wave ΣΤ7: the preferred way is the one yellow primary; the other is a neutral secondary.
                    const baseClasses = isPreferred
                      ? "border-(--pos-s-yellow) bg-(--pos-s-yellow) text-black"
                      : "border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-border)";
                    const icon =
                      method === "cash" ? (
                        <CashHandIcon className="h-4 w-4" />
                      ) : (
                        <CreditCard className="h-4 w-4" />
                      );

                    return (
                      <button
                        key={buttonKey}
                        type="button"
                        disabled={Boolean(resolvingKey)}
                        onClick={() => onResolveBlocker?.(blocker, method)}
                        className={`inline-flex min-h-touch items-center gap-2 rounded-2xl border px-3 py-2 text-sm font-semibold transition-transform active:scale-[0.98] ${baseClasses} ${
                          Boolean(resolvingKey)
                            ? "cursor-not-allowed opacity-60"
                            : ""
                        }`}
                        aria-busy={isResolving}
                      >
                        {icon}
                        {isResolving
                          ? t("modals.zReport.resolvingPayment")
                          : t(
                              method === "cash"
                                ? "modals.zReport.resolveBlockerCash"
                                : "modals.zReport.resolveBlockerCard",
                              {
                                amount: formatBlockerAmount(outstanding),
                              },
                            )}
                        {isBusy ? null : (
                          <span className="text-xs opacity-80">
                            {formatBlockerAmount(outstanding)}
                          </span>
                        )}
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
          );
        })}
      </div>
    </div>
  );
}

export default UnsettledPaymentBlockersPanel;
