import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';

const projectRoot = process.cwd();
const dashboardPath = path.join(
  projectRoot,
  'src',
  'renderer',
  'components',
  'dashboards',
  'ProductDashboard.tsx',
);

test('ProductDashboard uses on-palette touch controls without hover styling', () => {
  const source = readFileSync(dashboardPath, 'utf8');

  assert.match(source, /text-yellow-300/);
  assert.match(source, /text-yellow-700/);
  // Retail simulation (02/12): the dashboard's own product-lookup buttons are gone; a retail sale starts in the
  // shared retail order flow (scanner and catalogue), which keeps its own touch controls and tests.
  assert.match(source, /<OrderFlow forceRetailMode showRetailScan showFab=\{false\} restoreDraftOnMount=\{false\} \/>/);
  assert.doesNotMatch(source, /hover:/);
  assert.doesNotMatch(source, /bg-blue-|text-blue-|border-blue-|ring-blue-/);
  assert.doesNotMatch(source, /[Ââð�]/);
});
