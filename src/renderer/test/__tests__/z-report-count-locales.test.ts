import { readFileSync, readdirSync } from 'node:fs';
import { join } from 'node:path';
import i18next from 'i18next';
import { describe, expect, it } from 'vitest';

const locales = ['en', 'el', 'de', 'fr', 'it', 'sq'] as const;
const root = join(process.cwd(), 'src/locales');
type LocaleNode = { [key: string]: string | LocaleNode };

function countEntries(node: LocaleNode, prefix = ''): Array<[string, string]> {
  return Object.entries(node).flatMap(([key, value]): Array<[string, string]> => {
    const path = prefix + key;
    if (typeof value !== 'string') return countEntries(value, path + '.');
    return /\{\{\s*count(?:\s*[,}]|$)/.test(value) ? [[path, value]] : [];
  });
}

function readZReport(filename: string): LocaleNode {
  return JSON.parse(readFileSync(filename, 'utf8').replace(/^\uFEFF/, '')).modals?.zReport ?? {};
}

function allCountEntries(locale: string): Record<string, string> {
  const overlayRoot = join(root, 'overlays');
  const files = readdirSync(overlayRoot).filter((name) => name.startsWith(`${locale}.`));
  return Object.fromEntries([
    ...countEntries(readZReport(join(root, `${locale}.json`))),
    ...files.flatMap((name) => countEntries(readZReport(join(overlayRoot, name)))),
  ]);
}

describe('desktop Z report count wording', () => {
  it.each(locales)('contains corresponding translated forms in %s', async (locale) => {
    const translations = allCountEntries(locale);
    const keys = Object.keys(translations).sort();
    expect(keys).toEqual(Object.keys(allCountEntries('en')).sort());
    expect(keys.length).toBeGreaterThan(20);
    for (const key of keys) {
      expect(key).toMatch(/_(one|other)$/);
      expect(translations[key.replace(/_(one|other)$/, key.endsWith('_one') ? '_other' : '_one')]).toBeTruthy();
    }
    const i18n = i18next.createInstance();
    await i18n.init({
      lng: locale,
      resources: { [locale]: { translation: readZReport(join(root, `${locale}.json`)) } },
    });
    const singular = i18n.t('allStaffCheckoutSubtitle', { count: 1 });
    const plural = i18n.t('allStaffCheckoutSubtitle', { count: 2 });
    expect(singular).toContain('1');
    expect(plural).toContain('2');
    expect(singular.replace('1', '')).not.toBe(plural.replace('2', ''));
  });
});
