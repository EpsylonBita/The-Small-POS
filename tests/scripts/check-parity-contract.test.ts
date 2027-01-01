import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { pathToFileURL } from 'node:url';

// Import the script from its real location even when this test is bundled.
const script = pathToFileURL(path.resolve('scripts/check-parity-contract.mjs'));
const { collectInvokedChannels } = await import(script.href);

test('IPC scanner recognizes typed calls and ignores comments, strings and dynamic names', () => {
  const channels = collectInvokedChannels('sample.tsx', `
    // invoke('comment')
    const example = "invoke('string')";
    invoke<boolean>('one');
    this.invokeFn<Map<string, Array<number>>>(
      'two',
    );
    bridge.invoke('three');
    invoke(dynamicName);
    reinvoke('unrelated');
  `);
  assert.deepEqual([...channels], ['one', 'two', 'three']);
});

test('named queue and repair calls participate in the IPC contract', () => {
  function scan(file: string) {
    return collectInvokedChannels(file, readFileSync(path.resolve('src/renderer/services', file), 'utf8'));
  }
  const queue = scan('SyncQueueBridge.ts');
  assert.ok(queue.has('sync_queue_enqueue_table_batch'));
  assert.ok(queue.has('sync_queue_list_conflicts'));
  const adapter = readFileSync(path.resolve('src/lib/ipc-adapter.ts'), 'utf8');
  assert.ok(collectInvokedChannels('ipc-adapter.ts', adapter).has('repairs_money_request'));
  const service = readFileSync(path.resolve('src/renderer/services/RepairMoneyApiService.ts'), 'utf8');
  assert.match(service, /this\.bridge\.repairs\.moneyRequest\(/);
  // Native settlement invalidates an incomplete projection in the receipt transaction.
  const transport = readFileSync(path.resolve('src-tauri/src/repair_transport.rs'), 'utf8');
  assert.match(transport, /fn settle_money_reply\b[\s\S]*?crate::zreport::invalidate_repair_projection_locked\(/);
  assert.ok(!scan('RepairMoneyApiService.ts').has('repair_reporting_projection_invalidate'));
});
