import { describe, expect, it } from 'vitest';
import { saleOrderTypeOf } from '../saleOrderType';
import { deriveMenuEditChanges } from '../../services/MenuOrderEdit';

// «Υπηρεσίες» (founder 29/11/2026, «Ναι, να γίνει»): a sale of services is its own kind of sale, `service`.
// Same rule as POSSystemMobile/src/utils/saleOrderType.ts.
describe('the sale type a new order is written with', () => {
  it('writes a pickup with a service line as «Υπηρεσίες», with or without retail', () => {
    expect(saleOrderTypeOf('pickup', [{ service_id: 'svc-1' }])).toBe('service');
    expect(saleOrderTypeOf('pickup', [{ service_id: 'svc-1' }, { retail_product_id: 'prod-1' }])).toBe('service');
    expect(saleOrderTypeOf('pickup', [{ serviceId: 'svc-2' }])).toBe('service');
  });

  it('keeps restaurant and retail-only sales as they were', () => {
    expect(saleOrderTypeOf('pickup', [{ menu_item_id: 'menu-1' }])).toBe('pickup');
    expect(saleOrderTypeOf('pickup', [{ retail_product_id: 'prod-1' }])).toBe('pickup');
    expect(saleOrderTypeOf('dine-in', [{ service_id: 'svc-1' }])).toBe('dine-in');
    expect(saleOrderTypeOf('delivery', [{ service_id: 'svc-1' }])).toBe('delivery');
  });
});

describe('an edit keeps a stored «Υπηρεσίες» sale', () => {
  const stored = { order_type: 'service', total_amount: 30, items: [{ name: 'Cut', quantity: 1, price: 30 }] };
  it('edits it in a pickup cart without a type change', () => {
    const { orderUpdates } = deriveMenuEditChanges(stored, [{ name: 'Cut', quantity: 1, price: 30 }, { name: 'Wash', quantity: 1, price: 5 }], 'pickup');
    expect(orderUpdates.orderType).toBeUndefined();
  });

  it('still converts it when the cashier picks another type', () => {
    const { orderUpdates } = deriveMenuEditChanges(stored, stored.items, 'delivery');
    expect(orderUpdates.orderType).toBe('delivery');
  });
});
