import { describe, expect, it, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import { effectiveMenuPrice } from '../../../../../shared/pos/menu/effectiveMenuPrice';
import { normalizePosOrderItem } from '../../../shared/utils/pos-order-items';
import { menuService } from '../../services/MenuService';
import { priceMenuCartLine } from '../menu-cart-price';
import { reconcileHydratedUnitPrice, resolveCartLineUnitPrice } from '../edit-order-pricing';

const path = 'tests/fixtures/support-pickup-cart.json';
const fixture = JSON.parse(readFileSync(path, 'utf8'));

vi.mock('../../../shared/supabase', () => ({
  supabase: {},
  isSupabaseConfigured: () => false,
}));

const staffMenu = menuService as unknown as {
  normalizeMenuItem: (raw: any) => any;
  normalizeIngredient: (raw: any) => any;
};

function effective(row: any, overrideKey: string) {
  const override = fixture.menu.branch_overrides.find((entry: any) => entry[overrideKey] === row.id);
  if (!override) return row;
  const resolving = effectiveMenuPrice(row, override);
  return { ...row, ...resolving };
}

describe('Windows staff pickup cart', () => {
  it.each(fixture.cases)('prices $name like support', (scenario: any) => {
    const { request } = scenario;
    const item = staffMenu.normalizeMenuItem(effective(
      fixture.menu.subcategories.find((row: any) => row.id === request.menu_item_id),
      'subcategory_id',
    ));
    const customizations = (request.ingredients ?? []).map((pick: any) => ({
      ingredient: staffMenu.normalizeIngredient(effective(
        fixture.menu.ingredients.find((row: any) => row.id === pick.ingredient_id),
        'ingredient_id',
      )),
      quantity: pick.quantity,
      isLittle: pick.mode === 'little',
      isWithout: pick.mode === 'without',
    }));
    const { basePrice, itemQuantity, pricePerItem, totalPriceWithQuantity } =
      priceMenuCartLine(item, customizations, request.quantity, 'pickup');
    expect(Math.round(pricePerItem * 100)).toBe(scenario.unit_minor);
    expect(Math.round(totalPriceWithQuantity * 100)).toBe(scenario.total_minor);
    const line = normalizePosOrderItem({
      ...item,
      menuItemId: item.id,
      quantity: itemQuantity,
      basePrice,
      price: pricePerItem,
      unitPrice: pricePerItem,
      originalUnitPrice: pricePerItem,
      totalPrice: totalPriceWithQuantity,
      customizations,
      notes: request.notes,
    });
    expect(JSON.parse(JSON.stringify(line))).toEqual(scenario.staff_line);
    // The native suite checks that these retained price and modifier fields
    // survive the local write and sync projection.
    const edit = resolveCartLineUnitPrice(item, line.customizations, 'pickup');
    const hydrated = reconcileHydratedUnitPrice(line.unit_price, line.total_price, line.quantity);
    expect(edit.unitPrice - hydrated).toBeCloseTo(0);
    expect(Math.round(edit.unitPrice * line.quantity * 100)).toBe(scenario.total_minor);
  });

  it('keeps the cart zero for missing and zero pickup tiers', () => {
    for (const pickup_price of [0, null, undefined]) {
      const item = staffMenu.normalizeMenuItem({ id: 'zero', name: 'Zero', price: 5, pickup_price });
      expect(priceMenuCartLine(item, [], 1, 'pickup').pricePerItem).toBe(0);
    }
  });
});
