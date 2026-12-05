import i18next from 'i18next';
import { describe, expect, it } from 'vitest';
import { localeBundles } from '../../../locales/bundles';
import { POS_COMING_SOON_MODULES, POS_IMPLEMENTED_MODULES } from '../../../shared/constants/pos-modules';
import { resolveNavigationLabel } from '../i18nLabels';

/**
 * Salon simulation #72 (28/11/2026): with the salon's modules on, the Windows till's side menu showed
 * «Product Catalog» and «Gift Cards» in English among Greek labels. The label falls back to the module
 * name the server sends (English) when the locale has no navigation entry; ten modules had none in any
 * language. Staff never see English: every module the till can show has its own label in every locale.
 */
const navigable = [...POS_IMPLEMENTED_MODULES, ...POS_COMING_SOON_MODULES];
const FALLBACK = '__server_name__';

describe('side menu labels', () => {
  for (const [language, bundle] of Object.entries(localeBundles)) {
    it(`names every navigable module in ${language}`, async () => {
      const i18n = i18next.createInstance();
      await i18n.init({ lng: language, resources: { [language]: { translation: bundle } }, interpolation: { escapeValue: false } });
      const t = i18n.t.bind(i18n) as unknown as Parameters<typeof resolveNavigationLabel>[0];
      const missing = navigable.filter(moduleId => resolveNavigationLabel(t, moduleId, FALLBACK) === FALLBACK);
      expect(missing).toEqual([]);
      // The split screen's residual line (the tip of a salon sale ended up there) said «Adjustment» in every language.
      expect(i18n.exists('splitPayment.adjustment')).toBe(true);
      // #80: the split's tip row (its own words, never «Adjustment»).
      expect(i18n.exists('splitPayment.tip')).toBe(true);
      expect(i18n.exists('splitPayment.tipWithFirstPortion')).toBe(true);
    });
  }
});
