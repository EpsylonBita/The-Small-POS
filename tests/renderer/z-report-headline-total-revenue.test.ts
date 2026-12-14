import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

// Founder (06/09/2026, on the 05/09 close): «θέλω να δείχνει όλα τα κέρδη γιατί και αυτά
// πραγματικά έσοδα είναι … να λέει Χρήματα σε ταμείο και να εννοεί τα cash, ή 3 τιμές
// cash + card = all». The Z modal headline used the staff shifts' collected subset
// (428.54 / 56 orders) while the day was 629.49 / 72 — the 16 efood orders the
// platform settles were missing from the number the owner reads first.
//
// The headline and its split must come from ONE payment-level source — the Z
// builder's daySummary (cash + card + TWINT + platform online + platform COD + other
// tender) — never from the order-level sales.totalSales (gross − discounts),
// which diverges from the tiles as soon as an order is still uncollected or a
// payment was refunded (adversarial review, 06/09/2026).

const projectRoot = process.cwd();
const modalPath = path.join(projectRoot, 'src', 'renderer', 'components', 'modals', 'ZReportModal.tsx');
const typesPath = path.join(projectRoot, 'src', 'renderer', 'types', 'reports.ts');
const localesDir = path.join(projectRoot, 'src', 'locales');
const LOCALES = ['el', 'en', 'de', 'fr', 'it', 'sq'] as const;
const NEW_KEYS = [
  'platformOnlineSales',
  'platformCodSales',
  'cashInTill',
  'cardTotalLabel',
  'platformsTotal',
  'otherTender',
  'revenueSplitHint',
] as const;

const modalSource = () => readFileSync(modalPath, 'utf8');
const loadLocale = (lng: string) =>
  JSON.parse(readFileSync(path.join(localesDir, `${lng}.json`), 'utf8')) as Record<string, unknown>;
const get = (value: unknown, dotted: string): unknown =>
  dotted.split('.').reduce<unknown>((acc, key) => (acc && typeof acc === 'object' ? (acc as Record<string, unknown>)[key] : undefined), value);

