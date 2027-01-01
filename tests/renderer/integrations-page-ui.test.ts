import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const source = readFileSync(
  path.join(process.cwd(), 'src', 'renderer', 'pages', 'IntegrationsPage.tsx'),
  'utf8',
);
const glassStyles = readFileSync(
  path.join(process.cwd(), 'src', 'renderer', 'styles', 'glassmorphism.css'),
  'utf8',
);

// Round 286 (live QA, Greek/light): the IntegrationsPage header refresh button was a stark solid-black
// square in light mode, and several touch controls (logo, configure, toggle, refresh) carried native DOM
// title= tooltips -- the a11y tree reported a duplicated "Description" on this touchscreen POS. The
// refresh now uses the shared amber-glass icon-button pattern, and the native titles are replaced by
// aria-label. The LiquidGlassModal `title` PROPS are component headings (not DOM tooltips) and must stay.

test('Round 286: IntegrationsPage refresh is the shared amber-glass icon button (not a solid black/white slab)', () => {
  // Amber glass in BOTH themes, centered 44-48px, active press, neutral disabled/loading.
  assert.match(source, /border border-\(--pos-s-border\) bg-\(--pos-s-surface-2\) text-\(--pos-s-fg\) active:bg-\(--pos-s-border\)/);
  assert.match(source, /h-12 w-12 rounded-xl inline-flex items-center justify-center transition-all/);
  assert.match(source, /\$\{isRefreshing \|\| !isOnline \? 'opacity-60 cursor-not-allowed' : 'active:scale-95'\}/);

  // The old solid black/white inversion (and its shadow) are gone.
  assert.doesNotMatch(source, /border border-black bg-black text-white/);
  assert.doesNotMatch(source, /border border-white\/80 bg-white text-black/);

  // Refresh keeps its localized accessible name via aria-label (no native title), handler + disabled intact.
  assert.match(
    source,
    /onClick=\{handleRefresh\}\s*disabled=\{isRefreshing \|\| !isOnline\}\s*aria-label=\{t\('common\.refresh', 'Refresh'\)\}/,
  );
});

