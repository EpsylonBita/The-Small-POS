import { readFileSync } from 'node:fs';
import path from 'node:path';
import { describe, expect, it } from 'vitest';
import {
  canChangeOrderDriver,
  currentOrderDriver,
  driverChangeErrorCode,
  driverChangeErrorKey,
  isPlatformRiderOrder,
} from '../driverChange';
import en from '../../../locales/en.json';

// Founder request (Tomikro 26/10/2026): the cashier picked the wrong driver
// for a delivery that is now in the delivered list. "Change driver" is
// offered for a delivery order in any non-cancelled status.
describe('change driver eligibility', () => {
  it('is offered for a delivered or completed delivery order', () => {
    for (const status of ['pending', 'ready', 'out_for_delivery', 'delivered', 'completed']) {
      expect(canChangeOrderDriver({ status, orderType: 'delivery' })).toBe(true);
      expect(canChangeOrderDriver({ status, order_type: 'delivery' })).toBe(true);
    }
  });

  it('is never offered for a cancelled or refunded order', () => {
    for (const status of ['cancelled', 'canceled', 'refunded', ' Cancelled ']) {
      expect(canChangeOrderDriver({ status, orderType: 'delivery' })).toBe(false);
    }
  });

  it('is never offered for pickup, dine-in or no order', () => {
    expect(canChangeOrderDriver({ status: 'delivered', orderType: 'pickup' })).toBe(false);
    expect(canChangeOrderDriver({ status: 'completed', orderType: 'dine-in' })).toBe(false);
    expect(canChangeOrderDriver(null)).toBe(false);
  });

  it('reads the current driver from either field spelling', () => {
    expect(currentOrderDriver({ driverId: 'd-1', driverName: 'Nikos' })).toEqual({ id: 'd-1', name: 'Nikos' });
    expect(currentOrderDriver({ driver_id: 'd-2', driver_name: ' ' })).toEqual({ id: 'd-2', name: null });
    expect(currentOrderDriver({ status: 'delivered' })).toBeNull();
  });
});

// Founder, 06/12/2026: an order the platform's own rider carries never goes
// to a store driver. Same rule as Android's DashboardScreen.
describe('platform rider orders', () => {
  const rider = { food_delivery: { platform: 'efood', delivery_provider: 'platform_delivery' } };

  it('recognises a platform-rider order from either field, parsed or as JSON text', () => {
    expect(isPlatformRiderOrder({ ghost_metadata: rider })).toBe(true);
    expect(isPlatformRiderOrder({ ghostMetadata: rider })).toBe(true);
    expect(isPlatformRiderOrder({ ghost_metadata: JSON.stringify(rider) })).toBe(true);
    expect(
      isPlatformRiderOrder({ ghost_metadata: { food_delivery: { delivery_provider: ' Platform_Delivery ' } } }),
    ).toBe(true);
  });

  it('leaves the store driver orders, unreadable metadata and no order alone', () => {
    expect(
      isPlatformRiderOrder({ ghost_metadata: { food_delivery: { delivery_provider: 'vendor_delivery' } } }),
    ).toBe(false);
    expect(isPlatformRiderOrder({ ghost_metadata: null })).toBe(false);
    expect(isPlatformRiderOrder({ ghost_metadata: '{not json' })).toBe(false);
    expect(isPlatformRiderOrder({ ghost_metadata: { food_delivery: 'unreadable' } })).toBe(false);
    expect(isPlatformRiderOrder({})).toBe(false);
    expect(isPlatformRiderOrder(null)).toBe(false);
  });

  it('keeps them out of the dashboard «Driver» assignment and explains why', () => {
    const dashboard = readFileSync(path.resolve('src/renderer/components/OrderDashboard.tsx'), 'utf8');
    const assign = dashboard.slice(dashboard.indexOf('if (action === "assign")'));
    const body = assign.slice(0, assign.indexOf('setShowDriverModal(true)'));
    expect(body).toContain('!isPlatformRiderOrder(order)');
    expect(body).toContain('t("orderDashboard.driverChange.errors.platformFleet")');
    expect(body).toContain('setPendingDeliveryOrders(storeDriverOrders.map((o) => o.id))');
    expect(body).not.toContain('setPendingDeliveryOrders(deliveryOrders.');
  });
});

describe('change driver refusals', () => {
  it('maps every native refusal code to an English message', () => {
    const cases: Array<[string, string]> = [
      ['DRIVER_CHANGE_SHIFT_CLOSED: The driver\'s shift is closed', 'shiftClosed'],
      ['DRIVER_CHANGE_NEW_DRIVER_OFF_SHIFT: not checked in', 'newDriverOffShift'],
      ['DRIVER_CHANGE_CANCELLED: cancelled', 'cancelled'],
      ['DRIVER_CHANGE_ADJUSTED_ORDER: refund', 'adjustedOrder'],
      ['DRIVER_CHANGE_SAME_DRIVER: same', 'sameDriver'],
      ['DRIVER_CHANGE_SYNC_IN_PROGRESS: sending', 'syncInProgress'],
      ['DRIVER_CHANGE_CURRENCY_MISMATCH: currency', 'currencyMismatch'],
      ['DRIVER_CHANGE_MONEY_CHANGED: money', 'moneyChanged'],
      ['DRIVER_CHANGE_PLATFORM_FLEET: platform', 'platformFleet'],
      ['DRIVER_CHANGE_NOT_DELIVERY: pickup', 'notDelivery'],
      ['database is locked', 'failed'],
    ];
    const errors = (en as any).orderDashboard.driverChange.errors as Record<string, string>;
    for (const [raw, leaf] of cases) {
      const key = driverChangeErrorKey(new Error(raw));
      expect(key).toBe(`orderDashboard.driverChange.errors.${leaf}`);
      expect(typeof errors[leaf]).toBe('string');
    }
  });

  it('reads the code from a rejected invoke string or an IPC result', () => {
    expect(driverChangeErrorCode('DRIVER_CHANGE_SHIFT_CLOSED: closed')).toBe('DRIVER_CHANGE_SHIFT_CLOSED');
    expect(driverChangeErrorCode({ success: false, error: 'DRIVER_CHANGE_SAME_DRIVER: same' })).toBe(
      'DRIVER_CHANGE_SAME_DRIVER',
    );
    expect(driverChangeErrorCode(undefined)).toBeNull();
  });
});
