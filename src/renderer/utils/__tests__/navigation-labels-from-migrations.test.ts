import i18next from 'i18next';
import { readdirSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { describe, expect, it } from 'vitest';
import { localeBundles } from '../../../locales/bundles';
import { resolveNavigationLabel } from '../i18nLabels';

/**
 * Salon simulation #92 (29/11/2026): the Android till showed «Loyalty» in «Σελίδες» because its locales had no
 * label for that module and fell back to the server's English module name. The till's own module list (#72)
 * missed modules the server sells; here every module id comes from the migrations that create them
 * (`vertical_modules`), never a hand list, and has a label in every language this till ships.
 */
const repo = resolve(__dirname, '../../../../..');
const migrations = join(repo, 'supabase', 'migrations');
const executable = (sql: string) => sql.replace(/\/\*[\s\S]*?\*\//g, '').replace(/--[^\r\n]*/g, '');

const moduleIds = (() => {
  const ids = new Set<string>();
  for (const file of readdirSync(migrations).filter(name => /^\d{14}_.*\.sql$/.test(name)).sort()) {
    const sql = executable(readFileSync(join(migrations, file), 'utf8'));
    for (const insert of sql.match(/INSERT\s+INTO\s+(?:public\.)?vertical_modules\b[\s\S]*?;/gi) ?? []) {
      const values = insert.split(/\bVALUES\b/i)[1] ?? '';
      for (const tuple of `,${values}`.matchAll(/(?:^,|\),)\s*\(\s*'([a-z_]+)'\s*,/g)) ids.add(tuple[1]);
      for (const select of insert.matchAll(/\bSELECT\s+'([a-z_]+)'\s*,/gi)) ids.add(select[1]);
    }
    for (const del of sql.match(/DELETE\s+FROM\s+(?:public\.)?vertical_modules\b[\s\S]*?;/gi) ?? []) {
      for (const gone of del.matchAll(/'([a-z_]+)'/g)) ids.delete(gone[1]);
    }
  }
  return [...ids].sort();
})();
const FALLBACK = '__server_name__';

describe('module labels for every module the server sells (#92)', () => {
  it('reads a real set of modules from the migrations', () => {
    expect(moduleIds).toEqual(expect.arrayContaining(['loyalty', 'gift_cards', 'service_catalog', 'appointments', 'delivery']));
  });

  for (const [language, bundle] of Object.entries(localeBundles)) {
    it(`labels every module in ${language}`, async () => {
      const i18n = i18next.createInstance();
      await i18n.init({ lng: language, resources: { [language]: { translation: bundle } }, interpolation: { escapeValue: false } });
      const t = i18n.t.bind(i18n) as unknown as Parameters<typeof resolveNavigationLabel>[0];
      const missing = moduleIds.filter(moduleId => resolveNavigationLabel(t, moduleId, FALLBACK) === FALLBACK);
      expect(missing).toEqual([]);
    });
  }
});
