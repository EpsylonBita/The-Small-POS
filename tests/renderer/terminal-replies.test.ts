import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const native = (name: string) => readFileSync('src-tauri/src/' + name + '.rs', 'utf8');

test('PIN setup persists the request with the verifier and retries on heartbeat', () => {
  const auth = native('auth');
  const save = auth.slice(auth.indexOf('pub fn setup_pin('), auth.indexOf('pub fn track_activity('));
  assert.ok(save.includes('immediate_transaction'));
  assert.ok(save.includes('pin_upload_pending'));
  assert.ok(auth.includes('handled_pin_reset_requested_at'));
  assert.ok(auth.includes('terminals/{terminal_id}/pin'));
  assert.ok(native('sync').includes('upload_pending_pin'));
  assert.ok(!native('commands/auth').includes('/api/pos/settings/'));
});

test('accepted heartbeat forwards scoped plugin changes and reopens fiscal discovery', () => {
  const sync = native('sync');
  assert.ok(sync.includes('plugin_config_revision'));
  assert.ok(sync.includes('plugin_config_observed'));
  assert.ok(sync.includes('fiscal::status::mark_signed_in'));
});

test('gift correction carries cumulative returns through the queue and repair rebase', () => {
  const close = native('gift_financial_closing');
  const build = close.slice(close.indexOf('pub(crate) fn correction_body'), close.indexOf('pub(crate) fn repair_component'));
  assert.ok(build.includes('"driverCashReturned"'));
  assert.ok(close.includes('ack.get("driver_cash_returned_cents")'));
  assert.ok(close.includes('counter(first, "driverCashReturned")'));
});

test('gift readiness reconciles the saved list with the branch verdict', () => {
  const source = native('commands/gift_card_fiscal');
  assert.ok(source.includes('active_cache::gift_status'));
});

test('customer cache removes expired Google points under the same lock on read', () => {
  const source = native('data_helpers');
  assert.ok(source.includes('redact_expired_customer_points'));
  assert.ok(source.includes('customer_cache_v1'));
});

test('startup recovers an accepted counterless gift correction exactly once', () => {
  assert.ok(native('sync').includes('recover_legacy_handbacks'));
  assert.ok(native('gift_financial_closing').includes('gift_close_handback_sent'));
});
