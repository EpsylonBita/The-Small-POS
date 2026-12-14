import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const source = readFileSync(
  path.join(projectRoot, 'src', 'renderer', 'pages', 'AboutPage.tsx'),
  'utf8',
);

test('AboutPage uses palette-safe touch controls and no hover styling', () => {
  assert.match(source, /text-yellow-300/);
  assert.match(source, /text-yellow-700/);
  assert.match(source, /border-yellow-400/);
  assert.match(source, /data-page-part="panel" className="pos-card/);
  assert.match(source, /onClick=\{handleCopy\}\s+disabled=\{!about\}\s+className="pos-solid-btn pos-solid-btn--md pos-solid-btn--primary"/);
  assert.doesNotMatch(source, /bg-black text-white/);
  assert.doesNotMatch(source, /hover:/);
  assert.doesNotMatch(source, /bg-blue-|text-blue-|border-blue-|ring-blue-/);
});
