import { describe, expect, it } from 'vitest';
import { endsAtTheCounterWhenPaid } from '../paidCounterSale';

// Retail simulation #114 (02/12/2026): a shop's sale paid in full stayed `pending` with a running timer.
const product = { retail_product_id: 'p-1', retail_variant_id: 'v-1', menu_item_id: 'p-1' };
const deposit = { line_role: 'deposit', is_manual: true, menu_item_id: null };
const service = { service_id: 's-1' };
const menuLine = { menu_item_id: 'm-1' };

describe('a sale that ends at the counter once paid', () => {
  it('a pickup of products ends, even though product lines carry menu_item_id', () => {
    expect(endsAtTheCounterWhenPaid('pickup', [product])).toBe(true);
    expect(endsAtTheCounterWhenPaid('takeaway', [product, product])).toBe(true);
  });

  it('a product with its returnable-container deposit ends', () => {
    expect(endsAtTheCounterWhenPaid('pickup', [product, deposit])).toBe(true);
  });

  it('a sale with a service line is left to the salon rule', () => {
    expect(endsAtTheCounterWhenPaid('pickup', [service, product])).toBe(false);
    expect(endsAtTheCounterWhenPaid('service', [product])).toBe(false);
  });

  it.each([
    ['a delivery', 'delivery', [product]],
    ['a table', 'dine-in', [product]],
    ['no lines', 'pickup', []],
    ['a menu line for the kitchen', 'pickup', [menuLine]],
    ['products mixed with a menu line', 'pickup', [product, menuLine]],
    ['a manual line', 'pickup', [product, { is_manual: true, menu_item_id: null }]],
    ['a deposit alone', 'pickup', [deposit]],
    ['a line from an appointment', 'pickup', [{ ...service, appointment_id: 'a-1' }]],
  ])('%s does not end at the counter', (_label, orderType, lines) => {
    expect(endsAtTheCounterWhenPaid(orderType, lines as never)).toBe(false);
  });
});
