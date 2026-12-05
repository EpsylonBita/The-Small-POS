import React, { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { FileText, Loader2, Printer } from 'lucide-react';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import {
  fetchSaleInvoice,
  issueSaleInvoice,
  printSaleInvoice,
  saleInvoicePrintRows,
  SaleInvoiceError,
  type SaleInvoiceOrderRef,
} from '../../services/SaleInvoiceService';
import {
  newSaleInvoiceRequestId,
  normalizeSaleInvoiceCustomer,
  saleInvoiceCustomerProblemKey,
  saleInvoiceErrorCode,
  saleInvoiceErrorKey,
  saleInvoiceLanguage,
  type SaleInvoiceCustomer,
  type SaleInvoiceCustomerInput,
  type SaleInvoiceDocument,
  type SaleInvoiceRow,
} from '../../../../../shared/pos/sale-invoice';

/**
 * Invoice with the customer's details for a paid sale (founder, 03/12/2026).
 * Form → check → issue: the number is allocated only on «Issue and print». An issued
 * invoice is shown and can be printed again, never changed. Nothing here touches the
 * order, its payments or the Z.
 */
interface SaleInvoiceModalProps {
  isOpen: boolean;
  onClose: () => void;
  orderRef: SaleInvoiceOrderRef;
  /** What the order already knows, to save typing. */
  initialCustomer?: SaleInvoiceCustomerInput;
  staffId: string | null;
}

type Step = 'loading' | 'form' | 'confirm' | 'issuing' | 'done';
const FIELDS: Array<keyof SaleInvoiceCustomerInput> = ['company', 'name', 'address', 'postalCode', 'city', 'country', 'vatId'];

export function InvoicePaper({ rows }: { rows: SaleInvoiceRow[] }) {
  return (
    <div
      data-testid="sale-invoice-paper"
      className="mx-auto w-full max-w-md rounded-xl border border-zinc-300 bg-white p-4 font-mono text-[13px] leading-5 text-black shadow-inner"
    >
      {rows.map((row, index) => {
        if (row.kind === 'rule') return <div key={index} className="my-1 border-t border-dashed border-zinc-400" />;
        if (row.kind === 'title') return <div key={index} className="my-1 text-center text-lg font-black tracking-wide">{row.text}</div>;
        if (row.kind === 'center') return <div key={index} className={`text-center ${row.bold ? 'font-bold' : ''}`}>{row.text}</div>;
        if (row.kind === 'text') return <div key={index} className={`whitespace-pre-wrap ${row.bold ? 'font-bold' : ''}`}>{row.text}</div>;
        return (
          <div key={index} className={`flex justify-between gap-3 ${row.bold ? 'font-bold' : ''}`}>
            <span className="min-w-0 break-words">{row.label}</span>
            <span className="shrink-0 tabular-nums">{row.value}</span>
          </div>
        );
      })}
    </div>
  );
}

const primaryButton =
  'pos-raised pos-raised--yellow flex min-h-[52px] w-full items-center justify-center gap-2 rounded-2xl bg-yellow-400 px-4 text-base font-bold text-black transition active:translate-y-px disabled:opacity-50';
const secondaryButton =
  'flex min-h-[52px] w-full items-center justify-center gap-2 rounded-2xl border border-zinc-300 bg-zinc-100 px-4 text-sm font-semibold text-zinc-800 transition active:bg-zinc-200 dark:border-white/10 dark:bg-zinc-900 dark:text-zinc-100 dark:active:bg-zinc-800';

export const SaleInvoiceModal: React.FC<SaleInvoiceModalProps> = ({ isOpen, onClose, orderRef, initialCustomer, staffId }) => {
  const { t, i18n } = useTranslation();
  const [step, setStep] = useState<Step>('loading');
  const [form, setForm] = useState<SaleInvoiceCustomerInput>({ country: 'CH', ...initialCustomer });
  const [customer, setCustomer] = useState<SaleInvoiceCustomer | null>(null);
  const [problem, setProblem] = useState<{ key: string; field?: string } | null>(null);
  const [invoice, setInvoice] = useState<SaleInvoiceDocument | null>(null);
  const [rows, setRows] = useState<SaleInvoiceRow[]>([]);
  const [notice, setNotice] = useState<{ tone: 'ok' | 'error'; text: string } | null>(null);
  // One request id while this form is open: a retry after a lost answer gets the same invoice.
  const requestId = useRef(newSaleInvoiceRequestId(() => crypto.randomUUID()));

  const say = (key: string, options?: Record<string, unknown>) => t(`saleInvoice.${key}`, options ?? {}) as string;

  const showInvoice = async (doc: SaleInvoiceDocument, created: boolean) => {
    setInvoice(doc);
    setRows(await saleInvoicePrintRows(doc));
    setStep('done');
    setNotice({ tone: 'ok', text: say(created ? 'issued' : 'alreadyIssued', { number: doc.invoiceNumber }) });
  };

  useEffect(() => {
    if (!isOpen) return;
    let cancelled = false;
    setStep('loading');
    setNotice(null);
    fetchSaleInvoice(orderRef)
      .then(async (existing) => {
        if (cancelled) return;
        if (existing) await showInvoice(existing, false);
        else setStep('form');
      })
      .catch(() => {
        // Unknown now: the form still opens; issuing asks the server again.
        if (!cancelled) setStep('form');
      });
    return () => { cancelled = true; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isOpen, orderRef.orderId, orderRef.clientOrderId]);

  const check = () => {
    const result = normalizeSaleInvoiceCustomer(form);
    if (!result.ok) {
      setProblem({ key: saleInvoiceCustomerProblemKey(result.problem), field: result.field });
      return;
    }
    setProblem(null);
    setCustomer(result.customer);
    setStep('confirm');
  };

  const print = async (doc: SaleInvoiceDocument) => {
    try {
      await printSaleInvoice(doc);
      setNotice(previous => ({ tone: 'ok', text: [previous?.tone === 'ok' ? previous.text : '', say('printed')].filter(Boolean).join(' ') }));
    } catch {
      setNotice({ tone: 'error', text: say('printFailed') });
    }
  };

  const issue = async () => {
    if (!customer) return;
    setStep('issuing');
    setNotice(null);
    try {
      const result = await issueSaleInvoice({
        ref: orderRef,
        requestId: requestId.current,
        customer,
        language: saleInvoiceLanguage(i18n.language),
        staffId,
      });
      await showInvoice(result.invoice, result.created);
      await print(result.invoice);
    } catch (error) {
      const code = error instanceof SaleInvoiceError ? error.code : saleInvoiceErrorCode(error);
      setStep('confirm');
      setNotice({ tone: 'error', text: say(`errors.${saleInvoiceErrorKey(code)}`) });
    }
  };

  const summary = useMemo(() => {
    if (!customer) return [];
    return [customer.company, customer.name, customer.address, [customer.postalCode, customer.city].filter(Boolean).join(' '),
      customer.country, customer.vatId].filter((line): line is string => Boolean(line));
  }, [customer]);

  return (
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={onClose}
      size="md"
      title={say('title')}
      closeDisabled={step === 'issuing'}
      footer={(
        <div className="grid grid-cols-2 gap-3 px-6 py-4">
          {step === 'form' && (
            <>
              <button type="button" className={secondaryButton} onClick={onClose}>{say('close')}</button>
              <button type="button" data-testid="sale-invoice-continue" className={primaryButton} onClick={check}>{say('continue')}</button>
            </>
          )}
          {(step === 'confirm' || step === 'issuing') && (
            <>
              <button type="button" className={secondaryButton} disabled={step === 'issuing'} onClick={() => setStep('form')}>{say('edit')}</button>
              <button type="button" data-testid="sale-invoice-issue" className={primaryButton} disabled={step === 'issuing'} onClick={() => void issue()}>
                {step === 'issuing' ? <Loader2 className="h-5 w-5 animate-spin" aria-hidden /> : <FileText className="h-5 w-5" aria-hidden />}
                {step === 'issuing' ? say('issuing') : say('issue')}
              </button>
            </>
          )}
          {step === 'done' && invoice && (
            <>
              <button type="button" className={secondaryButton} onClick={onClose}>{say('close')}</button>
              <button type="button" data-testid="sale-invoice-print-again" className={primaryButton} onClick={() => void print(invoice)}>
                <Printer className="h-5 w-5" aria-hidden />{say('printAgain')}
              </button>
            </>
          )}
          {step === 'loading' && (
            <button type="button" className={`${secondaryButton} col-span-2`} onClick={onClose}>{say('close')}</button>
          )}
        </div>
      )}
    >
      <div className="space-y-4 px-1 pb-2">
        {step === 'loading' && (
          <div className="flex items-center justify-center gap-2 py-10 text-sm text-zinc-600 dark:text-zinc-300">
            <Loader2 className="h-5 w-5 animate-spin" aria-hidden />{say('loading')}
          </div>
        )}
        {step === 'form' && (
          <>
            <p className="text-sm text-zinc-600 dark:text-zinc-300">{say('hint')}</p>
            <div className="grid grid-cols-2 gap-3">
              {FIELDS.map((field) => (
                <label key={field} className={`flex flex-col gap-1 text-sm font-semibold ${field === 'company' || field === 'name' || field === 'address' || field === 'vatId' ? 'col-span-2' : ''}`}>
                  <span>{say(`fields.${field}`)}</span>
                  <input
                    data-testid={`sale-invoice-field-${field}`}
                    type="text"
                    value={form[field] ?? ''}
                    maxLength={field === 'country' ? 2 : 160}
                    aria-invalid={problem?.field === field ? true : undefined}
                    onChange={(event) => setForm(current => ({ ...current, [field]: field === 'country' ? event.target.value.toUpperCase() : event.target.value }))}
                    className={`liquid-glass-modal-input pos-glass-field min-h-touch w-full px-4 ${problem?.field === field ? 'ring-2 ring-rose-500' : ''}`}
                  />
                </label>
              ))}
            </div>
            {problem && <p role="alert" className="text-sm font-semibold text-rose-600 dark:text-rose-400">{say(`errors.${problem.key}`)}</p>}
          </>
        )}
        {(step === 'confirm' || step === 'issuing') && (
          <>
            <h3 className="text-base font-bold">{say('confirmTitle')}</h3>
            <div data-testid="sale-invoice-summary" className="rounded-2xl border border-zinc-300 bg-white p-4 text-base leading-6 text-black dark:border-white/10 dark:bg-zinc-900 dark:text-zinc-100">
              {summary.map((line, index) => <div key={index} className={index === 0 ? 'font-bold' : ''}>{line}</div>)}
            </div>
            <p className="text-sm text-zinc-600 dark:text-zinc-300">{say('confirmText')}</p>
          </>
        )}
        {step === 'done' && <InvoicePaper rows={rows} />}
        {notice && (
          <p role={notice.tone === 'error' ? 'alert' : 'status'} className={`text-sm font-semibold ${notice.tone === 'error' ? 'text-rose-600 dark:text-rose-400' : 'text-emerald-700 dark:text-emerald-400'}`}>
            {notice.text}
          </p>
        )}
      </div>
    </LiquidGlassModal>
  );
};

export default SaleInvoiceModal;
