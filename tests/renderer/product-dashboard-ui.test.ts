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

test('retail uses the shared tab workspace without a second sales summary', () => {
  const source = readFileSync(dashboardPath, 'utf8');
  assert.match(source, /<OrderWorkspace category="product"/);
  assert.doesNotMatch(source, /DashboardCard|useSystemClock|recentTransactions|retailDashboard/);
});
