import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

test('account changes reach an open window and the local status read without a health probe clearing them', () => {
  const native = readFileSync('src-tauri/src/api.rs', 'utf8');
  const sync = readFileSync('src-tauri/src/sync.rs', 'utf8');
  const queue = readFileSync('src-tauri/src/sync_queue.rs', 'utf8');
  const bridge = readFileSync('src/lib/event-bridge.ts', 'utf8');
  assert.ok(native.includes('"business_account_changed"'));
  assert.ok(bridge.includes("'business_account_changed': 'business-account-changed'"));
  assert.ok(sync.includes('"businessAccount": api::business_account()'));
  assert.ok(queue.includes('crate::api::observe_account_reply('));
  const probe = native.slice(native.indexOf('async fn health_get('), native.indexOf('async fn fetch_candidate_terminal_settings('));
  assert.ok(!probe.includes('observe_account_reply'));
});

for (const [file, handler] of [
  ['commands/modules', 'fetch_bound_repair_access'],
  ['repair_transport', 'send_repair_attachment_content_request'],
  ['sync_queue', 'fetch_reservation_server_row'],
  ['sync_queue', 'fetch_server_record'],
]) {
  test(`${handler} observes typed denials before discarding the error response`, () => {
    const native = readFileSync(`src-tauri/src/${file}.rs`, 'utf8');
    const start = native.indexOf(`async fn ${handler}(`);
    assert.ok(start >= 0);
    const body = native.slice(start, native.indexOf('\n}', start));
    const observe = body.indexOf('observe_account_response(&mut response).await');
    assert.ok(observe > body.indexOf('.send()') && observe < body.indexOf('response.status()'));
  });
}
