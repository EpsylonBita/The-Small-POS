import { readdirSync, readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import i18next from 'i18next';
import { describe, expect, it } from 'vitest';
import { localeBundles } from '../../../locales/bundles';
import { loyaltyTierLabel, translateRoleName } from '../role-labels';

/**
 * Salon simulation #82 (29/11/2026): staff saw English on the Windows till: the salon's roles («Hair Stylist»,
 * «Hair Colorist») in the Z and the staff lists, and the tier «bronze» in the points redemption window. The roles
 * and tiers come from the database, so they are read here from their source, the migrations, never a hand list:
 * every salon catalogue role and every loyalty tier has its own label in every language the till ships.
 */
const migrations = resolve(__dirname, '../../../../../supabase/migrations');
const sqlFiles = readdirSync(migrations).filter(name => /^\d{14}_.*\.sql$/.test(name)).sort();
const read = (name: string) => readFileSync(resolve(migrations, name), 'utf8');

const salonRoles = [...new Set(sqlFiles.flatMap(name =>
  [...read(name).matchAll(/\(\s*'([a-z_]+)',\s*'([^']+)',\s*'[^']*',\s*\d+,\s*'#[0-9A-Fa-f]{6}',\s*(?:true|false),\s*(?:true|false),\s*'salon'/g)]
    .map(match => ({ name: match[1], display: match[2] }))))].filter((role, index, all) =>
  all.findIndex(other => other.name === role.name) === index);

const tierSource = [...sqlFiles].reverse().map(read).find(sql => /tier_\w+_threshold/.test(sql)) ?? '';
const tiers = [...new Set([...tierSource.matchAll(/tier_([a-z]+)_threshold/g)].map(match => match[1]))];

const translatorFor = async (language: string) => {
  const i18n = i18next.createInstance();
  await i18n.init({ lng: language, resources: { [language]: { translation: (localeBundles as Record<string, object>)[language] } },
    interpolation: { escapeValue: false } });
  return i18n.t.bind(i18n) as unknown as (key: string, fallback?: string) => string;
};

describe('salon roles and loyalty tiers in every language', () => {
  it('reads a real set from the source', () => {
    expect(salonRoles.map(role => role.name)).toEqual(expect.arrayContaining(['hair_stylist', 'colorist', 'nail_technician']));
    expect(tiers).toEqual(expect.arrayContaining(['bronze', 'silver', 'gold', 'platinum']));
  });

  for (const language of Object.keys(localeBundles)) {
    it(`names every salon role and tier in ${language}`, async () => {
      const t = await translatorFor(language);
      const untranslatedRoles = salonRoles.filter(role => {
        const label = translateRoleName(t, role.name, role.display);
        return language !== 'en' ? label === role.display || label === role.name : label === role.name;
      });
      expect(untranslatedRoles.map(role => role.name)).toEqual([]);
      const untranslatedTiers = tiers.filter(tier => {
        const label = loyaltyTierLabel(t, tier);
        return !label || label === tier;
      });
      expect(untranslatedTiers).toEqual([]);
    });
  }
});
