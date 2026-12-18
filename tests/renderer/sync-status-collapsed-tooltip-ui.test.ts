import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const read = (file: string) => readFileSync('src/renderer/components/' + file, 'utf8');
const indicator = read('SyncStatusIndicator.tsx');
const window = read('recovery/TillHealthWindow.tsx');
const support = read('recovery/TillHealthSupport.tsx');
const style = read('recovery/till-health.css');

function collapsedRenderBlock() {
  const start = indicator.indexOf('className={' + String.fromCharCode(96) + 'till-health-launcher');
  const end = indicator.indexOf('{showDetailPanel && <TillHealthWindow', start);
  assert.ok(start >= 0 && end > start, 'the launcher and capacity warning precede the shared window');
  return indicator.slice(start, end);
}

test('Till health collapsed controls use no native title or hover utility', () => {
  assert.doesNotMatch(collapsedRenderBlock(), /\btitle=|hover:|group-hover:/);
});

test('The rail controls have accessible names, touch feedback and one state source', () => {
  const collapsed = collapsedRenderBlock();
  assert.match(collapsed, /aria-label=.*tillHealth\.title.*tillHealth\.states/);
  assert.match(collapsed, /aria-haspopup="dialog"/);
  assert.match(collapsed, /if \(showDetailPanel\) closeHealth\(\); else \{[\s\S]*?setShowDetailPanel\(true\)/);
  // One source for the heart, the window title and the settings row: the headline, which is
  // the state, or the first check until it has answered (25/11/2026).
  assert.match(indicator, /const headline = tillHealthHeadline\(state, healthAvailability, lastHealthCheckedAt\)/);
  assert.match(indicator, /onHealthState\?\.\(headline\)/);
  assert.match(window, /const headline = tillHealthHeadline\(props\.state, props\.availability, props\.lastChecked\)/);
  assert.match(window, /data-health-tone=\{tillHealthTone\(headline\)\}/);
  assert.match(style, /button\.till-health-launcher:active/);
  assert.match(collapsed, /aria-label=\{t\('tillHealth\.capacity'\)\}/);
  assert.match(collapsed, /active:bg-\(--pos-s-surface-2\)/);
});

test('only the warning and error hearts pulse their outline', () => {
  for (const tone of ['healthy', 'attention', 'error']) {
    assert.ok(style.includes("button.till-health-launcher[data-heart-tone='" + tone + "']"));
  }
  assert.match(collapsedRenderBlock(), /\(tone === 'warn' \|\| tone === 'bad'\) && <path className="till-health-glow" d=\{HEALTH_HEART_PATH\}/);
  assert.equal(collapsedRenderBlock().match(/d=\{HEALTH_HEART_PATH\}/g)?.length, 2);
  assert.match(style, /@media \(prefers-reduced-motion: no-preference\) and \(forced-colors: none\)\s*\{\s*\.till-health-glow\s*\{\s*animation: till-health-glow/);
  const frames = style.match(/@keyframes till-health-glow\s*\{([\s\S]*?)\n\}/)?.[1] ?? '';
  assert.match(frames, /opacity:/);
  assert.doesNotMatch(frames, /filter:|shadow:|width:|height:|transform:/);
});

test('Till health moves technical controls behind support and preserves their handlers', () => {
  assert.doesNotMatch(indicator + window, /\btitle=|hover:|group-hover:/);
  assert.match(indicator, /onClick=\{\(\) => void handleForceSync\(\)\} disabled=\{syncStatus\.syncInProgress\}/);
  assert.match(indicator, /onClick=\{\(\) => setShowFinancialPanel\(true\)\}/);
  assert.match(window, /onClick=\{onRecheck\}/);
  assert.match(window, /const fresh = await props\.onRefresh\(\)/);
  assert.match(indicator, /onRefresh=\{\(\) => loadSystemHealth\(\)\}/);
  assert.match(support, /onClick=\{\(\) => onOpenCopy\(/);
  assert.match(support, /onClick=\{\(\) => onIssueAction\(issue, action\)\}/);
  assert.match(indicator, /support=\{<TillHealthSupport/);
  assert.match(window, /supportOpen && props\.support/);
  assert.match(window, /primary \? 'pos-raised--yellow'/);
  assert.doesNotMatch(indicator, /handleRetryBlockedOrder|handleRemoveInvalidOrders|bridge\.sync\.removeInvalidOrders/);
});
