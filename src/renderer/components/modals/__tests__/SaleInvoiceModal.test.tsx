import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import i18next from 'i18next';
import { I18nextProvider, initReactI18next } from 'react-i18next';
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import ui from '../../../../../../shared/pos/sale-invoice-ui.json';

// Invoice with the customer's details (founder 03/12/2026). The number is allocated only on
// «Issue and print», after the cashier checked the details; an issued invoice is shown and
// printed again, never issued twice; a refusal is said in plain words, never as a code.

const mock = vi.hoisted(() => ({
  fetchSaleInvoice: vi.fn(),
  issueSaleInvoice: vi.fn(),
  printSaleInvoice: vi.fn(),
}));

vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ children, footer, isOpen, title }: any) =>
    isOpen ? (<div><h2>{title}</h2>{children}{footer}</div>) : null,
}));
vi.mock('../../../services/SaleInvoiceService', async () => {
  const shared = await import('../../../../../../shared/pos/sale-invoice');
  class SaleInvoiceError extends Error {
    constructor(readonly code: string) { super(code); }
  }
  return {
    SaleInvoiceError,
    fetchSaleInvoice: mock.fetchSaleInvoice,
    issueSaleInvoice: mock.issueSaleInvoice,
    printSaleInvoice: mock.printSaleInvoice,
    saleInvoicePrintRows: async (doc: any) => shared.saleInvoiceRows(doc, { timeZone: 'Europe/Zurich' }),
  };
});

import { SaleInvoiceModal } from '../SaleInvoiceModal';
import { saleInvoiceFromRow } from '../../../../../../shared/pos/sale-invoice';
import vectors from '../../../../../../shared/pos/__fixtures__/sale-invoice-vectors.json';

const invoice = saleInvoiceFromRow(vectors.registeredRow as Record<string, unknown>);
const orderRef = { orderId: '6f1d2c3b-0000-4000-8000-00000000b001', clientOrderId: 'local-1' };

beforeAll(async () => {
  await i18next.use(initReactI18next).init({
    lng: 'fr',
    resources: { fr: { translation: { saleInvoice: (ui as any).fr } } },
    interpolation: { escapeValue: false },
  });
});

beforeEach(() => {
  mock.fetchSaleInvoice.mockReset().mockResolvedValue(null);
  mock.issueSaleInvoice.mockReset();
  mock.printSaleInvoice.mockReset().mockResolvedValue(undefined);
});
afterEach(cleanup);

const renderModal = () =>
  render(
    <I18nextProvider i18n={i18next}>
      <SaleInvoiceModal isOpen onClose={vi.fn()} orderRef={orderRef} staffId={null} />
    </I18nextProvider>,
  );

describe('SaleInvoiceModal (Windows)', () => {
  it('shows an issued invoice and prints it again without issuing another one', async () => {
    mock.fetchSaleInvoice.mockResolvedValue(invoice);
    renderModal();
    const paper = await screen.findByTestId('sale-invoice-paper');
    expect(paper).toHaveTextContent('03.12.2026 10:55');
    expect(paper).not.toHaveTextContent(invoice.orderId);
    expect(screen.getByText('Cette vente a déjà la facture 2026-00001.')).toBeTruthy();
    fireEvent.click(screen.getByTestId('sale-invoice-print-again'));
    await waitFor(() => expect(mock.printSaleInvoice).toHaveBeenCalledWith(invoice));
    expect(mock.issueSaleInvoice).not.toHaveBeenCalled();
  });

  it('asks for the city before anything is issued', async () => {
    renderModal();
    fireEvent.change(await screen.findByTestId('sale-invoice-field-company'), { target: { value: 'Dupont SA' } });
    fireEvent.click(screen.getByTestId('sale-invoice-continue'));
    expect(screen.getByRole('alert').textContent).toBe('Saisissez le nom ou l\'entreprise, et la localité.');
    expect(mock.issueSaleInvoice).not.toHaveBeenCalled();
  });

  it('issues only on «Émettre et imprimer», after the check, then prints', async () => {
    mock.issueSaleInvoice.mockResolvedValue({ created: true, invoice });
    renderModal();
    fireEvent.change(await screen.findByTestId('sale-invoice-field-company'), { target: { value: ' Dupont SA ' } });
    fireEvent.change(screen.getByTestId('sale-invoice-field-city'), { target: { value: 'Lausanne' } });
    fireEvent.click(screen.getByTestId('sale-invoice-continue'));
    expect(screen.getByTestId('sale-invoice-summary').textContent).toContain('Dupont SA');
    expect(mock.issueSaleInvoice).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId('sale-invoice-issue'));
    await waitFor(() => expect(mock.printSaleInvoice).toHaveBeenCalledWith(invoice));
    expect(mock.issueSaleInvoice).toHaveBeenCalledTimes(1);
    expect(mock.issueSaleInvoice.mock.calls[0][0]).toMatchObject({
      ref: orderRef,
      language: 'fr',
      customer: { company: 'Dupont SA', city: 'Lausanne', country: 'CH' },
    });
    expect(screen.getByTestId('sale-invoice-paper').textContent).toContain('FACTURE');
  });

  it('keeps the same request id when the cashier retries after a refusal, and says why in plain words', async () => {
    const { SaleInvoiceError } = await import('../../../services/SaleInvoiceService');
    mock.issueSaleInvoice
      .mockRejectedValueOnce(new (SaleInvoiceError as any)('INVOICE_OFFLINE'))
      .mockResolvedValueOnce({ created: true, invoice });
    renderModal();
    fireEvent.change(await screen.findByTestId('sale-invoice-field-name'), { target: { value: 'Marie Dupont' } });
    fireEvent.change(screen.getByTestId('sale-invoice-field-city'), { target: { value: 'Lausanne' } });
    fireEvent.click(screen.getByTestId('sale-invoice-continue'));
    fireEvent.click(screen.getByTestId('sale-invoice-issue'));
    expect((await screen.findByRole('alert')).textContent).toContain('Pas de connexion. La vente est enregistrée');
    expect(screen.queryByText(/INVOICE_/)).toBeNull();
    fireEvent.click(screen.getByTestId('sale-invoice-issue'));
    await waitFor(() => expect(mock.issueSaleInvoice).toHaveBeenCalledTimes(2));
    expect(mock.issueSaleInvoice.mock.calls[1][0].requestId).toBe(mock.issueSaleInvoice.mock.calls[0][0].requestId);
  });
});