test('Round 286: IntegrationsPage touch controls use aria-label, not native DOM title tooltips', () => {
  // The four removed native titles (logo / configure / toggle / refresh) are gone.
  assert.doesNotMatch(source, /title=\{logo\?\.label \|\| integration\.name\}/);
  assert.doesNotMatch(source, /title=\{t\('integrations\.configure'/);
  assert.doesNotMatch(source, /title=\{toggleDisabledMessage/);
  assert.doesNotMatch(source, /title=\{t\('common\.refresh'/);

  // The ONLY remaining title= are the two LiquidGlassModal component-prop headings (modal titles, not DOM
  // button tooltips) -- scoped explicitly so this guard never wrongly strips a component title prop.
  const titleAttrs = source.match(/\btitle=/g) ?? [];
  assert.equal(titleAttrs.length, 2, 'only the two LiquidGlassModal title props may remain');
  assert.match(source, /<LiquidGlassModal[\s\S]*?title=\{t\('integrations\.mydata\.title'/);
  assert.match(source, /title=\{activePlugin \? t\('integrations\.configuration', \{ name: activePlugin\.name \}\)/);

  // The logo stays named (aria-label + img alt); configure + toggle expose aria-labels; the toggle folds
  // its disabled reason into the accessible name without enabling it.
  assert.match(source, /aria-label=\{logo \? `\$\{logo\.label\} logo` : integration\.name\}/);
  assert.match(source, /<img[\s\S]*?alt=\{logo\.label\}/);
  assert.match(source, /aria-label=\{t\('integrations\.configure', 'Configure'\)\}/);
  assert.match(
    source,
    /aria-label=\{isToggleDisabled && toggleDisabledMessage \? toggleDisabledMessage : t\('integrations\.togglePlugin', 'Toggle plugin'\)\}/,
  );
});

test('Round 286: IntegrationsPage is touch-first (no hover utilities) and preserves handlers/disabled behavior', () => {
  assert.doesNotMatch(source, /hover:/, 'no hover-only utilities on a touch POS');
  assert.doesNotMatch(source, /group-hover:|dark:hover:/);

  // Handlers + disabled gating preserved (enabling/configuring is not made easier).
  assert.match(source, /onClick=\{handleRefresh\}/);
  assert.match(source, /onClick=\{\(\) => onConfigure\(integration\)\}/);
  assert.match(source, /onClick=\{\(\) => !isToggleDisabled && onToggle\(integration\.id\)\}/);
  assert.match(source, /disabled=\{isToggleDisabled\}/);
  assert.match(source, /disabled=\{isRefreshing \|\| !isOnline\}/);
});

// myDATA simple setup: the MyData modal used to be a dead end (read-only status + fiscal
// device wiring, no hint that real setup lives in the web Admin Dashboard). It now opens
// with a plain-language amber banner explaining that credentials/VAT/activation happen in
// the Admin Dashboard under Plugins -> MyData, plus an "Open Admin Dashboard" action that
// routes through the secure external-url gateway. The three MyData toasts are i18n'd.

test('MyData modal signposts full setup in the Admin Dashboard (banner + secure opener)', () => {
  // Banner copy is i18n-driven with plain-language fallbacks.
  assert.match(source, /t\('integrations\.mydata\.dashboardBanner\.title'/);
  assert.match(source, /t\(\s*'integrations\.mydata\.dashboardBanner\.body'/);
  assert.match(source, /t\('integrations\.mydata\.dashboardBanner\.openButton'/);

  // The URL is derived from the paired admin_dashboard_url (normalized, trailing
  // slashes stripped) and targets the /plugins page.
  assert.match(source, /normalizeAdminDashboardUrl\(stored\)\.replace\(\/\\\/\+\$\/, ''\)/);
  assert.match(source, /`\$\{base\}\/plugins`/);

  // The open button only renders when a dashboard URL is known, and routes through the
  // secure external-url gateway (never a raw window.open in this page).
  assert.match(source, /\{adminDashboardPluginsUrl && \(/);
  assert.match(source, /onClick=\{handleOpenAdminDashboard\}/);
  assert.match(source, /await openExternalUrl\(adminDashboardPluginsUrl\)/);
  assert.doesNotMatch(source, /window\.open\(/);

  // Clipboard copy is the fallback when the opener fails (e.g. host not allowlisted).
  assert.match(source, /navigator\.clipboard\.writeText\(adminDashboardPluginsUrl\)/);
  assert.match(source, /t\('integrations\.mydata\.dashboardBanner\.linkCopied'/);
  assert.match(source, /t\('integrations\.mydata\.dashboardBanner\.openFailed'/);
});

test('myDATA card carries a plain-language reporting status line gated on real transmission', () => {
  // Fiscal failures are silent by design, so the CARD (not just the modal) must tell the
  // owner in one sentence whether receipts are actually being reported to AADE. The line is
  // scoped to the mydata plugin only.
  assert.match(source, /integration\.id === 'mydata' && \(/);

  // Codex P1 (PR #102): plugin-card status alone (branch_plugin_configs.status) is NOT enough
  // for the green sentence — actual transmission also requires provider_status.is_enabled from
  // GET /pos/mydata/config. The green branch must require BOTH connected AND the fetched flag.
  assert.match(
    source,
    /integration\.status === 'connected' && myDataReportingEnabled === true/,
  );

  // While the flag is unknown (null, e.g. offline/fetch failed) on a connected card, NO status
  // line renders at all — the card must not claim either way.
  assert.match(
    source,
    /integration\.status !== 'connected' \|\| myDataReportingEnabled !== null/,
  );

  // The flag is fetched quietly from /pos/mydata/config and derived from provider_status
  // .is_enabled, with 404 (nothing configured) treated as "not reporting".
  assert.match(source, /const \[myDataReportingEnabled, setMyDataReportingEnabled\] = useState<boolean \| null>\(null\)/);
  assert.match(source, /providerStatus\['is_enabled'\] === true/);
  assert.match(source, /if \(result\.status === 404\) return false;/);

  // Both states are i18n-driven with plain-language fallbacks: green when actually reporting,
  // amber warning when transmission is off or the plugin is pending/disconnected.
  assert.match(
    source,
    /t\('integrations\.mydata\.statusLine\.reporting', 'Receipts are sent to the tax office \(AADE\) automatically\.'\)/,
  );
  assert.match(
    source,
    /t\('integrations\.mydata\.statusLine\.notReporting', 'Not set up yet — receipts are NOT being sent to AADE\. Finish setup in your Admin Dashboard\.'\)/,
  );

  // The line is tone-coded per state with theme-aware (isDark) classes, no hover utilities.
  assert.match(source, /\? isDark \? 'text-emerald-400' : 'text-emerald-600'/);
  assert.match(source, /: isDark \? 'text-amber-300' : 'text-amber-600'/);
});

test('MyData toasts are localized (no hardcoded English strings)', () => {
  assert.match(source, /t\('integrations\.mydata\.serialPortRequired', 'Serial port is required for USB connection'\)/);
  assert.match(source, /t\('integrations\.mydata\.bluetoothUnavailable', 'Direct Bluetooth is not available on this POS\. Use LAN or serial supported by your vendor\.'\)/);
  assert.match(source, /t\('integrations\.mydata\.configSaved', 'MyData configuration saved'\)/);
  assert.doesNotMatch(source, /toast\.error\('Serial port is required for USB connection'\)/);
  assert.doesNotMatch(source, /toast\.error\('Direct Bluetooth is not available/);
  assert.doesNotMatch(source, /toast\.success\('MyData configuration saved'\)/);
});

test('Round 439: IntegrationsPage uses smooth rounded surfaces without stripping modal headings', () => {
  assert.doesNotMatch(source, /rounded-lg|rounded-md/);
  assert.doesNotMatch(source, /hover:|group-hover:|dark:hover:/);

  // Plugin brand colors are intentionally style-driven, but the shared app chrome should stay smooth
  // and touch-first.
  assert.match(source, /p-2 rounded-2xl inline-flex items-center justify-center transition-transform/);
  assert.match(source, /w-full flex items-center justify-between p-3 rounded-2xl mb-3 transition-transform active:scale-\[0\.99\]/);
  assert.match(source, /w-8 h-8 rounded-2xl flex items-center justify-center/);
  assert.match(source, /w-10 h-10 rounded-2xl flex items-center justify-center/);
  assert.match(source, /rounded-2xl p-3 text-sm/);
  assert.match(source, /rounded-2xl p-3 text-xs/);

  const titleAttrs = source.match(/\btitle=/g) ?? [];
  assert.equal(titleAttrs.length, 2, 'modal heading title props should remain the only title props');
});

test('Plugin setup modals use the shared glass and keep text and controls readable in both themes', () => {
  const pluginModalClasses = source.match(/className="plugin-setup-modal max-w-(?:lg|2xl)!"/g) ?? [];
  assert.equal(
    pluginModalClasses.length,
    2,
    'both the MyData and general plugin setup modals must use the scoped readable theme',
  );
  assert.match(
    source,
    /className="plugin-setup-modal-body space-y-4 text-zinc-900 dark:text-zinc-100"/,
  );

  assert.match(
    glassStyles,
    /\.liquid-glass-modal-shell\s*\{[^}]*background:\s*var\(--modal-glass\)[^}]*backdrop-filter:\s*var\(--modal-glass-filter\)/,
  );
  assert.doesNotMatch(glassStyles, /\.plugin-setup-modal\.liquid-glass-modal-shell\s*\{[^}]*background:/);
  assert.match(glassStyles, /\.dark\s*\{[^}]*--modal-c-content:\s*#f8fafc;[^}]*--modal-control-bg:\s*#18181b;/);
  assert.match(
    glassStyles,
    /html:not\(\.dark\) \.plugin-setup-modal \.liquid-glass-modal-content\s*\{[^}]*color:\s*#18181b/,
  );
  assert.match(
    glassStyles,
    /html:not\(\.dark\) \.plugin-setup-modal \.liquid-glass-modal-input\s*\{[\s\S]*?background:\s*rgba\(255,\s*255,\s*255,\s*0\.92\)[\s\S]*?color:\s*#18181b/,
  );
  assert.match(
    glassStyles,
    /html:not\(\.dark\) \.plugin-setup-modal \.liquid-glass-modal-input::placeholder\s*\{[\s\S]*?color:\s*#71717a/,
  );
  assert.match(
    glassStyles,
    /html:not\(\.dark\) \.plugin-setup-modal \.liquid-glass-modal-secondary\s*\{[\s\S]*?color:\s*#27272a/,
  );
});

// BOX (BOX by COSMOTE) is onboarded by The Small through the web Admin Dashboard, like
// efood: the till never collects BOX credentials. The card is read-only status + an
// "Open Admin Dashboard" action, driven by the server's `read_only_admin_setup` flag with
// the local id set as the fallback for older servers. Rendering behaviour is pinned in
// src/renderer/pages/__tests__/IntegrationsPage.box-admin-setup.test.tsx (vitest); this
// guard pins the source-level contract so the fallback set and the flag cannot drift.
test('AI Receptionist is a communications integration managed in the Admin Dashboard', () => {
  assert.match(source, /id: 'ai_receptionist',[^}]*category: 'communications'/);
  assert.match(source, /ADMIN_DASHBOARD_SETUP_PLUGIN_IDS = new Set\(\[[^\]]*'ai_receptionist'/);
  assert.match(source, /integration\.id === 'ai_receptionist' \? t\('aiReceptionist\.title'\)/);
});

test('BOX is Admin-Dashboard-managed on the till (no credential form, data-driven flag)', () => {
  // Local fallback set includes box and wolt next to efood. The set went multi-line when
  // customer_messaging joined it, so pin membership rather than the literal's shape.
  // Wolt (#210) is OAuth-onboarded through Connect Wolt in the Admin Dashboard; its
  // rendering is pinned in IntegrationsPage.wolt-admin-setup.test.tsx (vitest).
  const fallbackSet = source.match(/const ADMIN_DASHBOARD_SETUP_PLUGIN_IDS = new Set\(\[([\s\S]*?)\]\);/);
  assert.ok(fallbackSet, 'Admin-Dashboard-managed fallback set present');
  for (const id of ['caller_id', 'efood', 'box', 'wolt']) {
    assert.match(fallbackSet[1], new RegExp(`'${id}'`), `${id} is in the Admin-Dashboard-managed fallback set`);
  }

  // The server flag wins when present; the set is only the fallback.
  assert.match(source, /read_only_admin_setup\?: boolean;/);
  assert.match(
    source,
    /const usesAdminDashboardSetup = \(pluginId: string, readOnlyAdminSetup\?: boolean\): boolean =>\s*readOnlyAdminSetup === true \|\| ADMIN_DASHBOARD_SETUP_PLUGIN_IDS\.has\(pluginId\);/,
  );
  assert.match(
    source,
    /const readOnlyAdminSetup = usesAdminDashboardSetup\(id, remote\.read_only_admin_setup === true\);/,
  );
  // Admin-managed plugins are never shown as "partner credentials required" locks.
  assert.match(source, /const requiresPartnerCredentials = !readOnlyAdminSetup && Boolean\(/);

  // Every routing decision (card, toggle, configure) consults the per-integration flag.
  assert.match(source, /usesAdminDashboardSetup\(integration\.id, integration\.readOnlyAdminSetup\)/);
  assert.doesNotMatch(source, /usesAdminDashboardSetup\(integration\.id\)/);

  // Wolt has no API key or secret: its form config mirrors the server's required
  // credentials (webhook_secret + merchant_id), never api_key/api_secret.
  assert.match(source, /^\s+wolt: \{ requiredFields: \['webhook_secret', 'merchant_id'\],/m);

  // The catalog entry is branded BOX and no longer carries the stale partner-credential lock.
  const boxEntry = source.match(/\{\s*id: 'box',[\s\S]*?\n  \},/);
  assert.ok(boxEntry, 'box catalog entry present');
  assert.match(boxEntry[0], /name: 'BOX',/);
  assert.match(boxEntry[0], /description: 'BOX by COSMOTE — delivery orders at the till',/);
  assert.doesNotMatch(boxEntry[0], /requiresPartnerCredentials/);

  // Read-only status surface for admin-managed delivery plugins: pending hint + last error.
  assert.match(source, /t\(\s*'integrations\.adminSetup\.pendingFirstOrder',/);
  assert.match(
    source,
    /integration\.lastError && \([\s\S]*?connectionProblem\(integration\.lastError\)[\s\S]*?<details>[\s\S]*?\{integration\.lastError\}[\s\S]*?<\/details>/,
  );
});

test('BOX brand renders as "BOX" in shared plugin names and logo labels', () => {
  const pluginIcons = readFileSync(
    path.join(process.cwd(), 'src', 'renderer', 'utils', 'plugin-icons.tsx'),
    'utf8',
  );
  assert.match(pluginIcons, /^\s+box: 'BOX',$/m);
  assert.match(pluginIcons, /box: \{\s*url: boxLogo,\s*label: 'BOX',/);
  assert.doesNotMatch(pluginIcons, /'Box'/);
});

// Caller ID card incident (2026-09): the card said «Μη συνδεδεμένο» / «Ανενεργό» and 0/1 while
// popups worked, because it rendered the billing-owned branch_plugin_configs status. Since PR #214
// Caller ID is local to the terminal, so the card is terminal-owned. Rendering behaviour is pinned
// in src/renderer/pages/__tests__/IntegrationsPage.caller-id-status.test.tsx (vitest); this guard
// pins the source-level contract so the card cannot drift back to the server status or re-create
// the /api/pos/caller-id/config polling that PR #214 removed.
test('Caller ID card is terminal-owned and never reads the billing-owned server status', () => {
  // caller_id never maps the server status / last sync / last error.
  assert.match(source, /const isCallerId = id === 'caller_id';/);
  assert.match(source, /status: isCallerId\s*\?\s*'unknown'\s*:\s*isMessaging \? \(messagingAssigned \? 'connected' : 'disconnected'\)\s*:\s*requiresPartnerCredentials \? 'pending' : mapRemoteStatus\(remote\)/);
  assert.match(source, /const hasGenericHealth = !isCallerId && /);
  assert.match(source, /lastSyncedAt: hasGenericHealth && /);
  assert.match(source, /lastError: hasGenericHealth \? remote\.last_error \|\| null : null,/);

  // The assignment (entitlement check + queries + lease signature on the server) is loaded by the
  // dedicated hook, never inside the 30 s plugins refresh.
  const loadStart = source.indexOf('const loadIntegrations = useCallback(');
  const loadEnd = source.indexOf('}, [closeConfigForms, getSetting, refreshMyDataReportingFlag]);', loadStart);
  assert.ok(loadStart > 0 && loadEnd > loadStart, 'loadIntegrations body found');
  assert.doesNotMatch(source.slice(loadStart, loadEnd), /callerIdGetServerConfig|caller-id\/config/);
  const configCalls = source.match(/callerIdGetServerConfig\(\)/g) ?? [];
  assert.equal(configCalls.length, 1, 'one call site: the once-per-visit assignment load');
  // Only the local listener IPC is polled.
  assert.match(source, /const CALLER_ID_LISTENER_POLL_MS = 5_000;/);
  assert.match(source, /window\.setInterval\(\(\) => \{\s*if \(document\.visibilityState !== 'hidden'\) void fetchListener\(\);\s*\}, CALLER_ID_LISTENER_POLL_MS\)/);

  // Stats and "N/M connected" count the overlaid state.
  assert.match(source, /calculateStats\(displayedIntegrations\)/);
  assert.match(source, /displayedIntegrations\.forEach\(integration =>/);

  // Admin-managed cards show the resolved state, never the generic On/Off label.
  const sideLabelStart = source.indexOf('const sideStatusLabel = isLocked');
  const sideLabelEnd = source.indexOf(": t('common.off', 'Off');", sideLabelStart);
  assert.ok(sideLabelStart > 0 && sideLabelEnd > sideLabelStart, 'side status label found');
  const sideLabel = source.slice(sideLabelStart, sideLabelEnd);
  assert.ok(
    sideLabel.indexOf(': isAdminDashboardSetup') < sideLabel.indexOf("t('common.on', 'On')"),
    'the admin-managed branch resolves before the On/Off fallback',
  );

  // A network failure of the native server re-check (cached lease may keep the listener running) is
  // "not verified", never a listener error; an organization switched off is its own state, not
  // "not assigned" (review 2026-09-29).
  assert.match(source, /return listenerNow\.reason === 'network_error' \? 'not_verified' : 'listener_error';/);
  assert.match(source, /if \(hints\.orgEnabled === false\) return 'switched_off';/);
  assert.match(source, /not_verified: 'pending',/);

  // Unknown never counts as connected, disconnected or pending.
  assert.match(source, /unknown: 'unknown',\n\};/);
});

test('Caller ID card copy and plugin categories are localized in every POS locale', () => {
  const locales = ['en', 'el', 'de', 'fr', 'it', 'sq'].map((lng) => [
    lng,
    JSON.parse(readFileSync(path.join(process.cwd(), 'src', 'locales', `${lng}.json`), 'utf8')).integrations,
  ]);
  const en = locales[0][1];
  for (const [lng, integrations] of locales) {
    for (const category of ['delivery', 'hotel', 'government', 'payment', 'analytics', 'ecommerce', 'communications', 'other']) {
      assert.equal(typeof integrations.category[category], 'string', `${lng}.integrations.category.${category}`);
    }
    assert.equal(typeof integrations.plugins.caller_id.description, 'string', `${lng} caller_id description`);
    for (const group of ['state', 'short', 'detail', 'reason']) {
      assert.deepEqual(
        Object.keys(integrations.callerId[group]).sort(),
        Object.keys(en.callerId[group]).sort(),
        `${lng}.integrations.callerId.${group} keys`,
      );
    }
    if (lng !== 'en') {
      // (Some category names are legitimately identical across languages, e.g. fr "Communications".)
      assert.notEqual(integrations.callerId.state.notAssigned, en.callerId.state.notAssigned, `${lng} not-assigned state translated`);
      assert.notEqual(integrations.callerId.state.listeningHere, en.callerId.state.listeningHere, `${lng} listening state translated`);
      assert.doesNotMatch(JSON.stringify(integrations.callerId), /NEEDS TRANSLATION/);
    }
  }
  const el = locales[1][1];
  assert.equal(el.category.communications, 'Επικοινωνίες');
  assert.equal(el.callerId.state.listeningHere, 'Ενεργό σε αυτό το τερματικό');
  assert.equal(el.callerId.detail.listeningFrom, 'Ακούει κλήσεις από {{device}}');
  assert.equal(el.callerId.detail.lastCall, 'Τελευταία κλήση: {{time}}');
  assert.equal(el.callerId.state.notVerified, 'Δεν επιβεβαιώθηκε με τον διακομιστή');
  assert.equal(el.callerId.state.switchedOff, 'Απενεργοποιημένο για την επιχείρηση');
  assert.equal('serverCheck' in en.callerId.reason, false, 'server-check failures are the not-verified state, not a listener error reason');
});
