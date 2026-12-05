import i18next from 'i18next';
import { describe, expect, it } from 'vitest';

import en from '../../locales/en.json';
import el from '../../locales/el.json';
import de from '../../locales/de.json';
import fr from '../../locales/fr.json';
import it_ from '../../locales/it.json';
import sq from '../../locales/sq.json';
import { formatOperatorFacingError, formatZReportSyncBlockedMessage } from '../payment-integrity';

// Retail simulation 02/12/2026: a refused loyalty award held the Z and the
// cashier read «Αποτυχία: Cannot close day: pre-Z-report sync failed:
// PARITY_SYNC_PARTIAL». The native close answers that text as a bare string,
// which no formatter knew; it is now said in the store's language.

const LOCALES = { en, el, de, fr, it: it_, sq } as const;
type Lng = keyof typeof LOCALES;

const translatorFor = async (lng: Lng) => {
  const instance = i18next.createInstance();
  await instance.init({
    lng,
    fallbackLng: false,
    resources: { [lng]: { translation: LOCALES[lng] } },
    interpolation: { escapeValue: false },
  });
  return instance.t;
};

const NATIVE = 'Cannot close day: pre-Z-report sync failed: PARITY_SYNC_PARTIAL';

describe('the Z held by records that have not reached the server', () => {
  it.each(Object.keys(LOCALES) as Lng[])('is said in %s, never the native English', async (lng) => {
    const t = await translatorFor(lng);
    for (const answer of [NATIVE, new Error(NATIVE), { success: false, error: NATIVE }]) {
      const message = formatOperatorFacingError(answer, 'fallback', t);
      expect(message).toBe(LOCALES[lng].zReportSyncBlocked.refusal);
      expect(message).not.toContain('pre-Z-report');
      expect(message).not.toContain('PARITY_SYNC');
    }
    if (lng !== 'en') expect(LOCALES[lng].zReportSyncBlocked.refusal).not.toBe(en.zReportSyncBlocked.refusal);
  });

  it('names the buttons the cashier has, in each language', () => {
    for (const lng of Object.keys(LOCALES) as Lng[]) {
      const text = LOCALES[lng].zReportSyncBlocked.refusal;
      expect(text).toContain(LOCALES[lng].sync.syncNow);
      expect(text).toContain(LOCALES[lng].sync.health.label);
    }
  });

  it('leaves every other answer to its own formatter', async () => {
    const t = await translatorFor('en');
    expect(formatZReportSyncBlockedMessage('Cannot close day: the shift is open', t)).toBeNull();
    expect(formatZReportSyncBlockedMessage({ success: false, errorCode: 'Z_REPORT_OFFLINE' }, t)).toBeNull();
  });
});
