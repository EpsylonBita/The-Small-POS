import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';

test('POS checkout rejects stale sources and mismatched manifests before a build', (t) => {
  // A short local path also works in Windows sandboxes that redirect %TEMP%.
  const cache = join(process.cwd(), '.cache');
  mkdirSync(cache, { recursive: true });
  const cwd = mkdtempSync(join(cache, 'pos-version-'));
  t.after(() => rmSync(cwd, { recursive: true, force: true }));
  const desktop = join(cwd, 'pos-tauri');
  const script = join(desktop, 'scripts/check-version-baseline.mjs');
  const env: NodeJS.ProcessEnv = { ...process.env, GITHUB_REF_NAME: 'master', POS_TEST_TAG: 'v1.4.168' };
  // Hooks and nested Git invocations must never resolve to the developer's index.
  for (const key of Object.keys(env)) if (key.startsWith('GIT_')) delete env[key];
  const git = (...args: string[]) => execFileSync('git', [
    '-c', 'user.name=POS Fixture', '-c', 'user.email=fixture@example.invalid',
    '-c', 'commit.gpgsign=false', '-c', 'core.hooksPath=no-hooks', ...args,
  ], { cwd, env, windowsHide: true, encoding: 'utf8', stdio: 'pipe' }).trim();
  // Inject an isolated public API fixture into the child without network access.
  const fixture = join(cwd, 'release.mjs');
  writeFileSync(fixture, [
    'globalThis.fetch = async (url) => {',
    "  if (url !== 'https://api.github.com/repos/EpsylonBita/The-Small-POS/releases/latest') throw Error('Wrong release repo');",
    "  return Response.json({tag_name: process.env.POS_TEST_TAG || 'v1.4.168'});",
    '};',
  ].join('\n'));
  const run = (...args: string[]) => spawnSync(process.execPath, ['--import', './release.mjs', script, ...args], {
    cwd, env, windowsHide: true, encoding: 'utf8',
  });
  const manifests = (version: string) => {
    const write = (file: string, body: string) => writeFileSync(join(desktop, file), body);
    write('package.json', JSON.stringify({version}));
    write('package-lock.json', JSON.stringify({version, packages: {'': {version}}}));
    write('src-tauri/tauri.conf.json', JSON.stringify({version}));
    write('src-tauri/Cargo.toml', '[package]\nname = "the-small-pos"\nversion = "' + version + '"\n');
    write('src-tauri/Cargo.lock', 'version = 4\n[[package]]\nname = "the-small-pos"\nversion = "' + version + '"\n');
  };
  mkdirSync(join(desktop, 'scripts'), {recursive: true});
  mkdirSync(join(desktop, 'src-tauri'));
  copyFileSync('scripts/check-version-baseline.mjs', script);
  git('init', '-b', 'master');
  git('remote', 'add', 'origin', cwd);
  manifests('1.4.126');
  git('add', '.');
  git('commit', '-m', 'legacy');
  assert.match(run().stderr, /predates minimum/);
  manifests('1.4.168');
  assert.match(run().stderr, /Wrong base/);
  git('add', '.');
  git('commit', '-m', 'current');
  assert.equal(run().status, 0);
  // Like pre-commit in a linked checkout, the caller points Git at the
  // administrative directory and may supply a separate, root-relative index.
  env.GIT_DIR = join(cwd, '.git');
  env.GIT_INDEX_FILE = '.git/fixture-index';
  git('read-tree', 'HEAD');
  assert.equal(run('--staged').status, 0);
  git('read-tree', 'HEAD~1');
  assert.match(run('--staged').stderr, /predates minimum/);
  delete env.GIT_DIR;
  delete env.GIT_INDEX_FILE;
  const nested = join(cwd, 'old', 'pos-tauri', 'scripts');
  mkdirSync(nested, { recursive: true });
  const copy = join(nested, 'check-version-baseline.mjs');
  copyFileSync(script, copy);
  const oldCopy = spawnSync(process.execPath, [copy], { cwd, env, windowsHide: true, encoding: 'utf8' });
  assert.match(oldCopy.stderr, /Nested POS copy/);
  assert.match(run('--remote').stderr, /git fetch/);
  git('update-ref', 'refs/remotes/origin/master', 'HEAD');
  assert.equal(run('--remote').status, 0);
  assert.equal(run('--release').status, 0);
  env.POS_TEST_TAG = 'v1.4.169';
  assert.match(run('--remote').stderr, /The-Small-POS 1.4.169/);
  env.POS_TEST_TAG = 'v1.4.168';
  manifests('1.4.169');
  assert.equal(run().status, 0);
  writeFileSync(join(desktop, 'src-tauri/tauri.conf.json'), '{"version":"1.4.126"}');
  assert.match(run().stderr, /tauri.conf.json/);
  git('add', '.');
  manifests('1.4.169');
  assert.match(run('--staged').stderr, /tauri.conf.json/);
  git('add', '.');
  git('commit', '-m', 'next');
  git('update-ref', 'refs/remotes/origin/master', 'HEAD');
  git('switch', '--detach', 'HEAD~1');
  assert.match(run().stderr, /Stale checkout/);
  assert.match(run('--remote').stderr, /does not include/);
  assert.match(run('--release').stderr, /differs from live/);
});
