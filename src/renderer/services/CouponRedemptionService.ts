import { getBridge } from '../../lib';
import { isModuleRequiredApiError, posApiPost } from '../utils/api-helpers';

const COUPON_REDEMPTION_QUEUE_KEY = 'pos_coupon_redemption_queue_v1';
const MAX_RETRY_ATTEMPTS = 10;
const BASE_RETRY_DELAY_MS = 5000;
const MAX_RETRY_DELAY_MS = 5 * 60 * 1000;
// THE-306 gating sweep item 3: MODULE_REQUIRED denials are an
// operator/billing state — park the item on a slow probe cadence without
// consuming retry attempts so re-acquiring the coupons module drains it.
const MODULE_REQUIRED_RETRY_DELAY_MS = 30 * 60 * 1000;

export interface CouponRedemptionPayload {
  couponId: string;
  orderId: string;
  discountAmount: number;
  couponCode?: string | null;
}

interface CouponRedemptionQueueItem extends CouponRedemptionPayload {
  attempts: number;
  createdAt: string;
  lastAttemptAt?: string;
  nextRetryAt: number;
}

interface CouponApplyResponse {
  success?: boolean;
  already_applied?: boolean;
}

class CouponRedemptionService {
  private draining = false;
  private localWrite = Promise.resolve(false);
  private readonly applying = new Set<string>();
  private static instance: CouponRedemptionService;

  static getInstance(): CouponRedemptionService {
    if (!CouponRedemptionService.instance) {
      CouponRedemptionService.instance = new CouponRedemptionService();
    }
    return CouponRedemptionService.instance;
  }

  private readQueue(): CouponRedemptionQueueItem[] | null {
    if (typeof window === 'undefined') {
      return [];
    }

    try {
      const raw = window.localStorage.getItem(COUPON_REDEMPTION_QUEUE_KEY);
      if (!raw) {
        return [];
      }
      const parsed = JSON.parse(raw);
      if (!Array.isArray(parsed)) {
        return null;
      }
      return parsed.filter((entry) => {
        if (!entry || typeof entry !== 'object') {
          return false;
        }
        return typeof entry.couponId === 'string' && typeof entry.orderId === 'string';
      }) as CouponRedemptionQueueItem[];
    } catch (error) {
      console.warn('[CouponRedemptionService] Failed to read queue:', error);
      return null;
    }
  }

  private writeQueue(items: CouponRedemptionQueueItem[]): boolean {
    if (typeof window === 'undefined') {
      return false;
    }

    try {
      window.localStorage.setItem(COUPON_REDEMPTION_QUEUE_KEY, JSON.stringify(items));
      return true;
    } catch (error) {
      console.warn('[CouponRedemptionService] Failed to write queue:', error);
      return false;
    }
  }

  private getBackoffDelayMs(attempts: number): number {
    const multiplier = Math.max(1, 2 ** Math.max(0, attempts - 1));
    return Math.min(BASE_RETRY_DELAY_MS * multiplier, MAX_RETRY_DELAY_MS);
  }

  private async readLocalQueue(): Promise<CouponRedemptionQueueItem[]> {
    const raw = await getBridge().settings.getLocal('local.' + COUPON_REDEMPTION_QUEUE_KEY);
    if (raw == null) return [];
    const rows = JSON.parse(String(raw));
    if (!Array.isArray(rows)) throw new Error('Unreadable coupon queue');
    return rows;
  }

  // A full browser store must not lose a discount. Serialize SQLite changes so
  // a delayed confirmation cannot overwrite a later sale.
  private changeLocalQueue(item: CouponRedemptionQueueItem, remove = false): Promise<boolean> {
    this.localWrite = this.localWrite.then(async () => {
      const queue = (await this.readLocalQueue()).filter(
        entry => entry.orderId !== item.orderId || entry.couponId !== item.couponId
      );
      if (!remove) queue.push(item);
      const result = await getBridge().settings.set({
        category: 'local', key: COUPON_REDEMPTION_QUEUE_KEY, value: JSON.stringify(queue),
      });
      return (result as { success?: boolean } | null)?.success === true;
    }).catch(() => false);
    return this.localWrite;
  }

  private upsertQueueItem(item: CouponRedemptionQueueItem): boolean {
    const queue = this.readQueue();
    if (!queue) return false;
    const existingIndex = queue.findIndex(
      (entry) => entry.orderId === item.orderId && entry.couponId === item.couponId
    );
    if (existingIndex >= 0) queue[existingIndex] = item;
    else queue.push(item);
    return this.writeQueue(queue);
  }

  private removeQueueItem(target: CouponRedemptionQueueItem): void {
    const queue = this.readQueue();
    if (queue) this.writeQueue(queue.filter(
      entry => entry.orderId !== target.orderId || entry.couponId !== target.couponId
    ));
  }

  private async applyCoupon(payload: CouponRedemptionPayload) {
    const key = JSON.stringify([payload.orderId, payload.couponId]);
    if (this.applying.has(key)) return null;
    this.applying.add(key);
    try {
      return await this.sendCoupon(payload);
    } finally {
      this.applying.delete(key);
    }
  }

