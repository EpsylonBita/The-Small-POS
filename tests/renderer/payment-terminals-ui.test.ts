import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

// Shared glass controls keep the register’s touch targets, disabled reasons and status colours.

const projectRoot = process.cwd();
const source = readFileSync(
  path.join(projectRoot, 'src', 'renderer', 'pages', 'PaymentTerminalsPage.tsx'),
  'utf8',
);

// Slice a single <button> from a marker inside its body back to its opening <button> and forward to
// </button>, so a per-button palette/aria assertion never bleeds into a neighbouring control.
function sliceButton(text: string, marker: string): string {
  const idx = text.indexOf(marker);
  assert.notEqual(idx, -1, `expected to find "${marker}"`);
  const start = text.lastIndexOf('<button', idx);
  assert.notEqual(start, -1, `expected <button before "${marker}"`);
  const end = text.indexOf('</button>', idx);
  assert.notEqual(end, -1, `expected </button> after "${marker}"`);
  return text.slice(start, end + '</button>'.length);
}

test('Round 289: PaymentTerminalsPage is touch-first -- no native title tooltips, no hover utilities', () => {
  // The five native title= tooltips (refresh / discover / add / empty-discover / test) are gone, and there
  // are no component-prop title= in this file either (the ECR modals are separate components).
  assert.doesNotMatch(source, /\btitle=/);
  // No hover-only behaviour on a touchscreen POS.
  assert.doesNotMatch(source, /hover:/);
  assert.doesNotMatch(source, /dark:hover:/);
  assert.doesNotMatch(source, /group-hover:/);
  // The old transition-colors-only animation is replaced by transition-all + active: feedback.
  assert.doesNotMatch(source, /transition-colors/);
});

test('Round 289: blue controls are re-themed to the POS palette (no blue/indigo/violet/cyan/sky/purple/slate)', () => {
  assert.doesNotMatch(source, /\b(?:bg|text|border|from|to|ring)-(?:blue|indigo|violet|cyan|sky|purple|slate)-/);
  // The loading spinner is amber, not blue.
  assert.match(source, /Loader2[\s\S]*?text-amber-400[\s\S]*?text-amber-500/);
});

test('Refresh uses the shared icon button with an accessible name and press feedback', () => {
  const btn = sliceButton(source, 'onClick={handleRefresh}');
  assert.match(btn, /className="pos-icon-btn disabled:opacity-60"/);
  const kit = readFileSync(path.join(projectRoot, 'src/renderer/styles/glassmorphism.css'), 'utf8');
  assert.match(kit, /\.pos-icon-btn \{[^}]+width: 44px; height: 44px;/);
  assert.match(kit, /\.pos-icon-btn:is\(:active, \[data-pressed\]\)/);
  assert.match(btn, /aria-label=\{t\('common\.refresh', 'Refresh'\)\}/);
  assert.match(btn, /isRefreshing \? 'animate-spin'/);
  // The old black/white inversion (and its shadow) are gone.
  assert.doesNotMatch(btn, /bg-white text-black|bg-black text-white|shadow-sm/);
  // Handler + disabled gating + spinner icon preserved.
  assert.match(btn, /disabled=\{isRefreshing\}/);
  assert.match(btn, /<RefreshCw/);
});

test('Discover uses neutral glass and includes the disabled reason in its accessible name', () => {
  const header = sliceButton(source, "{t('ecr.discover', 'Discover')}");
  assert.match(header, /className="pos-solid-btn pos-solid-btn--md"/);
  // Disabled-reason exposed as an aria-label only when actually disabled (no native title tooltip).
  assert.match(
    header,
    /aria-label=\{discoverAction\.disabled && discoverAction\.message \? discoverAction\.message : undefined\}/,
  );
  assert.match(header, /disabled=\{discoverAction\.disabled\}/);

  const empty = sliceButton(source, "{t('ecr.discoverTerminals', 'Discover Terminals')}");
  assert.match(empty, /className="pos-solid-btn pos-solid-btn--md"/);
  assert.match(
    empty,
    /aria-label=\{discoverAction\.disabled && discoverAction\.message \? discoverAction\.message : undefined\}/,
  );
});