test('Z modal headline is the money collected in the whole day (store + platform), never the staff-collected subset', () => {
  const source = modalSource();

  // One payment-level source for the headline and the tiles.
  assert.match(source, /const platformCollected = platformOnlineCollected \+ platformCodCollected;/);
  assert.match(source, /const otherTenderCollected = zReport\?\.paymentsBreakdown\?\.other\?\.total \?\? 0;/);
  assert.match(source, /const twintCollected = resolveZReportTwintTotal\(zReport\);/);
  assert.match(
    source,
    /const collectedTotal = zReport\?\.daySummary\?\.total\s*\?\? \(cashCollected \+ cardCollected \+ twintCollected \+ platformCollected \+ otherTenderCollected\);/,
  );
  // Founder 31/10: the headline in the one money ink (it was brown), said once -- the overview card that
  // repeated it beside the headline is gone.
  // Founder 01/11: the takings read green, like the check-out and expenses windows.
  // Founder 26/11: a zero amount reads grey on both tills, so the green goes through amountTone.
  assert.match(source, /z-review-amount[^>]* \$\{amountTone\(collectedTotal, moneyInTone\)\}`\}>\s*\{formatMoney\(collectedTotal\)\}/);
  const counts = source.slice(source.indexOf('data-z-report-earned-source'), source.indexOf('className="z-review-totals"'));
  assert.match(counts, /\[t\('modals\.zReport\.orders', \{ defaultValue: 'Orders' \}\), totalOrders\]/);
  assert.match(counts, /\[t\('modals\.zReport\.openShifts'\), activeShiftCount\]/);
  assert.match(counts, /\[t\('modals\.zReport\.closedShifts'\), closedShiftCount\]/);
  assert.doesNotMatch(source, /key: 'earned',/);
  // The old staff-subset override is gone for good, and the headline never
  // falls back to the order-level gross.
  assert.doesNotMatch(source, /storeEarnedSoFar/);
  assert.doesNotMatch(source, /hasStaffEarnedSoFar/);
  assert.doesNotMatch(source, /staffEarnedSoFar/);
  assert.doesNotMatch(source, /z-review-amount[^>]*>\s*\{formatMoney\(totalSales\)\}/);
  // No clamped residual pretending to be a tender: «other» is the real bucket.
  assert.doesNotMatch(source, /Math\.max\(\s*0,\s*totalSales - cashCollected/);
  assert.match(source, /const otherCollected = otherTenderCollected;/);
  // The Check tab's cash card follows the drawer only (31/10): no «net» that mixed card money in.
  assert.doesNotMatch(source, /netAfterExpenses/);
});

test('Z modal shows the three-way split under the headline: cash in the till + card + platforms (+ other tender)', () => {
  const source = modalSource();
  assert.match(source, /const revenueSplitTiles = \[/);
  assert.match(source, /key: 'cash', label: t\('modals\.zReport\.cashInTill'\), value: formatMoney\(cashCollected\)/);
  assert.match(source, /key: 'card', label: t\('modals\.zReport\.cardTotalLabel'\), value: formatMoney\(cardCollected\)/);
  assert.match(source, /key: 'platforms', label: t\('modals\.zReport\.platformsTotal'\), value: formatMoney\(platformCollected\)/);
  assert.match(source, /otherCollected >= 0\.005[\s\S]*?label: t\('modals\.zReport\.otherTender'\)/);
  assert.doesNotMatch(source, /t\('common\.other'/, 'common.other is not a defined key — it rendered English on a Greek till');
  assert.match(source, /data-z-report-revenue-split/);
  assert.match(source, /\{t\('modals\.zReport\.revenueSplitHint'\)\}/);
  // The Orders tab lists every order the day counts (store + platform), so its
  // badge counts that day list — pinned in z-report-day-orders-list.test.ts.
  assert.match(source, /icon: Receipt, badge: dayOrderDetailCount \}/);
});

test('Z report types expose the payment-level day summary the modal reads', () => {
  const types = readFileSync(typesPath, 'utf8');
  assert.match(types, /daySummary\?: \{[\s\S]*?platformOnlineTotal\?: number;[\s\S]*?platformCodTotal\?: number;[\s\S]*?total: number;/);
  assert.match(types, /paymentsBreakdown\?: Partial<[\s\S]*?'cash' \| 'card' \| 'twint' \| 'other' \| 'platform_online' \| 'platform_cod'/);
});

test('Z modal cash-flow row keys exist in all six locales (no raw keys on the till)', () => {
  // Live 05/09/2026: the cash-flow row printed "modals.zReport.platformOnlineSales" and
  // "modals.zReport.platformCodSales" verbatim — the strings lived only under
  // reports.zReport.summary.*, not where the modal reads them.
  for (const lng of LOCALES) {
    const locale = loadLocale(lng);
    for (const key of NEW_KEYS) {
      const value = get(locale, `modals.zReport.${key}`);
      assert.equal(typeof value, 'string', `${lng}.modals.zReport.${key} missing`);
      assert.ok((value as string).trim().length > 0, `${lng}.modals.zReport.${key} empty`);
      assert.doesNotMatch(value as string, /NEEDS TRANSLATION/, `${lng}.modals.zReport.${key} is a placeholder`);
    }
  }
  const el = loadLocale('el');
  const en = loadLocale('en');
  for (const key of ['cashInTill', 'cardTotalLabel', 'platformsTotal', 'otherTender', 'revenueSplitHint'] as const) {
    assert.notEqual(get(el, `modals.zReport.${key}`), get(en, `modals.zReport.${key}`), `el ${key} must be a real Greek translation`);
    assert.match(get(el, `modals.zReport.${key}`) as string, /[Ͱ-Ͽ]/, `el ${key} should be Greek`);
  }
});

// Founder 01/11 («βγάλε τα wrappers από τους αριθμούς … βάλε τα χρώματα στους αριθμούς που εκφράζουν την κατάσταση»):
// money in green, money out red, staff payouts yellow, plain tab counts, the app's cash and card glyphs.
test('Z money colours follow the check-out: in green, out red, payouts yellow; counts are plain numbers', () => {
  const source = modalSource();
  assert.match(source, /const moneyInTone = 'text-emerald-600 dark:text-emerald-300';/);
  assert.match(source, /const moneyOutTone = 'text-rose-600 dark:text-rose-300';/);
  // The drawer terms carry signed amounts (repair cash on its own line, simulation fixes 04/12); the money
  // flow rows add the «+» and pick the tone, grey for a zero amount (founder 26/11).
  assert.match(source, /key: 'cash', label: t\('modals\.zReport\.cashSales'\), amount: drawerReceipts - drawerRepairCash, tone: moneyInTone/);
  assert.match(source, /value: `\$\{row\.key !== 'start' && amount > 0 \? '\+' : ''\}\$\{formatMoney\(amount\)\}`,\s*tone: amountTone\(amount, row\.tone\)/);
  assert.match(source, /key: 'staff', label: t\('modals\.zReport\.staffPayments'\), value: drawer\.staffPayments, tone: payoutTone/);
  assert.match(source, /key: 'cash', label: t\('modals\.zReport\.cashInTill'\), value: formatMoney\(cashCollected\), amount: cashCollected, Glyph: CashHandIcon/);
  assert.match(source, /key: 'card', label: t\('modals\.zReport\.cardTotalLabel'\), value: formatMoney\(cardCollected\), amount: cardCollected, Glyph: CardsIcon/);
  assert.match(source, /<span data-z-tab-count className=/);
  assert.doesNotMatch(source, /rounded-full px-2 py-0\.5 text-\[11px\] font-bold \$\{activeTab === tab\.key/);
});

