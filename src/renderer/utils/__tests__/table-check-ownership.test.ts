import { describe, expect, it } from 'vitest';
import { buildUnpaidAmountByItemId, hydrateTableCheckItems, mergeTableCheckPayments, paymentBelongsToTableSession, sumTableCheckLineTotals, quoteTableItemQuantity } from '../tableCheckPayments';

describe('split table check ownership', () => {
  const original = [{ id: 'item-1', menu_item_id: 'menu-1', name: 'QA', quantity: 3, unit_price: 10, total_price: 30 }];

  it('keeps the exact remaining cent and consumes differently priced allocation rows in canonical order', () => {
    expect(quoteTableItemQuantity([{order_item_id:'item-1',quantity:2,paid_quantity:1,outstanding_amount_cents:334}], 'item-1', 1, 3.34, 1)).toBe(3.34);
    const rows = [{order_item_id:'item-1',quantity:1,paid_quantity:0,outstanding_amount_cents:301},
      {order_item_id:'item-1',quantity:1,paid_quantity:0,outstanding_amount_cents:200}];
    expect(quoteTableItemQuantity(rows,'item-1',1,5.01,2)).toBe(3.01);
    expect(quoteTableItemQuantity(rows,'item-1',2,5.01,2)).toBe(5.01);
    expect(quoteTableItemQuantity([{order_item_id:'item-1',quantity:1,paid_quantity:0.5,outstanding_amount_cents:51}], 'item-1', 0.5, 0.51, 0.5)).toBe(0.51);
  });

  it('keeps 2 x 10 at source and 1 x 10 at target across repeated hydration from a stale full local order', () => {
    const source = [{ order_item_id: 'item-1', quantity: 2, status: 'open' }];
    const target = [{ order_item_id: 'item-1', quantity: 1, status: 'open' }];
    let sourceItems = original;
    let targetItems = original;
    for (let reopen = 0; reopen < 3; reopen += 1) {
      sourceItems = hydrateTableCheckItems(sourceItems, original, source) as typeof original;
      targetItems = hydrateTableCheckItems(targetItems, original, target) as typeof original;
      expect(sourceItems[0].quantity).toBe(2);
      expect(targetItems[0].quantity).toBe(1);
      expect(sumTableCheckLineTotals(sourceItems)).toBe(20);
      expect(sumTableCheckLineTotals(targetItems)).toBe(10);
    }
  });

  it('rounds half a cent consistently for fractional quantities and the legacy fallback', () => {
    const rows = [{order_item_id:'item-1',quantity:0.1,paid_quantity:0,outstanding_amount_cents:43}];
    expect(quoteTableItemQuantity(rows,'item-1',0.05,0.43,0.1)).toBe(0.22);
    expect(quoteTableItemQuantity([],'item-1',0.05,0.43,0.1)).toBe(0.22);
    expect(quoteTableItemQuantity(rows,'item-1',0.1,0.43,0.1)).toBe(0.43);
  });

  it('does not resurrect a fully transferred source and preserves destination effective pricing', () => {
    expect(hydrateTableCheckItems([], original, [{ order_item_id: 'item-1', quantity: 3, status: 'transferred' }])).toEqual([]);
    const items = hydrateTableCheckItems(original, original, [{
      order_item_id: 'item-1', quantity: 1, status: 'open', metadata: { effective_unit_price: 8, original_unit_price: 10 },
    }]);
    expect(sumTableCheckLineTotals(items)).toBe(8);
  });

  it('uses the refreshed allocation cents after a transferred check receives a discount', () => {
    const stale = [
      { id: 'main', name: 'Main', quantity: 1, unit_price: 11, total_price: 11 },
      { id: 'beer', name: 'Beer', quantity: 3, unit_price: 4.5, total_price: 13.5 },
      { id: 'cola', name: 'Cola', quantity: 1, unit_price: 2.5, total_price: 2.5 },
    ];
    const current = [
      { ...stale[0], unit_price: 10, total_price: 10, original_unit_price: 11, is_price_overridden: true },
      { ...stale[1], quantity: 1, total_price: 4.5 },
      stale[2],
    ];
    const items = hydrateTableCheckItems(current, stale, [
      { order_item_id: 'main', quantity: 1, status: 'open', item_total_cents: 1000, metadata: { effective_unit_price: 11 } },
      { order_item_id: 'beer', quantity: 1, status: 'open', item_total_cents: 450 },
      { order_item_id: 'beer', quantity: 2, status: 'transferred', item_total_cents: 900 },
      { order_item_id: 'cola', quantity: 1, status: 'open', item_total_cents: 250 },
    ]);
    expect(sumTableCheckLineTotals(items)).toBe(17);
    expect(items[0]).toMatchObject({ unit_price: 10, original_unit_price: 11, is_price_overridden: true });
  });

  it('attributes explicit and legacy receipts to only their owning check', () => {
    const payments = [{ table_session_id: 'source', amount: 15 }, { tableSessionId: 'source', amount: 15 }, { amount: 4 }];
    expect(payments.filter(payment => paymentBelongsToTableSession(payment, 'target', 'source'))).toEqual([]);
    expect(payments.filter(payment => paymentBelongsToTableSession(payment, 'source', 'source'))).toHaveLength(3);
    expect(paymentBelongsToTableSession({ amount: 4 }, 'target')).toBe(false);
  });

  it('deduplicates a synced receipt while retaining a distinct pending receipt', () => {
    const remote = [{ id: 'remote-1', metadata: { local_payment_id: 'local-1' }, amount: 5, table_session_id: 'source' }];
    const local = [{ id: 'local-1', remote_payment_id: 'remote-1', amount: 5, table_session_id: 'source' },
      { id: 'local-2', amount: 3, table_session_id: 'source' }];
    expect(mergeTableCheckPayments<Record<string, unknown>>(remote, local).reduce((sum, row) => sum + Number(row.amount), 0)).toBe(8);
  });

  it('uses stable paid item identity when a split check no longer has the original line indexes', () => {
    const items = [{ id: 'second-line', total: 10 }];
    const paid = [{ order_item_id: 'second-line', itemIndex: 1, itemAmount: 5 }];
    expect(buildUnpaidAmountByItemId(items, paid, 5, item => item.total).get('second-line')).toBe(5);
    expect(buildUnpaidAmountByItemId(items, [{ order_item_id: 'first-line', itemIndex: 0, itemAmount: 5 }], 0, item => item.total).get('second-line')).toBe(10);
  });

  it('keeps a pending source receipt during an authoritative compatible merge without assigning it to another partial check', () => {
    const payment = { table_session_id: 'old-owner', amount: 5 };
    expect(paymentBelongsToTableSession(payment, 'merged-owner', 'merged-owner', ['old-owner'])).toBe(true);
    expect(paymentBelongsToTableSession(payment, 'partial-target', 'merged-owner', ['old-owner'])).toBe(false);
  });
});
