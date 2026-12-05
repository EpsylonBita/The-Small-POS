/**
 * Review of the release (04/12/2026): in a by-items split, a portion holding only the tip line could take a
 * discount. Its payment then carried the whole tip on less money than the tip, and the till refused it
 * (PAYMENT_INVALID_REQUEST: the tip exceeds the amount received), so the cashier could not finish the split.
 */
import { describe, expect, it } from 'vitest';
import { applyPortionFinancials, type SplitPortion } from '../SplitPaymentModal';

const portion = (items: Array<{ totalPrice: number; isTip?: boolean }>): SplitPortion => ({
  id: 'p1', label: 'Person 1', method: 'cash', amount: 0, grossAmount: 0, discountAmount: 0, status: 'draft', paymentOrigin: 'manual',
  items: items.map((item, index) => ({ name: item.isTip ? 'Tip' : `Item ${index}`, quantity: 1, price: item.totalPrice, totalPrice: item.totalPrice, itemIndex: index, ...(item.isTip ? { isTip: true, isSynthetic: true } : {}) })),
} as unknown as SplitPortion);

describe('a split portion never discounts its tip', () => {
  it('keeps a tip-only portion at its tip, whatever discount is asked', () => {
    const result = applyPortionFinancials(portion([{ totalPrice: 2, isTip: true }]), 2, 1);
    expect(result.discountAmount).toBe(0);
    expect(result.amount).toBe(2);
    // The cashier's request is kept as asked; only its effective part follows.
    expect(result.requestedDiscountAmount).toBe(1);
  });

  it('discounts only the goods of a portion that holds goods and the tip', () => {
    const result = applyPortionFinancials(portion([{ totalPrice: 20 }, { totalPrice: 2, isTip: true }]), 22, 25);
    expect(result.discountAmount).toBe(20);
    expect(result.amount).toBe(2);
  });

  it('leaves a portion without the tip as before', () => {
    const result = applyPortionFinancials(portion([{ totalPrice: 20 }]), 20, 5);
    expect(result.discountAmount).toBe(5);
    expect(result.amount).toBe(15);
  });
});
