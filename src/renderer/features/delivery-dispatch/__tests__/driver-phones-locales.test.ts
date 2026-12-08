import { describe, expect, it } from 'vitest';
import de from '../../../../locales/de.json';
import el from '../../../../locales/el.json';
import en from '../../../../locales/en.json';
import fr from '../../../../locales/fr.json';
import itLocale from '../../../../locales/it.json';
import sq from '../../../../locales/sq.json';

function leaves(object: Record<string, unknown>, prefix = ''): Array<[string, unknown]> {
  return Object.entries(object).flatMap(([key, value]) => {
    const path = `${prefix}${key}`;
    return typeof value === 'object' && value !== null
      ? leaves(value as Record<string, unknown>, `${path}.`)
      : [[path, value]];
  });
}

const expected = [
  'title', 'settingsEntryDescription', 'functionOn', 'functionOff', 'confirmOff', 'turnOff', 'cancel', 'cardTerminalYes', 'cardTerminalNo',
  'modeLabel', 'manual', 'suggest', 'auto', 'modeHelp', 'lastRefresh', 'drivers', 'since', 'lastSignal', 'noSignal',
  'correct', 'pair', 'correctAtStore', 'correctAway', 'noDrivers', 'phones', 'phoneLine', 'revoke', 'confirmRevoke',
  'confirmRevokeUnnamed', 'unlabeledPhone', 'noPhones', 'pickDriver', 'everyonePaired', 'expires', 'newCode', 'expired',
  'qrLabel', 'offline', 'offlineNoTime', 'mainTillOnly', 'driverNotFound', 'generalError', 'retry',
  'states.atStore', 'states.away', 'states.onDuty', 'states.uncertain', 'states.onBreak', 'states.offDuty', 'states.noPhone',
  'steps.open', 'steps.scan', 'steps.pin',
].sort();

describe('Driver phones locale parity', () => {
  it.each(Object.entries({ el, en, de, fr, it: itLocale, sq }))('%s contains the complete feature copy', (_language, locale) => {
    const entries = leaves(locale.deliveryDispatch);
    expect(entries.map(([key]) => key).sort()).toEqual(expected);
    for (const [key, text] of entries) {
      expect(typeof text === 'string' && text.trim().length > 0, key).toBe(true);
    }
  });
});
