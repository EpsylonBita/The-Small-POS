/**
 * A shop's sale that ends at the counter once it is paid in full (retail simulation #114, 02/12/2026).
 *
 * The salon rule (OrderFlow.completePaidServiceSale, salon #78, 29/11) completes a paid walk-in sale of
 * services the way «Παραδόθηκε» ends a pickup, and it ran only for salon sales. A shop's sale has no service
 * line, and the product window sets `menu_item_id` on every product line (the product's own id, for the
 * synced-item gate), so a paid retail sale stayed in «Ενεργές» as `pending` with a running timer, on both tills,
 * until someone pressed «Παραδόθηκε».
 *
 * The rule, the same as the Android `isRetailCounterSale` (POSSystemMobile/src/services/orders/
 * paidWalkInServiceSale.ts); a sale with a service line keeps the salon rule:
 * - a pickup or a takeaway (never a delivery, a table or a service sale);
 * - every line a retail product (`retail_product_id` / `retail_variant_id`, whatever `menu_item_id` holds) or the
 *   returnable-container deposit of such a product, and at least one product line;
 * - no line for the kitchen (a menu line), no manual line, no line from an appointment.
 * The caller adds the payment side: paid in full at creation, not a split first portion, not a ghost order, not a
 * room charge. The status change itself refuses an order that is not paid.
 *
 * Known difference: Android also completes a shop sale after a split paid in full (its Payment screen path);
 * the desktop completes only a sale paid in full at creation.
 */
export interface CounterSaleLine {
  service_id?: unknown
  serviceId?: unknown
  retail_product_id?: unknown
  retailProductId?: unknown
  retail_variant_id?: unknown
  retailVariantId?: unknown
  appointment_id?: unknown
  appointmentId?: unknown
  is_manual?: unknown
  isManual?: unknown
  line_role?: unknown
}

const filled = (value: unknown): boolean => typeof value === 'string' && value.trim() !== ''

const COUNTER_ORDER_TYPES = new Set(['pickup', 'takeaway'])

const isServiceLine = (line: CounterSaleLine): boolean => filled(line.service_id) || filled(line.serviceId)

export const isRetailLine = (line: CounterSaleLine): boolean =>
  !isServiceLine(line)
  && (filled(line.retail_product_id) || filled(line.retailProductId) || filled(line.retail_variant_id) || filled(line.retailVariantId))

export const isDepositLine = (line: CounterSaleLine): boolean => line.line_role === 'deposit'

export function endsAtTheCounterWhenPaid(
  orderType: unknown,
  lines: ReadonlyArray<CounterSaleLine> | null | undefined,
): boolean {
  if (typeof orderType !== 'string' || !COUNTER_ORDER_TYPES.has(orderType)) return false
  if (!lines || lines.length === 0) return false
  if (lines.some(isServiceLine) || !lines.some(isRetailLine)) return false
  return lines.every(line => {
    if (filled(line.appointment_id) || filled(line.appointmentId)) return false
    if (isDepositLine(line)) return true
    if (line.is_manual === true || line.isManual === true) return false
    return isRetailLine(line)
  })
}
