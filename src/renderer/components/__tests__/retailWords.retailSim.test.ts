import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';

/**
 * Retail simulation #116/#118 (founder, 02/12/2026: «λείπουν μεταφράσεις και στις 6 γλώσσες», «πρέπει να γράφει
 * ολοκλήρωση, όχι λήξη», «ενώ είναι σε ευρώ, λήξη γράφει σε δολάριο»): the product window and the retail dashboard
 * showed «All Products», «Low Stock», «in stock», «Customer», «Discount», «Retail Dashboard» … because their keys
 * existed only as English defaults in the code, and the pay button read «Λήξη» (el) / «Mbyll turnin» (sq) next
 * to a dollar sign.
 */
const renderer = join(__dirname, '..', '..');
const read = (...parts: string[]) => readFileSync(join(renderer, ...parts), 'utf8');
const LANGS = ['en', 'el', 'de', 'fr', 'it', 'sq'] as const;
const locales = Object.fromEntries(
  LANGS.map((lang) => [lang, JSON.parse(readFileSync(join(renderer, '..', 'locales', `${lang}.json`), 'utf8'))]),
) as Record<(typeof LANGS)[number], Record<string, unknown>>;

const lookup = (tree: Record<string, unknown>, key: string): unknown =>
  key.split('.').reduce<unknown>((node, part) => (node && typeof node === 'object' ? (node as Record<string, unknown>)[part] : undefined), tree);

const keysUsedIn = (source: string, namespaces: string[]) => {
  const keys = new Set<string>();
  const pattern = new RegExp(`\\bt\\(\\s*['"]((?:${namespaces.join('|')})\\.[A-Za-z0-9_.]+)['"]`, 'g');
  for (const match of source.matchAll(pattern)) keys.add(match[1]);
  return [...keys];
};

const SCREENS = [
  ['the product window', ['components', 'modals', 'ProductCatalogModal.tsx']],
  ['the shared retail tabs', ['components', 'OrderTabsBar.tsx']],
] as const;

describe('the retail screens speak every till language', () => {
  for (const [label, path] of SCREENS) {
    const keys = keysUsedIn(read(...path), ['productCatalog', 'dashboard']);

    it(`${label} uses keys`, () => {
      expect(keys.length).toBeGreaterThan(5);
    });

    it.each(LANGS)(`${label}: every key exists in %s`, (lang) => {
      const missing = keys.filter((key) => typeof lookup(locales[lang], key) !== 'string');
      expect(missing).toEqual([]);
    });
  }

  it.each(LANGS)('names the compact scan button in %s', (lang) => {
    expect(lookup(locales[lang], 'dashboard.scanProduct')).toMatch(/\S/);
  });

  it('the pay button completes the sale, in words and without a dollar sign', () => {
    expect(lookup(locales.el, 'productCatalog.checkout')).toBe('Ολοκλήρωση');
    expect(lookup(locales.sq, 'productCatalog.checkout')).not.toMatch(/turn/i);
    expect(read('components', 'modals', 'ProductCatalogModal.tsx')).not.toMatch(/\bDollarSign\b/);
  });

  it('an empty shelf says so instead of «Low Stock»', () => {
    const source = read('components', 'modals', 'ProductCatalogModal.tsx');
    expect(source).toMatch(/product\.quantity <= 0 \? \(/);
    expect(source).toMatch(/t\('productCatalog\.outOfStock'/);
  });

  it('offers the retail scanner without showing metrics from unimplemented stock commands', () => {
    const dashboard = read('components', 'dashboards', 'ProductDashboard.tsx');
    expect(dashboard).toContain('<OrderWorkspace category="product"');
    expect(read('components', 'OrderFlow.tsx')).toContain("t('dashboard.scanProduct')");
    expect(dashboard).not.toMatch(/inventory:get-stock-metrics|products:get-catalog-count|dashboard\.inventoryHealthy/);
  });
});