test('Add Terminal uses gold and Test uses a neutral glass surface', () => {
  const add = sliceButton(source, "{t('ecr.addManual', 'Add Terminal')}");
  assert.match(add, /border border-\(--pos-s-yellow\) bg-\(--pos-s-yellow\) active:bg-yellow-500/);
  assert.match(add, /text-black/);
  assert.match(add, /active:scale-95/);
  // Behaviour preserved: Add stays gated on discoverAction.disabled exactly as before.
  assert.match(add, /disabled=\{discoverAction\.disabled\}/);
  // Wave ΣΤ7: it is the screen's one yellow primary (Discover / Refresh are neutral secondaries).
  assert.doesNotMatch(add, /bg-(?:green|emerald)-/);

  const testBtn = sliceButton(source, "{t('ecr.testPayment.button'");
  assert.match(testBtn, /className="pos-solid-btn pos-solid-btn--sm"/);
  assert.doesNotMatch(testBtn, /pos-solid-btn--primary/);
  // Connected-only + offline gating preserved.
  assert.match(
    testBtn,
    /disabled=\{statuses\[device\.id\]\?\.state !== 'connected' \|\| testAction\.disabled\}/,
  );
  assert.doesNotMatch(testBtn, /bg-amber|bg-yellow|bg-green/);
});

