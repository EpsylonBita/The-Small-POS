/**
 * Hotel simulation #49 (28/11/2026): a phone table order charged to a guest's room is paid when
 * it is placed. The Main read «paid» as «free»: table 3 showed available while its session was
 * open and its order still pending, so neither the table nor the order was visible anywhere.
 */
import { describe, expect, it } from 'vitest';
import { resolveTableDisplayStatus } from '../tableOrderFlow';

const settled = (orderStatus: string | null) => ({
  id: 't3',
  status: 'occupied',
  tableSessionId: '51cd90c2-9cb1-4057-ad9e-73b8cfa04ee5',
  currentOrderId: 'a8ff4572-6517-4cf4-b0eb-966ae81e9f6e',
  unpaidBalance: 0,
  balance: { order_total: 8.5, paid_total: 8.5, outstanding_balance: 0, payment_status: 'paid', order_status: orderStatus },
});

describe('resolveTableDisplayStatus with a room-charged table', () => {
  it('keeps the table occupied while its paid order is still to be served', () => {
    for (const status of ['pending', 'confirmed', 'preparing', 'ready']) {
      expect(resolveTableDisplayStatus(settled(status))).toBe('occupied');
    }
  });

  it('frees a settled table once its order is final, as before', () => {
    expect(resolveTableDisplayStatus(settled('completed'))).toBe('available');
    expect(resolveTableDisplayStatus(settled(null))).toBe('available');
  });
});
