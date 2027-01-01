import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { shouldResolveModulesForTerminalSettingsEvent } from '../../src/renderer/contexts/module-context';

const projectRoot = process.cwd();
const moduleContextPath = path.join(projectRoot, 'src', 'renderer', 'contexts', 'module-context.tsx');
const posModulesPath = path.join(projectRoot, 'src', 'shared', 'constants', 'pos-modules.ts');

test('module context only fully resolves modules for terminal identity setting changes', () => {
  assert.equal(
    shouldResolveModulesForTerminalSettingsEvent({ updated: ['receipt.currency', 'printer.ip'] }),
    false,
  );
  assert.equal(
    shouldResolveModulesForTerminalSettingsEvent({ key: 'terminal.admin_dashboard_url' }),
    true,
  );
  assert.equal(
    shouldResolveModulesForTerminalSettingsEvent({ updated: ['terminal.pos_api_key'] }),
    true,
  );
});

test('module context keeps routine syncs from putting navigation back into loading state', () => {
  const source = readFileSync(moduleContextPath, 'utf8');

  assert.match(source, /resolveModules\(\{ showLoading: false \}\)/);
  assert.match(source, /syncModulesFromAdmin\(\{ reportSyncing: false \}\)/);
  assert.match(source, /Terminal settings updated, syncing modules without navigation reload/);
});

test('module context treats settings as a shell feature, not a synced module', () => {
  const source = readFileSync(moduleContextPath, 'utf8');
  const posModulesSource = readFileSync(posModulesPath, 'utf8');

  assert.match(source, /Settings is a shell feature opened through ConnectionSettingsModal/);
  assert.match(source, /isModuleExcludedFromPos/);
  assert.match(posModulesSource, /POS_EXCLUDED_MODULES[\s\S]*'settings'/);
});

test('only a successful heartbeat signals a module deadline and only a fresh list carries it', () => {
  const modules = readFileSync('src-tauri/src/commands/modules.rs', 'utf8');
  const sync = readFileSync('src-tauri/src/sync.rs', 'utf8');
  const bridge = readFileSync('src/lib/event-bridge.ts', 'utf8');
  assert.ok(sync.includes('if response["success"] == true {\n        let _ = crate::main_thread::emit("terminal_heartbeat_sent", ());'));
  assert.ok(bridge.includes("'terminal_heartbeat_sent': 'terminal:heartbeat-sent'"));
  assert.ok(modules.includes('"next_change_in_seconds":'));
  assert.ok(!modules.slice(modules.indexOf('let cache_payload ='), modules.indexOf('let _ = crate::write_module_cache')).includes('next_change_in_seconds'));
});
