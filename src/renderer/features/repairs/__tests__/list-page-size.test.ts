import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it, vi } from 'vitest'

vi.mock('../../../../lib/ipc-adapter', () => ({ getBridge: () => ({}) }))
vi.mock('../../../../lib/event-bridge', () => ({ onEvent: () => undefined, offEvent: () => undefined }))

import { REPAIR_LIST_PAGE_SIZE } from '../RepairsView'

// Repair simulation #144 (03/12/2026): the desktop list asked for 100 repairs per page; the shared contract and the
// native transport accept 1..=50, so every list read failed (REPAIR_ONLINE_INPUT_INVALID, «Δεν ήταν δυνατή η
// φόρτωση των επισκευών»).
describe('desktop repair list page size', () => {
  const nativeTransport = readFileSync(resolve(__dirname, '../../../../../src-tauri/src/repair_transport.rs'), 'utf8')
  const sharedContract = readFileSync(resolve(__dirname, '../../../../../../shared/types/repair-pos.ts'), 'utf8')

  it('stays inside the native list bound', () => {
    const nativeMax = Number(nativeTransport.match(/\*limit == 0\s*\|\|\s*\*limit > (\d+)/)?.[1])
    expect(nativeMax).toBeGreaterThan(0)
    expect(REPAIR_LIST_PAGE_SIZE).toBeGreaterThanOrEqual(1)
    expect(REPAIR_LIST_PAGE_SIZE).toBeLessThanOrEqual(nativeMax)
  })

  it('stays inside the shared POS list contract', () => {
    const contractMax = Number(
      sharedContract.match(/posRepairListQuerySchema[\s\S]*?limit:\s*z\.coerce\.number\(\)\.int\(\)\.min\(1\)\.max\((\d+)\)/)?.[1],
    )
    expect(contractMax).toBeGreaterThan(0)
    expect(REPAIR_LIST_PAGE_SIZE).toBeLessThanOrEqual(contractMax)
  })
})
