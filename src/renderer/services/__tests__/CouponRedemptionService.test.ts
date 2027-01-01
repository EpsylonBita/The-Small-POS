import { beforeEach, describe, expect, it, vi } from 'vitest';
import { couponRedemptionService } from '../CouponRedemptionService';
const { post, getById, settings } = vi.hoisted(() => ({
  post: vi.fn(), getById: vi.fn(), settings: { getLocal: vi.fn(), set: vi.fn() },
}));
vi.mock('../../utils/api-helpers', () => ({ posApiPost: post, isModuleRequiredApiError: (error: unknown) => error === 'MODULE_REQUIRED' }));
vi.mock('../../../lib', () => ({ getBridge: () => ({ orders: { getById }, settings }) }));
const KEY = 'pos_coupon_redemption_queue_v1';
const payload = { couponId: 'coupon-1', orderId: 'client-request-1', discountAmount: 5 };

describe('coupon server order reference', () => {
  beforeEach(() => {
    window.localStorage.clear();
    settings.getLocal.mockReset().mockResolvedValue(null);
    settings.set.mockReset().mockRejectedValue(new Error('unavailable'));
    post.mockReset().mockResolvedValue({ success: true, data: { success: true } });
    getById.mockReset().mockResolvedValue(null);
  });

  it('persists before lookup and removes only the confirmed redemption', async () => {
    const applying = couponRedemptionService.redeemOrQueue(payload);
    const saved = JSON.parse(localStorage.getItem(KEY) || '[]');
    await applying;
    expect(saved).toEqual([expect.objectContaining(payload)]);
    expect(couponRedemptionService.getQueueLength()).toBe(0);
  });

  it('never promises a retry when neither store accepted the intent', async () => {
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => { throw new Error('quota'); });
    post.mockResolvedValue({ success: false });
    expect(await couponRedemptionService.redeemOrQueue(payload)).toEqual({ applied: false, queued: false });
  });

  it('recovers a coupon after restart with browser storage full', async () => {
    let saved: string | null = null;
    settings.getLocal.mockImplementation(async () => saved);
    settings.set.mockImplementation(async ({ value }) => { saved = value; return { success: true }; });
    vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => { throw new Error('quota'); });
    post.mockResolvedValueOnce({ success: false });
    expect(await couponRedemptionService.redeemOrQueue(payload)).toEqual({ applied: false, queued: true });
    expect(saved).toContain(payload.couponId);
    vi.resetModules();
    const { couponRedemptionService: restarted } = await import('../CouponRedemptionService');
    vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 6000);
    await restarted.processQueue();
    await restarted.processQueue();
    expect(post).toHaveBeenCalledTimes(2);
    expect(post).toHaveBeenLastCalledWith('pos/coupons/apply', {
      coupon_id: payload.couponId, order_id: payload.orderId, discount_amount: 5,
    });
    expect(JSON.parse(saved!)).toEqual([]);
  });

  it('does not apply a zero discount', async () => {
    await couponRedemptionService.redeemOrQueue({ ...payload, discountAmount: 0 });
    expect(post).not.toHaveBeenCalled();
    expect(couponRedemptionService.getQueueLength()).toBe(0);
  });

  it('does not resend an already confirmed second item during overlapping syncs', async () => {
    localStorage.setItem(KEY, JSON.stringify([payload, { ...payload, orderId: 'second' }].map(item =>
      ({ ...item, attempts: 0, nextRetryAt: 0 }))));
    let finish!: () => void;
    post.mockImplementationOnce(() => new Promise(resolve => { finish = () => resolve({ success: true }); }));
    const first = couponRedemptionService.processQueue();
    await Promise.resolve();
    await couponRedemptionService.processQueue();
    finish();
    await first;
    expect(post).toHaveBeenCalledTimes(2);
  });

  it('keeps a new redemption while an earlier apply is in flight', async () => {
    localStorage.setItem(KEY, JSON.stringify([{ ...payload, attempts: 0, nextRetryAt: 0 }]));
    post.mockImplementationOnce(async () => {
      post.mockResolvedValueOnce({ success: false });
      await couponRedemptionService.redeemOrQueue({ ...payload, orderId: 'new-sale' });
      return { success: true };
    });
    await couponRedemptionService.processQueue();
    expect(JSON.parse(localStorage.getItem(KEY)!)).toEqual([expect.objectContaining({ orderId: 'new-sale' })]);
  });

  it('sends the new checkout client request id when there is no local row under it', async () => {
    expect(await couponRedemptionService.redeemOrQueue(payload)).toEqual({ applied: true, queued: false });
    expect(post).toHaveBeenCalledWith('pos/coupons/apply', { coupon_id: 'coupon-1', order_id: 'client-request-1', discount_amount: 5 });
  });

  it.each([{ client_request_id: 'client-request-1' }, { data: { supabase_id: 'server-order-1' } }])('translates an old parked local id at send time (%o)', async (row) => {
    window.localStorage.setItem(KEY, JSON.stringify([{ ...payload, orderId: 'local-order-1', attempts: 10, createdAt: '2026-10-21T00:00:00Z', nextRetryAt: 0 }]));
    getById.mockResolvedValue(row);
    await couponRedemptionService.processQueue();
    expect(getById).toHaveBeenCalledWith('local-order-1');
    expect(post).toHaveBeenCalledWith('pos/coupons/apply', expect.objectContaining({ order_id: 'data' in row ? 'server-order-1' : 'client-request-1' }));
    expect(couponRedemptionService.getQueueLength()).toBe(0);
  });

  it('retains the local queue identity after failure and translates again when the parent syncs', async () => {
    getById.mockResolvedValue({ clientRequestId: 'client-request-1' });
    post.mockResolvedValue({ success: false, error: 'MODULE_REQUIRED' });
    await couponRedemptionService.redeemOrQueue({ ...payload, orderId: 'local-order-1' });
    const parked = JSON.parse(window.localStorage.getItem(KEY)!);
    expect(parked[0]).toMatchObject({ orderId: 'local-order-1', attempts: 0 });
    window.localStorage.setItem(KEY, JSON.stringify([{ ...parked[0], nextRetryAt: 0 }]));
    getById.mockResolvedValue({ supabase_id: 'server-order-1' });
    post.mockResolvedValue({ success: true, data: { success: true } });
    await couponRedemptionService.processQueue();
    expect(post).toHaveBeenLastCalledWith('pos/coupons/apply', expect.objectContaining({ order_id: 'server-order-1' }));
    expect(couponRedemptionService.getQueueLength()).toBe(0);
  });

  it('can still send a known reference when IPC is unavailable', async () => {
    getById.mockRejectedValue(new Error('IPC unavailable'));
    await couponRedemptionService.redeemOrQueue(payload);
    expect(post).toHaveBeenCalledWith('pos/coupons/apply', expect.objectContaining({ order_id: payload.orderId }));
  });
});
