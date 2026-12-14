import { beforeEach, describe, expect, it, vi } from 'vitest';
import { menuService } from '../MenuService';

const mocks = vi.hoisted(() => ({ invoke: vi.fn(), i18n: { language: 'el-GR' } }));
vi.mock('i18next', () => ({ default: mocks.i18n }));
vi.mock('../../../lib', () => ({ isBrowser: () => false, getBridge: () => ({ invoke: mocks.invoke }) }));
vi.mock('../../../shared/supabase', () => ({ isSupabaseConfigured: () => false, supabase: {} }));
vi.mock('../../utils/api-helpers', () => ({ posApiGet: vi.fn() }));
vi.mock('../../utils/session-utils', () => ({ isOwnEvent: () => false, addSessionId: (value: unknown) => value }));

const row = { id: 'salad', category_id: 'food', name: 'Salad', description: 'Seasonal salad', price: 10 };
const uuid = 'cab4b000-1f67-4988-b027-3012ecb06921';

beforeEach(() => {
  menuService.clearCache();
  mocks.invoke.mockReset();
  mocks.i18n.language = 'el-GR';
});

describe('embedded menu ingredients for hold previews', () => {
  it('reads only actual names, including joined and localized entries, without another request', async () => {
    mocks.invoke.mockResolvedValue([{ ...row, ingredients: [
      ' Olives ', { name: ' Feta ' }, { ingredient_name: ' Cucumber ' },
      { ingredient: { name_el: ' Ντομάτα ', name_en: ' Tomato ' } },
      { ingredients: { name: { el: 'Κρεμμύδι', en: 'Onion' } } },
      uuid, { name: uuid }, { ingredient_id: 'secret' }, { ingredient: { id: 'x' } },
      null, {}, 16, '123', 'ing-abc', ' ', { name: ['invalid'] },
    ] }]);
    const [item] = await menuService.getMenuItems();
    expect(item.ingredientDisplayNames).toEqual(['Olives', 'Feta', 'Cucumber', 'Ντομάτα', 'Κρεμμύδι']);
    mocks.i18n.language = 'en';
    expect(item.ingredientDisplayNames).toEqual(['Olives', 'Feta', 'Cucumber', 'Tomato', 'Onion']);
    expect(mocks.invoke).toHaveBeenCalledTimes(1);
  });

  it('keeps cart spread and order JSON identical to a product without a preview', async () => {
    mocks.invoke.mockResolvedValue([{ ...row, ingredients: ['Olives'] }, row]);
    const [withPreview, baseline] = await menuService.getMenuItems();
    expect(withPreview.ingredientDisplayNames).toEqual(['Olives']);
    expect(withPreview.ingredients).toBeUndefined();
    expect({ ...withPreview }).toStrictEqual({ ...baseline });
    expect(JSON.stringify(withPreview)).toBe(JSON.stringify(baseline));
  });

  it('allows the original description fallback for missing, invalid or ID-only recipes', async () => {
    mocks.invoke.mockResolvedValue([row, { ...row, ingredients: 'malformed' }, { ...row, ingredients: [uuid] }]);
    const items = await menuService.getMenuItems();
    expect(items).toHaveLength(3);
    for (const item of items) {
      expect(item.ingredientDisplayNames).toBeUndefined();
      expect(item.description).toBe(row.description);
    }
  });
});
