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
  'modeLabel', 'manual', 'suggest', 'auto', 'modeHelp.manual', 'modeHelp.suggest', 'modeHelp.auto',
  'modeHelp.eligibleDrivers', 'lastRefresh', 'drivers', 'since', 'lastSignal', 'lastSignalHours', 'lastSignalDays', 'noSignal',
  'correct', 'pair', 'correctAtStore', 'correctAway', 'noDrivers', 'phones', 'phoneLine', 'revoke', 'confirmRevoke',
  'confirmRevokeUnnamed', 'unlabeledPhone', 'noPhones', 'pickDriver', 'everyonePaired', 'expires', 'newCode', 'expired',
  'download', 'hideDownload', 'downloadLabel', 'downloadHelp', 'qrLabel', 'offline', 'offlineNoTime', 'mainTillOnly', 'driverNotFound', 'generalError', 'retry',
  'states.atStore', 'states.away', 'states.onDuty', 'states.uncertain', 'states.onBreak', 'states.offDuty', 'states.noPhone',
  'steps.open', 'steps.scan', 'steps.pin',
].sort();

const dispatchKeys = [
  'markFailed', 'unready', 'readySince', 'noDriver', 'driversBusy', 'declined', 'unknownDriver', 'offers',
  'driverWaiting_one', 'driverWaiting_other', 'atStore', 'readyTime', 'late_one', 'late_other',
  'nearby', 'give', 'giveBoth', 'offerWaiting', 'accepted', 'overdue', 'pickupRefused',
  'refusal.ORDER_NOT_FOUND', 'refusal.ALREADY_ASSIGNED', 'refusal.SHIFT_CLOSED', 'refusal.PLATFORM_FLEET', 'refusal.other',
].sort();

describe('Driver phones locale parity', () => {
  it.each(Object.entries({ el, en, de, fr, it: itLocale, sq }))('%s contains the complete feature copy', (_language, locale) => {
    const entries = leaves(locale.deliveryDispatch);
    expect(entries.map(([key]) => key).sort()).toEqual(expected);
    for (const [key, text] of entries) {
      expect(typeof text === 'string' && text.trim().length > 0, key).toBe(true);
    }
    const dispatch = leaves(locale.driverDispatch);
    expect(dispatch.map(([key]) => key).sort()).toEqual(dispatchKeys);
    for (const [key, text] of dispatch) {
      expect(typeof text === 'string' && text.trim().length > 0, key).toBe(true);
    }
  });
});
