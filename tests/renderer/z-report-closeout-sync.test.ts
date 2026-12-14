import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync } from 'node:fs';
import path from 'node:path';
import i18next from 'i18next';

import {
  MONEY_NOT_SYNCED_BLOCKER_REASON,
  formatSyncCloseoutError,
} from '../../src/lib/payment-integrity';

const projectRoot = process.cwd();
const zReportModalPath = path.join(
  projectRoot,
  'src',
  'renderer',
  'components',
  'modals',
  'ZReportModal.tsx',
);
const glassCssPath = path.join(
  projectRoot,
  'src',
  'renderer',
  'styles',
  'glassmorphism.css',
);
const syncPath = path.join(projectRoot, 'src-tauri', 'src', 'sync.rs');
const localesDir = path.join(projectRoot, 'src', 'locales');

const source = (filePath: string) => readFileSync(filePath, 'utf8');

function flattenKeys(value: unknown, prefix = '', out = new Set<string>()) {
  if (value && typeof value === 'object' && !Array.isArray(value)) {
    for (const [key, nested] of Object.entries(value)) {
      flattenKeys(nested, prefix ? `${prefix}.${key}` : key, out);
    }
    return out;
  }

  out.add(prefix);
  return out;
}

test('ZReportModal localizes sync closeout blockers from submit responses', () => {
  const modal = source(zReportModalPath);

  assert.match(modal, /formatOperatorFacingError\(\s*res,/);
  assert.match(modal, /function extractErrorMessage[\s\S]*formatOperatorFacingError/);
  assert.doesNotMatch(
    modal,
    /formatPaymentIntegrityError\(\s*res,\s*\n\s*res\?\.error/,
    'submit response failures must use the operator-facing formatter, not the payment-only formatter',
  );
});

test('force sync drains the parity queue so Z-report commit reaches admin', () => {
  const sync = source(syncPath);

  assert.match(sync, /async fn force_parity_sync_once/);
  assert.match(
    sync,
    /let legacy = run_sync_cycle_with_auth_guard\(db, sync_state, app, "force_sync"\)\.await;[\s\S]*let outcome = complete_native_background_sync_tick\(legacy, [\s\S]*force_parity_sync_once\(/,
    'force sync must drain parity only through the guarded native background-tick boundary',
  );
  assert.match(
    sync,
    /process_internal_parity_queue_once\(db, admin_url\.as_str\(\), api_key\.as_str\(\), \|\|/,
    'the force-sync parity path must reach the internal parity queue processor',
  );
  assert.match(
    sync,
    /sync_queue::process_queue_with_claim_gate\(&db\.conn, admin_url, api_key, acquire_claim_gate\)/,
    'every parity claim must remain behind the live terminal-binding gate',
  );
  assert.match(
    sync,
    /NativeSyncTickOutcome::Success\(legacy_synced\.saturating_add\(summary\.processed\)\)/,
    'the force-sync result must include both legacy and parity progress',
  );
});

test('sync closeout translations exist in every POS locale', () => {
  const requiredKeys = [
    'closeoutStages.pre_z_report_sync',
    'closeoutStages.z_report_submission',
    'closeoutStages.closeout_sync',
    'blockerReasons.pending',
    'blockerReasons.processing',
    'blockerReasons.in_progress',
    'blockerReasons.failed',
    'blockerReasons.conflict',
    'blockerReasons.deferred',
    'blockerReasons.queued_remote',
    'blockerReasons.parent_payment_not_synced',
    'blockerReasons.parent_payment_missing_canonical_remote_id',
    'blockerReasons.ambiguous_canonical_remote_payment',
    'blockerReasons.money_not_synced',
    'closeoutBlocked.single',
    'closeoutBlocked.multiple',
    'closeoutBlocked.moneyNotSynced',
  ];

  const localeFiles = readdirSync(localesDir)
    .filter(file => file.endsWith('.json'))
    .sort();

  for (const file of localeFiles) {
    const locale = JSON.parse(source(path.join(localesDir, file)));
    const syncKeys = flattenKeys(locale.sync);
    const missing = requiredKeys.filter(key => !syncKeys.has(key));

    assert.deepEqual(missing, [], `${file} is missing sync closeout translations`);
  }
});

test('ZReportModal renders the closeout workbench with localized labels', () => {
  const modal = source(zReportModalPath);
  const requiredMarkers = [
    'data-z-report-workbench',
    'data-z-report-command-header',
    // Round 320 close-day redesign: the first view is ONE "Close day assistant" decision panel (compact day
    // control + window/terminal detail line + a large ready/blocked/locked verdict + a single primary action),
    // then the secondary detail tabs. The detail-ledger markers below are reused inside the Money/Check tabs.
    'data-z-report-close-assistant',
    'data-z-report-decision-panel',
    'data-z-report-primary-action',
    'data-z-report-details',
    'data-z-report-money-reconciliation',
    'data-z-report-modern-summary',
    'data-z-report-modern-details',
    'scrollbar-hide',
    'handleSubmitReport',
    'handlePrintReport',
    'contentClassName={modalContentClassName}',
    'className={modalShellClassName}',
    // founder 11/11/2026: semantic modal text follows both themes without surface pairs.
    "modalContentClassName = 'z-report-glass-content overflow-hidden! liquid-glass-modal-text'",
    "modalShellClassName = 'z-report-glass-shell",
    'pos-glass-form-card',
    'pos-glass-field',
    'z-report-glass-content',
    'z-report-glass-shell',
  ];

  for (const marker of requiredMarkers) {
    assert.match(modal, new RegExp(marker));
  }

  assert.match(
    modal,
    /disabled=\{!canCommitZReport && !canResolveZReport\}/,
    'only commit readiness or a resolvable blocker enables the action',
  );
  assert.match(
    modal,
    /t\('modals\.zReport\.clarity\.from'/,
    'the day-details summary uses a plain From label for the business window',
  );
  assert.match(
    modal,
    /t\('modals\.zReport\.clarity\.until'/,
    'the day-details summary uses a plain Until label for the business window',
  );
  assert.doesNotMatch(
    modal,
    /glass-crisp-content z-report-glass-content/,
    'Z-report must not use the opaque glass-crisp content layer',
  );
  assert.doesNotMatch(
    modal,
    /t\('modals\.zReport\.periodSince'\)/,
    'header must not render the periodSince translation without date/time interpolation',
  );

  const glassCss = source(glassCssPath);
  assert.match(glassCss, /\.liquid-glass-modal-shell\.z-report-glass-shell/);
  assert.match(glassCss, /\.liquid-glass-modal-content\.z-report-glass-content/);
  const zReportGlassCss = glassCss.slice(
    glassCss.indexOf('.liquid-glass-modal-shell.z-report-glass-shell'),
    glassCss.indexOf('/* Ultra crisp text class', glassCss.indexOf('.liquid-glass-modal-shell.z-report-glass-shell')),
  );
  // Founder 31/10: the shared modal glass (frost, light rim, the 40px blur), one theme-aware token set;
  // the content layer adds no second frost.
  assert.match(zReportGlassCss, /background: var\(--modal-glass-sheen\), var\(--modal-glass\) !important;/);
  assert.match(zReportGlassCss, /backdrop-filter: var\(--modal-glass-filter\) !important;/);
  assert.match(zReportGlassCss, /border-color: var\(--modal-glass-border\);/);
  assert.match(zReportGlassCss, /\.liquid-glass-modal-content\.z-report-glass-content \{[\s\S]*?background: transparent !important;/);
  assert.doesNotMatch(zReportGlassCss, /rgba\(250, 204, 21/);
  assert.doesNotMatch(zReportGlassCss, /rgba\(2, 6, 23/);
  assert.doesNotMatch(zReportGlassCss, /#f8fafc/);

  const requiredZReportKeys = [
    'refresh',
    'closeoutChecklist',
    'moneyReconciliation',
    'reviewBeforeClose',
    'actionPanelTitle',
    'commitHelp',
    'secondaryActions',
    'reviewItems',
    'closeoutLoading',
    'readyToClose',
    'needsAttention',
    'adminSync',
    'syncChecking',
    'syncReady',
    'syncNeedsRetry',
    'paymentsCaptured',
    'paymentsReady',
    'paymentsNeedAction_one',
    'paymentsNeedAction_other',
    'cashDrawerReady',
    'cashDrawerNeedsReview',
    'cashDrawerCheckoutNeeded',
    'cashDrawerCheckoutAndVariance',
    'expensesReady',
    'expensesNeedReview_one',
    'expensesNeedReview_other',
    'staffReady',
    'staffNeedsMainTerminal',
    'allStaffCheckoutTitle',
    'allStaffCheckoutSubtitle_one',
    'allStaffCheckoutSubtitle_other',
    'commitZReport',
    'drawerVariance',
    'closeoutSummary',
    'operatingSignals',
    'cashFlow',
    'netCashPosition',
    'expectedCash',
    'staffLedger',
    'drawerLedger',
    'expenseLedger',
    'noStaffReports',
    'cancelled',
    'tabs.overview',
  ];

  const localeFiles = readdirSync(localesDir)
    .filter(file => file.endsWith('.json'))
    .sort();

  for (const file of localeFiles) {
    const locale = JSON.parse(source(path.join(localesDir, file)));
    const zReportKeys = flattenKeys(locale.modals?.zReport);
    const missing = requiredZReportKeys.filter(key => !zReportKeys.has(key));

    assert.deepEqual(missing, [], `${file} is missing Z-report workbench translations`);
  }
});

test('ZReportModal localizes the visible staff role badge through the shared role helper', () => {
  const modal = source(zReportModalPath);

  // The visible badge text routes through the shared role helper.
  assert.match(modal, /import \{ translateRoleName \} from ['"]\.\.\/\.\.\/utils\/role-labels['"];/);
  assert.match(modal, /translateRoleName\(t, staff\.role \|\| ''\)/);

  // The raw slug is still used for badge classes (logic stays on the unlocalized value).
  assert.match(modal, /getRoleBadgeClasses\(staff\.role\)/);

  // The raw, unlocalized role text (and its non-ASCII em-dash fallback) is gone.
  assert.doesNotMatch(modal, /\{staff\.role \|\| /);

  // The localized target exists and is translated in every POS locale.
  const localeFiles = readdirSync(localesDir)
    .filter(file => file.endsWith('.json'))
    .sort();
  for (const file of localeFiles) {
    const locale = JSON.parse(source(path.join(localesDir, file)));
    const roleNames = (locale.common?.roleNames ?? {}) as Record<string, string>;
    assert.equal(typeof roleNames.cashier, 'string', `${file} missing common.roleNames.cashier`);
    assert.ok(roleNames.cashier.length > 0, `${file} empty common.roleNames.cashier`);
  }
  const en = JSON.parse(source(path.join(localesDir, 'en.json')));
  const el = JSON.parse(source(path.join(localesDir, 'el.json')));
  assert.notEqual(
    el.common.roleNames.cashier,
    en.common.roleNames.cashier,
    'el cashier role label must be translated, not raw English',
  );
});

// Round 334 (live POS QA, Greek/dark close-day): the cash-drawer closeout blocker visibly mixed English into
// localized copy -- the action read "Checkout ταμία" and the explanation told the cashier to finish "checkout".
// Cashier-facing copy must be fully localized: no raw English "checkout" in any POS language (and never in
// Greek), while the blocker logic stays exactly the same -- the zero-variance unreconciled drawer keeps its
// amber/warning state and still opens the same cashier action read through the clarity key.
test('Round 334: cash-drawer closeout copy is fully localized (no English "checkout") and keeps the amber clarity action', () => {
  const modal = source(zReportModalPath);

  // Behaviour preserved: the action still routes through the localized clarity key, the zero-variance branch
  // still uses cashDrawerCheckoutNeeded, and the cash-drawer item stays amber/warning (never a red error).
  assert.match(
    modal,
    /t\('modals\.zReport\.clarity\.cashDrawerCheckoutAction'/,
    'the cash-drawer action must read through the localized clarity key',
  );
  assert.match(
    modal,
    /:\s*t\('modals\.zReport\.cashDrawerCheckoutNeeded'\)/,
    'the zero-variance unreconciled drawer must keep its calm checkout-needed explanation key',
  );
  assert.match(
    modal,
    /state:\s*cashDrawerNeedsAttention\s*\?\s*'warning'\s*:\s*'ready'/,
    'the cash-drawer blocker must stay amber/warning, not become a red error',
  );

  // The English fallback baked into the component no longer carries the raw "Checkout" word, so a missing key
  // could never reintroduce it in the rendered action.
  assert.doesNotMatch(
    modal,
    /cashDrawerCheckoutAction'[^)]*defaultValue:\s*'[^']*[Cc]heckout/,
    'the clarity action defaultValue must not fall back to English "Checkout"',
  );

  // Every POS locale's cash-drawer closeout strings (action + both explanations) must be free of the English
  // word "checkout" -- case-insensitive, so "Checkout"/"checkout" both fail.
  const closeoutCopy = (locale: Record<string, unknown>): string[] => {
    const z = ((locale.modals as Record<string, unknown>)?.zReport ?? {}) as Record<string, unknown>;
    const clarity = (z.clarity ?? {}) as Record<string, unknown>;
    return [
      z.cashDrawerCheckoutNeeded,
      z.cashDrawerCheckoutAndVariance,
      clarity.cashDrawerCheckoutAction,
    ].map(v => String(v ?? ''));
  };

  const localeFiles = readdirSync(localesDir)
    .filter(file => file.endsWith('.json'))
    .sort();
  for (const file of localeFiles) {
    const locale = JSON.parse(source(path.join(localesDir, file)));
    for (const value of closeoutCopy(locale)) {
      assert.ok(value.length > 0, `${file} has empty cash-drawer closeout copy`);
      assert.doesNotMatch(
        value,
        /checkout/i,
        `${file} cash-drawer closeout copy must not contain the English word "checkout": ${value}`,
      );
    }
  }

  // Greek specifically must be a real translation, not the English source, and must not leak the dotted key.
  const enZ = JSON.parse(source(path.join(localesDir, 'en.json')));
  const elZ = JSON.parse(source(path.join(localesDir, 'el.json')));
  const enCopy = closeoutCopy(enZ);
  const elCopy = closeoutCopy(elZ);
  for (let i = 0; i < elCopy.length; i += 1) {
    assert.notEqual(elCopy[i], enCopy[i], 'Greek cash-drawer closeout copy must differ from English');
    assert.doesNotMatch(elCopy[i], /cashDrawer/i, 'Greek cash-drawer closeout copy must not leak the dotted key');
  }
});

// Release 1.4.124 (06/10/2026): a Z erased a refund that was still waiting to
// reach the server. The pre-Z gate now refuses with `money_not_synced`
// blockers, and the cashier reads what to do in the till's language.
test('unsent money of the day refuses the close in plain words in every POS locale', async () => {
  const refusal = {
    success: false,
    errorCode: 'SYNC_CLOSEOUT_BLOCKED',
    stage: 'pre-Z-report sync',
    stageCode: 'pre_z_report_sync',
    syncItemCount: 2,
    blockersSummary: 'money_not_synced:payment_adjustment:pending x2',
    syncBlockerDetails: ['adj-1', 'adj-2'].map((id) => ({
      queueId: 0,
      entityType: 'payment_adjustment',
      entityId: id,
      operation: 'INSERT',
      queueStatus: 'pending',
      blockerReason: MONEY_NOT_SYNCED_BLOCKER_REASON,
      orderNumber: 'A-17',
      lastError: null,
    })),
  };
  for (const file of readdirSync(localesDir).filter(name => name.endsWith('.json')).sort()) {
    const locale = file.replace('.json', '');
    const messages = JSON.parse(source(path.join(localesDir, file)));
    const i18n = i18next.createInstance();
    await i18n.init({
      lng: locale,
      resources: { [locale]: { translation: messages } },
      interpolation: { escapeValue: false },
    });
    const message = formatSyncCloseoutError(refusal, 'fallback', i18n.t.bind(i18n));
    assert.equal(
      message,
      messages.sync.closeoutBlocked.moneyNotSynced.replace('{{count}}', '2'),
      `${file} names the unsent money`,
    );
    assert.doesNotMatch(message, /\{\{|money_not_synced/, file);
  }
});

// founder 11/11/2026: pin the new glass look without changing closeout or export gates.
test('Z report glass panels, fields and conditional reveals keep touch-safe solid actions', () => {
  const modal = source(zReportModalPath);
  const dialog = source(path.join(path.dirname(zReportModalPath), 'ZReportExportDialog.tsx'));
  for (const component of [modal, dialog]) {
    assert.match(component, /pos-glass-form-card/);
    assert.match(component, /pos-glass-tap-card/);
    assert.match(component, /useReducedMotion\(\)/);
    assert.match(component, /<AnimatePresence initial=\{false\}>/);
    assert.match(component, /initial: reduceMotion \? false as const : \{ opacity: 0, height: 0, y: 12, overflow: 'hidden' \}/);
    assert.match(component, /animate: \{ opacity: 1, height: 'auto', y: 0, overflow: 'visible' \}/);
    assert.match(component, /exit: reduceMotion \? \{ opacity: 0 \} : \{ opacity: 0, height: 0, overflow: 'hidden'/);
    assert.match(component, /duration: reduceMotion \? 0 : 0\.24, ease: \[0\.2, 0\.8, 0\.2, 1\]/);
    // Removed content cannot linger as a stale blocker/control during an exit animation.
    assert.match(component, /aria-hidden=\{isPresent \? props\['aria-hidden'\] : true\}>\{isPresent \? children : null\}/);
    assert.doesNotMatch(component, /hover:|title=\{action\./);
  }
  assert.match(modal, /liquid-glass-modal-input pos-glass-field min-h-touch w-full/g);
  assert.match(modal, /className="flex items-center justify-end gap-1"/);
  assert.match(modal, /className="grid flex-1 gap-1 sm:grid-cols-4"/);
  assert.match(dialog, /\[&_\.liquid-glass-modal-header\]:border-b-0!/);
  assert.match(dialog, /pos-glass-tap-card min-h-touch w-full p-3 text-left transition focus-visible/);
  assert.doesNotMatch(dialog, /pos-glass-tap-card[^`]*active:scale/);
  assert.match(dialog, /const secondaryButton = 'border-\(--pos-s-border\) bg-\(--pos-s-raised\) text-\(--pos-s-fg\)/);
  assert.match(dialog, /const primaryButton = 'border-\(--pos-s-border\) bg-yellow-400 text-black/);
  // A counted variance reads in the money-out red, and a zero one grey (founder 26/11).
  assert.match(modal, /tone: amountTone\(closeoutDrawerVariance, closeoutHasVariance \? moneyOutTone : moneyInTone\)/);
  assert.match(dialog, /const varianceTone = varianceCents === null\s*\? 'text-amber-600 dark:text-amber-300'\s*: varianceCents === 0\s*\? 'text-emerald-600 dark:text-emerald-300'\s*: 'text-rose-500'/);
});
