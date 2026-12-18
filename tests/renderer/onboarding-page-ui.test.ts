import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const source = readFileSync(
  path.join(projectRoot, 'src', 'renderer', 'pages', 'OnboardingPage.tsx'),
  'utf8',
);

const styles = readFileSync(path.join(projectRoot, 'src', 'renderer', 'pages', 'OnboardingPage.css'), 'utf8');

test('the native clipboard commands cannot read stale pairing codes or cache new ones in SQLite', () => {
  const commands = readFileSync(path.join(projectRoot, 'src-tauri', 'src', 'commands', 'system_ui.rs'), 'utf8');
  assert.doesNotMatch(commands, /clipboard_fallback_text/);
  for (const method of ['clipboard_read_text', 'clipboard_write_text']) {
    const handler = commands.split('pub async fn ' + method + '(')[1]?.split('\n}')[0];
    assert.ok(handler, 'expected the native ' + method + ' handler');
    assert.doesNotMatch(handler, /DbState|read_local_json|write_local_json/);
    assert.match(handler, /run_blocking_command|spawn_blocking/);
  }
});

test('OnboardingPage uses touch-first yellow setup styling without mojibake', () => {
  assert.match(styles, /\.setup-choice\[aria-pressed="true"\]/);
  assert.match(styles, /button:focus-visible[^}]+var\(--setup-yellow\)/);
  assert.match(styles, /\.setup-field:focus-within[^}]+var\(--setup-yellow\)/);
  assert.match(styles, /\.setup-submit\s*\{[^}]+background: var\(--setup-yellow\)/);
  assert.match(styles, /\.setup-choice\s*\{[^}]+min-height: clamp\(84px/);
  assert.match(styles, /grid-template-columns: repeat\(3, minmax\(0, 1fr\)\)/);
  assert.doesNotMatch(styles, /:hover|hover: hover/);
  assert.match(styles, /@media \(prefers-reduced-motion: no-preference\)/);
  assert.match(styles, /\.setup-code\s*\{[^}]+-webkit-text-security: disc/);
  assert.match(source, /React\.lazy\(.*RecoveryPanel/);
  assert.match(source, /name: 'Français'/);
  assert.match(source, /useReducedMotion/);
  assert.match(source, /aria-expanded=\{recoveryOpen\}/);
  assert.match(source, /htmlFor="onboarding-connection-code"/);
  assert.doesNotMatch(source, /animate-spin|animate-pulse|backdrop-blur/);
  assert.doesNotMatch(source, /hover:/);
  assert.doesNotMatch(source, /bg-blue-|text-blue-|border-blue-|ring-blue-|focus:ring-blue/);
  assert.doesNotMatch(source, /FranÃ|Â|â|ð|�/);
});

test('OnboardingPage scroll container stays reachable when content overflows the viewport', () => {
  // Regression: after a factory reset the setup card + RecoveryPanel are taller
  // than short POS windows. The root used `justify-center` with no scroll, so the
  // header + first language options were clipped ABOVE the top edge and could not
  // be scrolled into view. The root must be a real scroll container.
  const rootMatch = source.match(/className="[^"]*flex h-full min-h-0 flex-col items-center[^"]*"/);
  assert.ok(rootMatch, 'expected the onboarding root container className to be present');
  const rootClass = rootMatch![0];

  // The root must scroll vertically...
  assert.match(rootClass, /overflow-y-auto/);
  // ...and must NOT use flex `justify-center` on the scroll container, because that
  // "unsafe" alignment clips overflow above the scroll origin and makes it unreachable.
  assert.doesNotMatch(rootClass, /justify-center/);
  // ...and must carry a deliberate scrollbar treatment so the native WebView2/Win95
  // rail (chunky track + arrow buttons) never shows on the onboarding shell.
  assert.match(rootClass, /modern-scrollbar|scrollbar-hide/);

  // Vertical centering (when content fits) is preserved with auto block-margins,
  // which collapse to 0 on overflow instead of pushing content out of reach.
  assert.match(source, /my-auto/);
});
