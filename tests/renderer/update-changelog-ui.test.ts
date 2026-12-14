import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const releaseNotesPath = path.join(projectRoot, 'src', 'renderer', 'utils', 'release-notes.ts');
const updateDialogPath = path.join(projectRoot, 'src', 'renderer', 'components', 'UpdateDialog.tsx');
const updateNotificationPath = path.join(
  projectRoot,
  'src',
  'renderer',
  'components',
  'updates',
  'UpdateNotification.tsx',
);
const updateProgressPath = path.join(
  projectRoot,
  'src',
  'renderer',
  'components',
  'updates',
  'UpdateProgressModal.tsx',
);
const updateToastPath = path.join(
  projectRoot,
  'src',
  'renderer',
  'components',
  'updates',
  'UpdateToast.tsx',
);

test('update release notes render markdown changelogs safely', () => {
  const source = readFileSync(releaseNotesPath, 'utf8');

  assert.match(source, /export function releaseNotesMarkdownToHtml/);
  assert.match(source, /const SAFE_RELEASE_NOTE_TAGS = \[/);
  assert.match(source, /'code'/);
  assert.match(source, /DOMPurify\.sanitize\(html/);
  assert.match(source, /releaseNotesLooksLikeHtml\(trimmed\)\s*\?\s*trimmed\s*:\s*releaseNotesMarkdownToHtml\(trimmed\)/);
  assert.match(source, /const trimmed = selectReleaseNotesForLanguage\(releaseNotes\.trim\(\), language\)/);
  assert.ok(source.includes('const heading = /^(#{1,4})\\s+(.+)$/.exec(line);'));
  assert.ok(source.includes('const unordered = /^[-*]\\s+(.+)$/.exec(line);'));
  assert.match(source, /ALLOWED_ATTR: \[\]/);
});

test('update dialog and notification share the release notes renderer', () => {
  const dialogSource = readFileSync(updateDialogPath, 'utf8');
  const notificationSource = readFileSync(updateNotificationPath, 'utf8');

  // Both surfaces pass the till's i18n language, so a multilingual changelog
  // section shows only the block written in that language.
  assert.match(dialogSource, /import \{ getReleaseNotesHtml \} from '\.\.\/utils\/release-notes'/);
  assert.match(dialogSource, /const \{ t, language \} = useI18n\(\);/);
  assert.match(dialogSource, /const releaseNotes = getReleaseNotesHtml\(updateInfo\?\.releaseNotes, language\)/);
  assert.match(dialogSource, /__html: releaseNotes/);
  assert.doesNotMatch(dialogSource, /DOMPurify\.sanitize/);

  assert.match(notificationSource, /import \{ getReleaseNotesHtml \} from '\.\.\/\.\.\/utils\/release-notes'/);
  assert.match(notificationSource, /const \{ t, language \} = useI18n\(\);/);
  assert.match(notificationSource, /getReleaseNotesHtml\(updateInfo\.releaseNotes, language\)/);
  assert.match(notificationSource, /__html: releaseNotesHtml/);
  assert.doesNotMatch(notificationSource, /DOMPurify\.sanitize/);
});

test('update dialog keeps update states on the POS palette without hover-only controls', () => {
  const source = readFileSync(updateDialogPath, 'utf8');

  assert.doesNotMatch(source, /hover:/);
  assert.doesNotMatch(source, /cyan-/);
  assert.doesNotMatch(source, /blue-/);
  assert.match(source, /border-4 border-amber-400 border-t-transparent/);
  assert.match(source, /text-amber-300/);
  assert.match(source, /h-full bg-amber-400/);
  assert.match(source, /bg-\(--pos-s-yellow\)/);
  assert.match(source, /active:bg-yellow-500/);
  assert.match(source, /onClick=\{handleClose\}\s+className="pos-solid-btn pos-solid-btn--md pos-solid-btn--wrap/);
  assert.doesNotMatch(source, /bg-gray-600|active:bg-gray-700/);
  assert.match(source, /rounded-2xl/);
  assert.match(source, /focus-visible:ring-\(--pos-s-fg\)/);
});

test('secondary update surfaces use amber glass styling instead of cyan alerts', () => {
  const notificationSource = readFileSync(updateNotificationPath, 'utf8');
  const progressSource = readFileSync(updateProgressPath, 'utf8');
  const toastSource = readFileSync(updateToastPath, 'utf8');

  for (const source of [notificationSource, progressSource, toastSource]) {
    assert.doesNotMatch(source, /cyan-/);
    assert.doesNotMatch(source, /hover:/);
  }

  assert.match(notificationSource, /text-amber-300/);
  assert.match(progressSource, /h-full bg-amber-400/);
  // The update toast is a SOLID YELLOW surface with black lettering (founder
  // spec 2026-08-18) — the old dark glass with amber-on-dark text read as
  // orange and washed out on the till.
  assert.match(toastSource, /bg-amber-300/);
  assert.match(toastSource, /text-zinc-950/);
  assert.match(toastSource, /border-\(--pos-s-border\)/);
  assert.doesNotMatch(toastSource, /bg-zinc-950/);
  assert.doesNotMatch(toastSource, /text-white/);
  assert.match(toastSource, /active:scale-\[0\.98\]/);
  assert.match(toastSource, /focus-visible:ring-\(--pos-s-fg\)/);
  assert.match(toastSource, /e\.preventDefault\(\)/);
});
