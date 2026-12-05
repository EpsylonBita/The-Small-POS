/**
 * Invoice with the customer's details for a paid sale (founder, 03/12/2026), Windows till.
 *
 * The server issues the invoice and its number (`/api/pos/sale-invoices`); the till never
 * invents one, so offline it issues nothing and says so. The printed rows come from the
 * shared layout (`saleInvoiceRows`) and are frozen with the print job (`sale_invoice`), so a
 * reprint prints the same document. Nothing here touches the order, its payments or the Z.
 */
import { getBridge } from '../../lib';
import { posApiGet, posApiPost } from '../utils/api-helpers';
import { retainedBranchTimeZone } from '../utils/branch-time';
import {
  saleInvoiceCountryAllowed,
  saleInvoiceErrorCode,
  saleInvoiceFromRow,
  saleInvoiceRows,
  type SaleInvoiceCustomerInput,
  type SaleInvoiceDocument,
  type SaleInvoiceErrorCode,
  type SaleInvoiceRow,
} from '../../../../shared/pos/sale-invoice';

export interface SaleInvoiceOrderRef {
  /** The server's order id, when the till knows it. */
  orderId: string | null;
  /** The till's own order id (`orders.client_order_id` on the server). */
  clientOrderId: string | null;
}

export class SaleInvoiceError extends Error {
  constructor(readonly code: SaleInvoiceErrorCode) {
    super(code);
  }
}

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

function query(ref: SaleInvoiceOrderRef): string {
  const params = new URLSearchParams();
  if (ref.orderId && UUID.test(ref.orderId)) params.set('orderId', ref.orderId);
  if (ref.clientOrderId) params.set('clientOrderId', ref.clientOrderId);
  return params.toString();
}

/** Whether this till's store may issue the invoice (its VAT country; Switzerland only). */
export async function saleInvoiceAvailableHere(): Promise<boolean> {
  try {
    const country = await getBridge().settings.get('tax', 'vat_country');
    return saleInvoiceCountryAllowed(typeof country === 'string' ? country : null);
  } catch {
    return false;
  }
}

/** The order's invoice, or null when it has none yet. */
export async function fetchSaleInvoice(ref: SaleInvoiceOrderRef): Promise<SaleInvoiceDocument | null> {
  const result = await posApiGet<{ success?: boolean; invoice?: SaleInvoiceDocument | null }>(
    `/pos/sale-invoices?${query(ref)}`,
  );
  if (!result.success) throw new SaleInvoiceError(saleInvoiceErrorCode(result.code ?? result.error));
  return result.data?.invoice ?? null;
}

export async function issueSaleInvoice(input: {
  ref: SaleInvoiceOrderRef;
  requestId: string;
  customer: SaleInvoiceCustomerInput;
  language: string;
  staffId: string | null;
}): Promise<{ created: boolean; invoice: SaleInvoiceDocument }> {
  const result = await posApiPost<{ success?: boolean; created?: boolean; invoice?: SaleInvoiceDocument }>(
    '/pos/sale-invoices',
    {
      orderId: input.ref.orderId && UUID.test(input.ref.orderId) ? input.ref.orderId : null,
      clientOrderId: input.ref.clientOrderId,
      clientRequestId: input.requestId,
      language: input.language,
      staffId: input.staffId && UUID.test(input.staffId) ? input.staffId : null,
      customer: input.customer,
    },
  );
  if (!result.success || !result.data?.invoice) {
    throw new SaleInvoiceError(saleInvoiceErrorCode(result.code ?? result.error));
  }
  return { created: result.data.created === true, invoice: result.data.invoice };
}

/** The store's calendar zone when the till holds it; otherwise the PC's own zone. */
async function invoiceTimeZone(): Promise<string | undefined> {
  try {
    const branchId = await getBridge().terminalConfig.getBranchId();
    return branchId ? await retainedBranchTimeZone(branchId) : undefined;
  } catch {
    return undefined;
  }
}

export async function saleInvoicePrintRows(invoice: SaleInvoiceDocument): Promise<SaleInvoiceRow[]> {
  const zone = await invoiceTimeZone();
  return saleInvoiceRows(invoice, { timeZone: zone });
}

/** Queue the invoice on the receipt printer with its rows frozen. */
export async function printSaleInvoice(invoice: SaleInvoiceDocument): Promise<void> {
  const rows = await saleInvoicePrintRows(invoice);
  const result = await getBridge().printer.submitJob({
    entityType: 'sale_invoice',
    entityId: invoice.id,
    document: { invoiceId: invoice.id, invoiceNumber: invoice.invoiceNumber, rows },
  });
  if (!result?.success) throw new SaleInvoiceError('INVOICE_FAILED');
}

export { saleInvoiceFromRow };