test('Round 289: stats cards, empty state, and test-payment panel are rounded translucent glass (not flat grey boxes)', () => {
  assert.equal(source.match(/data-page-part="panel" className="pos-card /g)?.length, 3);
  assert.match(source, /data-page-part="panel" className="pos-card text-center py-12"/);
  const surfaces = readFileSync(path.join(projectRoot, 'src/renderer/styles/page-surfaces.css'), 'utf8');
  assert.match(surfaces, /\[data-page-part="panel"\][^{}]+\{[^}]*border-radius: var\(--page-edge\);[^}]*background: var\(--page-fill\);/);
  assert.doesNotMatch(source, /bg-white\/95|bg-gray-900\/95/);
  // The old flat panel backgrounds are gone from this file.
  assert.doesNotMatch(source, /rounded-xl \$\{isDark \? 'bg-gray-800\/50' : 'bg-white'\}/);
  // The stat icon wrapper is rounded-xl (smoother than the old rounded-lg).
  assert.match(source, /w-10 h-10 rounded-xl flex items-center justify-center/);
  // Status semantics preserved: connected green, disconnected neutral grey, error red.
  assert.match(source, /color="#22c55e"/);
  assert.match(source, /color="#6b7280"/);
  assert.match(source, /color="#ef4444"/);
});

test('Round 433: PaymentTerminalsPage online status pill uses smooth touch radius', () => {
  assert.match(source, /className=\{`flex items-center gap-2 px-3 py-1\.5 rounded-2xl \$\{/);
  assert.doesNotMatch(source, /rounded-lg/);
});

test('Round 289: data/IPC behaviour and the ECR modal wiring are unchanged (UI-only round)', () => {
  assert.match(source, /onClick=\{handleRefresh\}/);
  assert.match(source, /onConnect=\{\(\) => handleConnect\(device\.id\)\}/);
  assert.match(source, /onDisconnect=\{\(\) => handleDisconnect\(device\.id\)\}/);
  assert.match(source, /onDelete=\{\(\) => handleDelete\(device\.id\)\}/);
  assert.match(source, /onSetDefault=\{\(\) => handleSetDefault\(device\.id\)\}/);
  assert.match(source, /<TerminalDiscoveryModal/);
  assert.match(source, /<TerminalConfigModal/);
  assert.match(source, /<PaymentDialog/);
  assert.match(source, /processPayment=\{\(amount: number\) =>/);
});

test('Round 289: the TerminalConfigModal footer/switch contract from earlier rounds still holds', () => {
  // Point 5: preserve the good modal behaviour (red Cancel, green Add/Save, green glass switch, footer
  // clearance). Re-asserts the modal contract; also guarded by Round 228 (terminal-card-tooltip-ui.test.ts)
  // and Round 294 below, which widened the modal and increased the footer clearance.
  const config = readFileSync(
    path.join(projectRoot, 'src', 'renderer', 'components', 'ecr', 'TerminalConfigModal.tsx'),
    'utf8',
  );
  // UI audit wave 7A2: Cancel is the neutral kit button, Add/Save the one yellow kit button.
  assert.match(config, /onClick=\{onClose\}[\s\S]*?className=\{solidButton\('secondary', 'md'\)\}/);
  assert.match(config, /type="submit"[\s\S]*?className=\{solidButton\('primary', 'md'\)\}/);
  // Round 295: the green ECR switch is now the shared POSGlassSwitch (no local peer/pseudo class).
  assert.match(config, /<POSGlassSwitch\b/);
  assert.doesNotMatch(config, /peer-checked:/);
  // Round 294: the form body is compact (space-y-4) and reserves a large footer clearance (pb-28); the old
  // too-small pb-6 is gone.
  assert.match(config, /<form id="terminal-config-form"[\s\S]*?className="space-y-4 pb-28"/);
  assert.doesNotMatch(config, /hover:/);
});

// --- Round 294 (live QA, Greek/light, 1282x802): Settings > Card Machines > Configure > Add Terminal --
// the pinned glass footer (Cancel / Add) overlapped the lower Settings section on FIRST open: the label
// "Χρονικό Όριο Συναλλαγής" (Transaction Timeout) was cut behind the footer before scrolling.
// Three iterations: (1) pb-6 -> pb-28 FAILED live QA -- more bottom padding helped scrolling but not the
// first-open overlap. (2) Removing the forced-narrow className="!max-w-lg" (so size="md" drives max-w-2xl)
// stopped the Greek title wrapping to two lines, but live QA PARTIAL FAIL: the label showed yet the first
// Transaction Timeout INPUT was still clipped by the footer on first open. (3) Final: compact the form
// vertical stack space-y-6 -> space-y-4 so the first Settings field (label + input) clears the footer at
// 1282x802 on first open. The wider modal (no !max-w-lg, size="md") and pb-28 are kept; touch targets are
// unchanged. Footer contract (red Cancel / green Add-Save / green switch / handlers) + glass shell unchanged.

test('Round 294: TerminalConfigModal is not forced narrow and keeps substantial footer clearance (last fields never hidden)', () => {
  const config = readFileSync(
    path.join(projectRoot, 'src', 'renderer', 'components', 'ecr', 'TerminalConfigModal.tsx'),
    'utf8',
  );

  // Width: the modal is no longer forced to the narrow !max-w-lg cap; size="md" drives the standard width
  // (max-w-2xl in LiquidGlassModal) so the Greek title fits on one line and two-column fields breathe.
  assert.doesNotMatch(config, /!max-w-lg/, 'the forced-narrow !max-w-lg override must be gone');
  assert.match(config, /size="md"/, 'the modal should use the standard size="md" width');

  // The form body is compact (space-y-4) AND reserves a large bottom padding (>= pb-24) to clear the
  // pinned footer. The compact stack is what lets the FIRST Settings field clear the footer on first open
  // (the wider modal + pb-28 alone still clipped the Transaction Timeout input -- third Round 294 finding).
  const formMatch = config.match(/<form id="terminal-config-form"[^>]*className="space-y-4 (pb-\d+)"/);
  assert.ok(formMatch, 'the config form must declare the compact space-y-4 + a pb-N bottom clearance');
  const pb = Number(formMatch![1].replace('pb-', ''));
  assert.ok(pb >= 24, `the form bottom padding must be >= pb-24 to clear the sticky footer (got ${formMatch![1]})`);
  // The old looser space-y-6 stack and the too-small pb-6 are both gone.
  assert.doesNotMatch(config, /<form id="terminal-config-form"[^>]*space-y-6/);
  assert.doesNotMatch(config, /<form id="terminal-config-form"[\s\S]*?space-y-6 pb-6"/);

  // Footer contract preserved: red Cancel (close-only) + green submit (Add/Save) bound to the form, handlers intact.
  // UI audit wave 7A2: Cancel is the neutral kit button, Add/Save the one yellow kit button.
  assert.match(config, /onClick=\{onClose\}[\s\S]*?className=\{solidButton\('secondary', 'md'\)\}/);
  assert.match(config, /type="submit"[\s\S]*?className=\{solidButton\('primary', 'md'\)\}/);
  // The sticky glass footer shelf is intact (Round 352: shelf holds the glass; buttons in an inner row).
  assert.match(config, /px-8 py-4 border-t pos-glass-footer">[\s\S]*?<div className="flex justify-end gap-3">/);

  // Touch-first + palette: no hover, no off-theme colour, and the ONLY title= is the LiquidGlassModal
  // heading PROP (a visible heading, not a native tooltip) -- so no native tooltip crept in.
  assert.doesNotMatch(config, /hover:/);
  assert.doesNotMatch(config, /\b(?:bg|text|border|from|to|ring)-(?:blue|indigo|violet|cyan|sky|purple|slate)-/);
  const titleAttrs = config.match(/\btitle=/g) || [];
  assert.equal(titleAttrs.length, 1, 'only the LiquidGlassModal heading title prop may exist (no native tooltips)');
});

// Round 352 (live QA, Settings > Card Machines > Add Terminal): the green Add button was active while required
// fields were empty -- the cashier could tap Add and only then get a toast. The primary action is now disabled
// until the required VISIBLE fields are valid (name + the connection field for the current connection type), and
// a calm localized inline hint explains what is missing. handleSubmit keeps its toasts as a safety fallback.
test('Round 352: Add/Save is disabled until required visible fields are valid, with a localized inline hint', () => {
  const config = readFileSync(
    path.join(projectRoot, 'src', 'renderer', 'components', 'ecr', 'TerminalConfigModal.tsx'),
    'utf8',
  );

  // Required-fields flag = name + the connection field for the CURRENT connection type (bluetooth/serial_usb/network).
  assert.match(
    config,
    /const requiredConnectionField =[\s\S]*?connectionType === 'bluetooth'[\s\S]*?btAddress[\s\S]*?serial_usb[\s\S]*?serialPort[\s\S]*?networkIp/,
  );
  assert.match(
    config,
    /const requiredFieldsComplete = name\.trim\(\)\.length > 0 && requiredConnectionField\.trim\(\)\.length > 0/,
  );

  // The submit button is gated by isSaving AND the valid-required flag (not isSaving alone).
  // Required fields and an in-flight save still gate submission; unsupported
  // Bluetooth configurations add a further guard rather than bypassing either.
  // Founder rule 08/10/2026: a device type that is not chosen, or a fiscal register (RBS / ELIO), also
  // keeps Add/Save disabled; the card-terminal form never saves without an explicit payment_terminal type.
  assert.match(config, /const deviceTypeBlocked = effectiveDeviceType !== 'payment_terminal'/);
  assert.match(config, /type="submit"[\s\S]*?disabled=\{isSaving \|\| bluetoothUnavailable \|\| deviceTypeBlocked \|\| !requiredFieldsComplete\}/);
  assert.doesNotMatch(config, /disabled=\{isSaving\}/, 'submit must not be gated by isSaving alone anymore');

  // handleSubmit validation/toasts remain as a safety fallback.
  assert.match(config, /if \(!name\.trim\(\)\) \{[\s\S]*?ecr\.config\.nameRequired/);

  // A localized inline hint renders only while incomplete + idle. Unsupported
  // Bluetooth instead explains why entering more details cannot enable Add.
  assert.match(config, /\{!bluetoothUnavailable && !deviceTypeBlocked && !requiredFieldsComplete && !isSaving && \(/);
  assert.match(config, /\{bluetoothUnavailable && \([\s\S]*?<p role="status"[\s\S]*?\{bluetoothUnavailableMessage\}/);
  assert.match(config, /data-terminal-required-hint/);
  assert.match(config, /t\('ecr\.config\.missingRequired'/);
  assert.match(config, /data-terminal-required-hint[\s\S]*?text-amber-700 dark:text-amber-300/);

  // The new hint key exists, is non-empty, and is a real translation in every POS locale (el is Greek, != en).
  const loadLocale = (lng: string): Record<string, any> =>
    JSON.parse(readFileSync(path.join(projectRoot, 'src', 'locales', `${lng}.json`), 'utf8'));
  for (const lng of ['en', 'el', 'de', 'fr', 'it', 'sq']) {
    const v = loadLocale(lng)?.ecr?.config?.missingRequired;
    assert.equal(typeof v, 'string', `${lng} missing ecr.config.missingRequired`);
    assert.ok((v as string).length > 0, `${lng} empty ecr.config.missingRequired`);
  }
  const enHint = loadLocale('en').ecr.config.missingRequired;
  const elHint = loadLocale('el').ecr.config.missingRequired;
  assert.notEqual(elHint, enHint, 'el ecr.config.missingRequired must be a Greek translation');
  assert.match(elHint, /[Ͱ-Ͽ]/, 'el ecr.config.missingRequired must contain Greek letters');
});
