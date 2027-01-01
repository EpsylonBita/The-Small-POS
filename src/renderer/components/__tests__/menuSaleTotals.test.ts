import { readFileSync } from 'node:fs';
import ts from 'typescript';
import { expect, it } from 'vitest';

// Exercise the dashboard's actual create fields without mounting the entire workspace.
const source = readFileSync('src/renderer/components/OrderDashboard.tsx', 'utf8');
const discounts = source.slice(source.indexOf('const manualDiscountAmount = Number(orderData'), source.indexOf('const isGhostOrder =', source.indexOf('const manualDiscountAmount = Number(orderData')));
const fields = source.slice(source.indexOf('total_amount: total,', source.indexOf(discounts)), source.indexOf('is_ghost: isGhostOrder,', source.indexOf('total_amount: total,', source.indexOf(discounts))));
const total = source.match(/const total = subtotal - totalDiscountAmount .*?;/)![0];
const build = new Function('orderData', 'subtotal', 'deliveryFee', 'tipAmount', 'hasLoyaltyModule',
  ts.transpile(discounts + total + 'return {' + fields + '};', { target: ts.ScriptTarget.ES2022 }));

// Copied from computeOrderTotals in admin-dashboard/src/services/pos/pos-orders-api-service.ts
// for tax-inclusive goods without deposits or a service fee.
function serverTotal(body: Record<string, any>) {
  const manual = Math.min(body.subtotal, body.manual_discount_mode === 'percentage'
    ? body.subtotal * (Math.min(body.manual_discount_value, 100) / 100)
    : body.manual_discount_mode === 'fixed' ? body.manual_discount_value : body.discount_amount);
  const coupon = Math.min(body.coupon_discount_amount, body.subtotal - manual);
  return Math.round((body.subtotal - manual - coupon + body.delivery_fee + body.tip_amount) * 100);
}

it.each([
  ['points alone', 2, 0, 0, 0, 0, 0],
  ['offer alone', 0, 3, 0, 0, 0, 0],
  ['points and percent', 2, 0, 10, 0, 0, 0],
  ['points and coupon', 2, 0, 0, 1.99, 0, 0],
  ['everything with fee and tip', 2, 3, 10, 1.99, 2.5, 3],
  ['percent alone', 0, 0, 10, 0, 0, 0],
  ['coupon alone', 0, 0, 0, 1.99, 0, 0],
] as const)('recomputes a menu sale with %s', (_, points, offer, percent, coupon, fee, tip) => {
  const manual = (30 - offer) * percent / 100;
  const body = build({ discountPercentage: percent, discountAmount: manual, manualDiscountMode: 'percentage',
    manualDiscountValue: percent, total_discount_amount: manual + points + offer + coupon,
    loyalty_discount_amount: points, coupon_discount_amount: coupon }, 30, fee, tip, true);
  expect(serverTotal(body)).toBe(Math.round(body.total_amount * 100));
  expect(body.manual_discount_mode).toBe(points || offer ? 'fixed' : 'percentage');
  expect(body.manual_discount_value).toBe(points || offer ? points + offer + manual : percent);
});

it('recomputes a coupon-only retail order through both checkout hosts', () => {
  const data = { discountPercentage: 0, discountAmount: 0, total_discount_amount: 2,
    coupon_id: 'c', coupon_discount_amount: 2 };
  const flow = readFileSync('src/renderer/components/OrderFlow.tsx', 'utf8');
  const start = flow.indexOf('const discountPercentage = orderData.discountPercentage');
  const flowDiscounts = flow.slice(start, flow.indexOf(';', flow.indexOf('const includesRewards', start)) + 1);
  const flowFields = flow.slice(flow.indexOf('discount_percentage: discountPercentage,', start),
    flow.indexOf('tip_amount: tipAmount,', flow.indexOf('discount_percentage: discountPercentage,', start)));
  const buildFlow = new Function('orderData', 'hasLoyaltyModule', ts.transpile(
    flowDiscounts + 'return { subtotal: 10, delivery_fee: 0, tip_amount: 0, ' + flowFields + '};',
    { target: ts.ScriptTarget.ES2022 }));
  expect(serverTotal(buildFlow(data, false))).toBe(800);
  expect(serverTotal(build(data, 10, 0, 0, false))).toBe(800);
});
