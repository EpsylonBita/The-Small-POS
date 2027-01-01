import { expect, it } from 'vitest';
import { readFileSync } from 'node:fs';

const native = (file: string) => readFileSync('src-tauri/src/' + file + '.rs', 'utf8');

it('keeps repair replay authorized by the server completion list', () => {
  const policy = native('commands/modules').split('fn parse_authoritative_repair_access')[1].split('\n}')[0];
  expect(policy).toContain('finish_only');
});
it('restores the table and stay opening on old queued rows', () => {
  const queue = native('sync_queue');
  expect(queue).toContain('opened.or_else(|| parse_queue_timestamp(&item.created_at))');
  expect(queue).toContain('table_open || item.table_name == "room_checkins"');
});
it('uses the logo revision from settings and heartbeat in both print caches', () => {
  expect(native('terminal_helpers').includes('"logo_version"')).toBe(true);
  const heartbeat = native('sync').split('async fn send_terminal_heartbeat_with_sender')[1].split('heartbeat_logo')[0];
  expect(heartbeat).toContain('let terminal = &response["terminal"]');
  expect(heartbeat).toContain('terminal["organization_id"] == scope.organization_id');
  expect(heartbeat).not.toContain('response["organization_id"]');
  expect(heartbeat).toContain('if let Some(scope) = accepted_scope');
  expect(native('sync')).toContain('heartbeat_logo');
  expect(native('print').match(/logo_version/g)?.length).toBeGreaterThanOrEqual(3);
});

it('sends pending driver receipts without polling for new work', () => {
  const tick = native('delivery_dispatch').split('pub(crate) async fn run(')[1].split('fn returns_blocked')[0];
  expect(tick).toContain('settle_pending');
  expect(tick.indexOf('settle_pending')).toBeLessThan(tick.indexOf('self.poll_returns'));
});
it('keeps a purchased dispatch out of discovery after delivery ends', () => {
  const access = native('delivery_dispatch').split('fn dispatch_module(')[1].split('pub(crate) fn has_dispatch_module')[0];
  expect(access).toContain('"delivery"');
});
it('hides a new room order while guest billing is finishing', () => {
  const dashboard = readFileSync('src/renderer/components/OrderDashboard.tsx', 'utf8');
  expect(dashboard.includes("hasOrdersModule && !finishOnly.includes('guest_billing')")).toBe(true);
});
it('hides check-in on both paths when guest billing has ended', () => {
  const dashboard = readFileSync('src/renderer/components/OrderDashboard.tsx', 'utf8');
  const rooms = readFileSync('src/renderer/pages/verticals/hotel/RoomsView.tsx', 'utf8');
  expect(dashboard.includes("hasRoomsModule && !finishOnly.includes('guest_billing')")).toBe(true);
  expect(rooms.includes("!finishingRooms && !finishOnly.includes('guest_billing')")).toBe(true);
});
it('closes the new table picker when access ends without losing unpaid orders', () => {
  const dashboard = readFileSync('src/renderer/components/OrderDashboard.tsx', 'utf8');
  expect(dashboard.includes('isOpen={showTableSelector && hasTablesModule}')).toBe(true);
  expect(dashboard.includes('tablesModuleAvailable: hasTablesModule')).toBe(true);
});
it('reads finishing checks from scoped snapshots without a tab request', () => {
  const branch = native('commands/branch_data');
  expect(branch).toContain('FROM table_session_snapshots_v1');
  expect(branch).not.toContain('/api/pos/table-sessions?status=active');
});
it('sends the queued time if a legacy order has no other opening', () => {
  const request = native('sync_queue').split('fn prepare_order_request(')[1].split('let local_order_remote_id')[0];
  expect(request).toContain('parse_queue_timestamp(&item.created_at)');
});
it('uses the native sale queue for a missing order that other work still needs', () => {
  const rebuild = native('sync').split('fn requeue_missing_parent_order_insert_rows(')[1].split('\n}')[0];
  expect(rebuild).toMatch(/sync_queue::enqueue_payload_item\(\s*conn,\s*"orders",\s*&order_id,\s*"INSERT"/);
});
