/**
 * Which orders the Orders screen of this register works on.
 *
 * The business type picks the dashboard layout (food / service / product) and
 * the food layout narrows the order list to food orders. That same narrowing
 * decides which pending platform orders the register is asked to accept, so
 * it lives here, in one place, for both the dashboard and the app-shell
 * incoming-order alert (IncomingOrderAlertManager): the alert must never ring for
 * an order the Orders screen would not offer to approve.
 */
import type { BusinessType } from '../../../shared/types/organization';
import type { Order } from '../../types/orders';

export type BusinessCategory = 'food' | 'service' | 'product';

/** Older terminal snapshots use the API's convenience_store alias. */
export function normalizeBusinessTypeAlias<T>(value: T): T | 'convenience' {
  return value === 'convenience_store' ? 'convenience' : value;
}

/**
 * Maps business types to their business categories.
 * This mapping determines which dashboard layout is used.
 */
export const BUSINESS_TYPE_TO_CATEGORY: Record<BusinessType, BusinessCategory> = {
  // Food businesses - order-focused, kitchen operations
  restaurant: 'food',
  fast_food: 'food',
  bar_cafe: 'food',
  food_truck: 'food',
  chain: 'food',
  franchise: 'food',
  cafe: 'food',
  bar: 'food',
  bakery: 'food',
  catering: 'food',
  ghost_kitchen: 'food',

  // Service businesses - appointment/booking-focused
  salon: 'service',
  spa: 'service',
  barbershop: 'service',
  beauty_salon: 'service',
  wellness: 'service',
  fitness: 'service',
  clinic: 'service',
  dental: 'service',
  medical_clinic: 'service',
  veterinary: 'service',
  physiotherapy: 'service',
  hotel: 'service',
  hotel_restaurant: 'service',

  // Product businesses - inventory/retail-focused
  retail: 'product',
  shop: 'product',
  boutique: 'product',
  convenience: 'product',
  grocery: 'product',
};

/**
 * Get the business category for a given business type
 */
export function getBusinessCategory(businessType: BusinessType | 'convenience_store' | null | undefined): BusinessCategory {
  if (!businessType) {
    return 'food'; // Default to food dashboard
  }
  return BUSINESS_TYPE_TO_CATEGORY[normalizeBusinessTypeAlias(businessType) as BusinessType] || 'food';
}

/**
 * The food dashboard's order scope: every order without retail product lines.
 * An order with no lines yet stays in scope.
 */
export function foodOrderFilter(order: Order): boolean {
  const items = Array.isArray(order.items) ? order.items : [];

  if (items.length === 0) {
    return true;
  }

  return !items.some((item) => {
    const candidate = item as any;
    return Boolean(
      candidate.product_id ||
      candidate.productId ||
      candidate.retail_product_id ||
      candidate.product_name ||
      candidate.productName
    );
  });
}

/**
 * The order filter the category's dashboard passes to OrderDashboard
 * (`undefined` = every order).
 *
 * Retail simulation #120 (founder, 02/12/2026): product sales start from the dashboard's (+) like delivery and
 * rooms, and the catalogue page left the rail, so every dashboard shows every order: a café's product sales were
 * kept off the food dashboard for a page that no longer exists. `foodOrderFilter` stays for callers that ask for
 * the kitchen's own view.
 */
export function getDashboardOrderFilter(
  _category: BusinessCategory,
): ((order: Order) => boolean) | undefined {
  return undefined;
}
