/**
 * «Υπηρεσίες» (founder 29/11/2026, «Ναι, να γίνει»): a sale of services at the till is its own kind of sale,
 * `service`, instead of «Παραλαβή». Same rule as the Android till (`saleOrderTypeOf` there): a pickup with at least
 * one service line on it. Retail added to it does not change it; a restaurant or retail-only pickup stays a pickup.
 * Inside the cart the sale keeps behaving as a pickup (price, VAT, payment); only the stored order says `service`.
 */
export const SERVICE_ORDER_TYPE = 'service' as const;

export function saleOrderTypeOf<T extends string | null>(orderType: T, lines: ReadonlyArray<any>): T | typeof SERVICE_ORDER_TYPE {
  return orderType === 'pickup' && lines.some(line => Boolean(line?.service_id || line?.serviceId))
    ? SERVICE_ORDER_TYPE
    : orderType;
}