  private async sendCoupon(
    payload: CouponRedemptionPayload
  ): Promise<{ applied: boolean; moduleDenied: boolean }> {
    try {
      // Queue v1 persisted local orders.id. Keep that durable key for queue
      // removal, but translate on every attempt (the parent may sync later).
      let orderId = payload.orderId;
      try {
        const result = await getBridge().orders.getById(payload.orderId);
        const order = ((result as any)?.data ?? result) as Record<string, unknown> | null;
        const knownId = order && [order.supabase_id, order.supabaseId,
          order.client_request_id, order.clientRequestId, order.client_order_id, order.clientOrderId]
          .find((value) => typeof value === 'string' && value.trim().length > 0);
        if (typeof knownId === 'string') orderId = knownId.trim();
      } catch {
        // A new redemption already carries a server-known reference. An older
        // missing local row may still resolve through its recorded reference.
      }
      const response = await posApiPost<CouponApplyResponse>('pos/coupons/apply', {
        coupon_id: payload.couponId,
        order_id: orderId,
        discount_amount: Math.max(0, Number(payload.discountAmount) || 0),
      });

      if (!response.success) {
        return { applied: false, moduleDenied: isModuleRequiredApiError(response.error) };
      }

      if (response.data && response.data.success === false) {
        return { applied: false, moduleDenied: false };
      }

      return { applied: true, moduleDenied: false };
    } catch (error) {
      console.warn('[CouponRedemptionService] Coupon apply request failed:', error);
      const message = error instanceof Error ? error.message : String(error);
      return { applied: false, moduleDenied: isModuleRequiredApiError(message) };
    }
  }

  async redeemOrQueue(payload: CouponRedemptionPayload): Promise<{ applied: boolean; queued: boolean }> {
    if (!payload.couponId || !payload.orderId || !(payload.discountAmount > 0)) {
      return { applied: false, queued: false };
    }

    // A restart during the first lookup must leave a retryable intent.
    const now = Date.now();
    const item = { ...payload, attempts: 0, createdAt: new Date(now).toISOString(), nextRetryAt: now };
    const local = !this.upsertQueueItem(item);
    let queued = !local || await this.changeLocalQueue(item);
    const result = await this.applyCoupon(payload);
    if (result?.applied) {
      if (local) await this.changeLocalQueue(item, true);
      else this.removeQueueItem(item);
      return { applied: true, queued: false };
    }
    if (result) {
      const retry = {
        ...item,
        nextRetryAt: Date.now() + (result.moduleDenied ? MODULE_REQUIRED_RETRY_DELAY_MS : BASE_RETRY_DELAY_MS),
      };
      queued = (local ? await this.changeLocalQueue(retry) : this.upsertQueueItem(retry)) || queued;
    }
    return { applied: false, queued };
  }

  async processQueue(): Promise<void> {
    if (this.draining) return;
    this.draining = true;
    try {
      await this.retryDueItems(this.readQueue() ?? [], false);
      await this.retryDueItems(await this.readLocalQueue(), true);
    } finally {
      this.draining = false;
    }
  }

  private async retryDueItems(queue: CouponRedemptionQueueItem[], local: boolean): Promise<void> {
    const now = Date.now();
    const save = (item: CouponRedemptionQueueItem) =>
      local ? this.changeLocalQueue(item) : this.upsertQueueItem(item);
    for (const item of queue) {
      if (item.nextRetryAt > now) continue;

      const result = await this.applyCoupon(item);
      if (!result) continue;
      const { applied, moduleDenied } = result;
      if (applied) {
        if (local) await this.changeLocalQueue(item, true);
        else this.removeQueueItem(item);
        continue;
      }

      if (moduleDenied) {
        // THE-306 gating sweep item 3: fail closed, queue retained — keep
        // the item WITHOUT consuming an attempt (re-acquiring the coupons
        // module must drain it) and probe on the slow module cadence.
        console.info('[CouponRedemptionService] Coupons module not acquired; parking apply', {
          orderId: item.orderId,
          couponId: item.couponId,
        });
        await save({
          ...item,
          lastAttemptAt: new Date(now).toISOString(),
          nextRetryAt: now + MODULE_REQUIRED_RETRY_DELAY_MS,
        });
        continue;
      }

      const nextAttempts = item.attempts + 1;
      if (nextAttempts >= MAX_RETRY_ATTEMPTS) {
        // The discount is already on the order; dropping the apply would leave the coupon's
        // usage_count and the redemption ledger permanently behind the money. Park it on the
        // slow cadence instead so a recovered backend still records the redemption.
        console.error('[CouponRedemptionService] Coupon apply exhausted fast retries; parking on the slow cadence', {
          orderId: item.orderId,
          couponId: item.couponId,
          attempts: nextAttempts,
        });
        await save({
          ...item,
          attempts: MAX_RETRY_ATTEMPTS,
          lastAttemptAt: new Date(now).toISOString(),
          nextRetryAt: now + MODULE_REQUIRED_RETRY_DELAY_MS,
        });
        continue;
      }

      const delayMs = this.getBackoffDelayMs(nextAttempts);
      await save({
        ...item,
        attempts: nextAttempts,
        lastAttemptAt: new Date(now).toISOString(),
        nextRetryAt: now + delayMs,
      });
    }
  }

  getQueueLength(): number {
    return this.readQueue()?.length ?? 0;
  }
}

export const couponRedemptionService = CouponRedemptionService.getInstance();
