// Dependency-free: safe before npm ci, from a linked worktree and from build.rs.
// Development and CI only. Never invoked by a running till.
import { execFileSync } from 'node:child_process';
import { readFileSync, realpathSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const desktop = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const floor = '1.4.168';

function parts(value) {
  if (!/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.test(value)) {
    throw new Error('Invalid POS application version ' + JSON.stringify(value));
  }
  return value.split('.').map(BigInt);
}

function older(a, b) {
  const left = parts(a);
  const right = parts(b);
  const firstDifference = left.findIndex((n, i) => n !== right[i]);
  return firstDifference >= 0 && left[firstDifference] < right[firstDifference];
}

// Hooks can export GIT_DIR without GIT_WORK_TREE. After changing cwd to
// desktop, Git would then mistake pos-tauri itself for the checkout root.
// Discover the repository from the script and keep the hook's exact index,
// including the alternate index Git uses for a path-limited commit.
const gitEnv = { ...process.env };
for (const key of ['GIT_DIR', 'GIT_WORK_TREE', 'GIT_COMMON_DIR', 'GIT_PREFIX']) {
  delete gitEnv[key];
}
if (gitEnv.GIT_INDEX_FILE) gitEnv.GIT_INDEX_FILE = resolve(gitEnv.GIT_INDEX_FILE);

function git(...args) {
  return execFileSync('git', args, {
    cwd: desktop, env: gitEnv, windowsHide: true, encoding: 'utf8', timeout: 30000,
    stdio: ['ignore', 'pipe', 'pipe'],
  }).trim();
}

function application(read) {
  const version = JSON.parse(read('package.json')).version;
  parts(version);
  const lock = JSON.parse(read('package-lock.json'));
  const cargo = read('src-tauri/Cargo.toml').split(/^\[/m).find(s => s.startsWith('package]'));
  const crates = read('src-tauri/Cargo.lock').split(/^\[\[package\]\]/m);
  const native = crates.filter(s => /^name\s*=\s*"the-small-pos"\s*$/m.test(s));
  const rustVersion = s => s?.match(/^version\s*=\s*"([^"]+)"/m)?.[1];
  const sources = {
    'package-lock.json': lock.version,
    'package-lock.json packages[""]': lock.packages?.['']?.version,
    'src-tauri/tauri.conf.json': JSON.parse(read('src-tauri/tauri.conf.json')).version,
    'src-tauri/Cargo.toml': rustVersion(cargo),
    'src-tauri/Cargo.lock': native.length === 1 ? rustVersion(native[0]) : undefined,
  };
  for (const [file, v] of Object.entries(sources)) {
    if (v !== version) throw new Error(file + ' is ' + (v ?? 'missing') + ', expected ' + version);
  }
  if (older(version, floor)) throw new Error('POS ' + version + ' predates minimum ' + floor);
  return version;
}

// Only explicit developer preflight and release checks contact GitHub. The
// private source repository has an unrelated historical "latest" release.
async function publishedVersion() {
  const url = 'https://api.github.com/repos/EpsylonBita/The-Small-POS/releases/latest';
  const response = await fetch(url, {
    headers: { Accept: 'application/vnd.github+json' },
    signal: AbortSignal.timeout(20000),
    redirect: 'error',
  });
  if (!response.ok) throw new Error('Cannot confirm The-Small-POS release (HTTP ' + response.status + ')');
  const info = await response.json();
  if (info.draft || info.prerelease || !info.tag_name?.startsWith('v')) {
    throw new Error('Expected a stable The-Small-POS release tag');
  }
  const version = info.tag_name.slice(1);
  parts(version);
  return version;
}

async function check() {
  const remote = process.argv.includes('--remote');
  const release = process.argv.includes('--release');
  const staged = process.argv.includes('--staged');
  const root = realpathSync(git('rev-parse', '--show-toplevel'));
  const app = realpathSync(desktop);
  // The public source mirror has package.json at its root.
  const prefix = relative(root, app) === '' ? '' : 'pos-tauri/';
  if (prefix && relative(realpathSync(join(root, 'pos-tauri')), app) !== '') {
    throw new Error('Nested POS copy outside the active checkout');
  }
  const read = f => staged ? git('show', ':' + prefix + f) : readFileSync(join(app, f), 'utf8');
  const version = application(read);
  const versionAt = ref => JSON.parse(git('show', ref + ':' + prefix + 'package.json')).version;
  const head = git('rev-parse', 'HEAD');
  const branch = git('rev-parse', '--abbrev-ref', 'HEAD');
  const current = versionAt(head);
  if (older(current, floor) || older(version, current)) {
    throw new Error('Wrong base or version rollback. HEAD ' + current + ', files ' + version);
  }

  const tracking = 'refs/remotes/origin/master';
  const base = git('for-each-ref', '--format=%(objectname)', tracking);
  if (release) {
    const source = process.env.GITHUB_REF_NAME === 'main' ? 'main' : 'master';
    const live = git('ls-remote', '--exit-code', 'origin', 'refs/heads/' + source).split(/\s/)[0];
    if (live !== head) throw new Error('Release checkout differs from live ' + source);
  } else if (remote) {
    const live = git('ls-remote', '--exit-code', 'origin', 'refs/heads/master').split(/\s/)[0];
    if (!base || live !== base) throw new Error('Run git fetch origin master and recheck the checkout');
    // A bumped version string alone cannot make a stale checkout current.
    try {
      git('merge-base', '--is-ancestor', base, head);
    } catch (error) {
      if (error.status !== 1) throw error;
      throw new Error('HEAD does not include the current origin/master. Preserve local work before updating.');
    }
  }
  let baseline = release ? current : 'no local origin/master';
  if (base) {
    baseline = versionAt(base);
    if (older(version, baseline) || older(current, baseline)) {
      throw new Error('Stale checkout. HEAD ' + current + ', files ' + version + ', origin/master ' + baseline);
    }
  }
  if (remote || release) {
    const published = await publishedVersion();
    if (older(version, published) || older(current, published)) {
      throw new Error('Stale POS. HEAD ' + current + ', files ' + version + ', The-Small-POS ' + published);
    }
    baseline += ' | published The-Small-POS ' + published;
  }
  console.log('POS ' + version + ' | ' + app + ' | ' + branch + ' ' + head.slice(0, 12) +
    ' | ' + (remote || release ? 'live' : 'local') + ' baseline ' + baseline);
}

try {
  await check();
} catch (error) {
  console.error('POS checkout check failed in ' + desktop + '. ' + error.message);
  process.exitCode = 1;
}
