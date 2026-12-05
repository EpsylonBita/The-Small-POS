/**
 * Retail simulation #113 (02/12/2026): a newly paired Windows till resolved its business type as "food" (the
 * settings feed only carries `group_business_type`), and OrderFlow opened the product catalogue only for the
 * exact type `retail`. A boutique's or a grocery's «+» opened the food menu, where a barcode found nothing.
 */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { BUSINESS_TYPE_TO_CATEGORY, getBusinessCategory } from '../dashboards/dashboardOrderScope';

describe('product businesses sell from the product catalogue', () => {
  it('every product business type maps to the product category', () => {
    const productTypes = Object.entries(BUSINESS_TYPE_TO_CATEGORY)
      .filter(([, category]) => category === 'product')
      .map(([type]) => type)
      .sort();
    expect(productTypes).toEqual(['boutique', 'convenience', 'grocery', 'retail', 'shop']);
    for (const type of productTypes) {
      expect(getBusinessCategory(type as never)).toBe('product');
    }
  });

  it('OrderFlow opens the catalogue for the product category, not only for `retail`', () => {
    const source = readFileSync(join(__dirname, '..', 'OrderFlow.tsx'), 'utf8');
    expect(source).not.toMatch(/businessType === 'retail'/);
    expect(source).toMatch(/isRetailVertical = forceRetailMode \|\| getBusinessCategory\(businessType\) === 'product'/);
  });
});
