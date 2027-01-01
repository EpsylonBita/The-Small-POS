import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { buildTableSessionOpenPayload } from '../tableOrderFlow';

describe('the opening sent after a connection loss', () => {
  it('uses the saved order time when reopening a check and stamps a new check once', () => {
    const input = { table: { id: 'table' }, orderId: 'local' };
    const opened = buildTableSessionOpenPayload(input);
    expect(opened.created_at).toMatch(/Z$/);
    const repaired = buildTableSessionOpenPayload({ ...input, orderData: { createdAt: '2026-06-12T18:22:33+02:00' } });
    expect(repaired.created_at).toBe('2026-06-12T16:22:33.000Z');
    expect(repaired).not.toHaveProperty('createdAt');
  });

  const native = (file: string) => readFileSync('src-tauri/src/' + file + '.rs', 'utf8');
  it('includes the original time on both order creation paths', () => {
    const direct = native('sync').split('async fn sync_order_batch_via_direct_api')[1].split('match api::fetch_from_admin_detailed')[0];
    expect(direct).toContain('"created_at"');
    const queued = native('sync_queue').split('fn build_order_insert_body')[1].split('\n}')[0];
    expect(queued).toContain('"created_at"');
  });
  it('retains check-in time through native capture and replay', () => {
    expect(native('commands/offline_mutations').split('fn capture_room_checkin')[1].split('\n}')[0]).toContain('"createdAt"');
    expect(native('sync_queue').split('fn prepare_room_checkin_request')[1].split('\n}')[0]).toContain('"createdAt"');
  });
});
