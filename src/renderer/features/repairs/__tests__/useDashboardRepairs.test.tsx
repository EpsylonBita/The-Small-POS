import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { emitCompatEvent } from '../../../../lib/event-bridge'
import { clearRepairShiftActor, setRepairShiftActorSession } from '../shift-actor'
import { useDashboardRepairs } from '../useDashboardRepairs'
import { groupRepairCards, isRepairSettlementOrder } from '../../../../../../shared/types/repair-board'

const bridge = vi.hoisted(() => ({
  repairs: { ensureRight: vi.fn(), list: vi.fn() },
  modules: { fetchFromAdmin: vi.fn() },
}))
vi.mock('../../../../lib/ipc-adapter', () => ({ getBridge: () => bridge }))
vi.mock('../../../lib/secure-session-cache', () => ({ getSecureSessionSync: () => null }))

const { ensureRight, list } = bridge.repairs
const shift = (sessionId: string) => setRepairShiftActorSession({
  sessionId, staffId: 'staff-' + sessionId, organizationId: 'org', branchId: 'branch', terminalId: 'till',
})
const row = (number: number, version = 1) => ({
  id: 'repair-' + number, displayNumber: 'R-ATH-26-' + String(number).padStart(6, '0'),
  aliases: [], safeDeviceLabel: 'Samsung Galaxy A54', status: 'diagnosing',
  optimisticVersion: version, updatedAt: '2026-12-21T10:00:00.000Z',
})
const page = (repairs = [row(1028)], scopeToken = 'scope-A') => ({
  scopeToken, repairs, pagination: { count: repairs.length },
})

beforeEach(() => {
  vi.resetAllMocks()
  ensureRight.mockResolvedValue('held')
  list.mockResolvedValue(page())
  shift('A')
})

afterEach(() => {
  cleanup()
  clearRepairShiftActor()
})

it('reads with the existing shift right and requests a grant only on explicit openAccess', async () => {
  list.mockRejectedValueOnce(new Error('REPAIR_PERMISSION_DENIED'))
  const { result } = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(result.current.openAccess).toBeTypeOf('function'))
  expect(result.current.rows).toEqual([])
  expect(ensureRight).not.toHaveBeenCalled()
  expect(list).toHaveBeenCalledExactlyOnceWith({
    staffSessionId: 'A', limit: 50, offset: 0, status: null, search: null, board: true,
  })
  await act(async () => { result.current.openAccess?.() })
  expect(ensureRight).toHaveBeenCalledExactlyOnceWith({ opened: true })
  expect(ensureRight.mock.invocationCallOrder[0]).toBeLessThan(list.mock.invocationCallOrder[1])
  expect(bridge.modules.fetchFromAdmin).not.toHaveBeenCalled()
  expect(result.current.openAccess).toBeUndefined()
  expect(result.current.rows).toEqual([{
    id: 'repair-1028', reference: '#1028', device: 'Samsung Galaxy A54',
    status: 'diagnosing', version: 1, updatedAt: '2026-12-21T10:00:00.000Z',
  }])
})

it('clears the last shift immediately and discards its late refresh even after the new list arrived', async () => {
  const { result } = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(result.current.rows[0]?.reference).toBe('#1028'))
  let oldResponse!: (data: ReturnType<typeof page>) => void
  let newResponse!: (data: ReturnType<typeof page>) => void
  list.mockImplementationOnce(() => new Promise(resolve => { oldResponse = resolve }))
    .mockImplementationOnce(() => new Promise(resolve => { newResponse = resolve }))
  act(() => emitCompatEvent('repairs:cache-changed', { reason: 'authoritative_command' }))
  act(() => shift('B'))
  expect(result.current.rows).toEqual([])
  expect(list).toHaveBeenLastCalledWith(expect.objectContaining({ staffSessionId: 'B' }))
  await act(async () => { newResponse(page([row(1029)], 'scope-B')) })
  await act(async () => { oldResponse(page([row(1028, 2)])) })
  expect(result.current.rows.map(card => card.reference)).toEqual(['#1029'])
  act(() => clearRepairShiftActor())
  expect(result.current.rows).toEqual([])
  expect(list).toHaveBeenCalledTimes(3)
  expect(ensureRight).not.toHaveBeenCalled()
})

it('ignores read-through events, clears on revocation and stops all reads when disabled', async () => {
  const { result, rerender } = renderHook(enabled => useDashboardRepairs(enabled), { initialProps: true })
  await waitFor(() => expect(result.current.rows).toHaveLength(1))
  act(() => emitCompatEvent('repairs:cache-changed', { reason: 'authoritative_read' }))
  act(() => emitCompatEvent('repairs:scope-reset', { reason: 'module_revoked', scopeToken: 'scope-A' }))
  expect(result.current.rows).toEqual([])
  expect(result.current.openAccess).toBeTypeOf('function')
  rerender(false)
  expect(result.current.openAccess).toBeUndefined()
  act(() => shift('B'))
  act(() => emitCompatEvent('repairs:cache-changed', { reason: 'authoritative_command' }))
  expect(list).toHaveBeenCalledTimes(1)
  expect(ensureRight).not.toHaveBeenCalled()
})

it('does not request access or leave a placeholder when Repairs is absent or finish-only', async () => {
  const { result } = renderHook(() => useDashboardRepairs(false))
  await act(async () => {
    emitCompatEvent('shift-updated', { status: 'open' })
    emitCompatEvent('network:status', { isOnline: true })
  })
  expect(result.current.rows).toEqual([])
  expect(result.current.openAccess).toBeUndefined()
  expect(list).not.toHaveBeenCalled()
  expect(ensureRight).not.toHaveBeenCalled()
})

it('continues past a full native cache page, keeping only the latest version at a page boundary', async () => {
  list.mockResolvedValueOnce(page(Array.from({ length: 50 }, (_, index) => row(index + 1))))
    .mockResolvedValueOnce(page([row(50, 2), row(51)]))
  const { result } = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(result.current.rows).toHaveLength(51))
  expect(list).toHaveBeenNthCalledWith(2, expect.objectContaining({ offset: 50, limit: 50 }))
  expect(result.current.rows.find(card => card.reference === '#50')?.version).toBe(2)
  expect(ensureRight).not.toHaveBeenCalled()
})

it('never displays two scopes in the same list', async () => {
  list.mockResolvedValueOnce(page(Array.from({ length: 50 }, (_, index) => row(index + 1))))
    .mockResolvedValueOnce(page([row(51)], 'scope-B'))
  const { result } = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(result.current.openAccess).toBeTypeOf('function'))
  expect(result.current.rows).toEqual([])
  expect(ensureRight).not.toHaveBeenCalled()
})

it('keeps open work across a local Z, restart and shift change, even when a closed repair was updated later', async () => {
  const closedAt = '2026-12-20T19:00:00.000Z'
  const rows = [
    { ...row(1028), status: 'delivered', closedAt },
    { ...row(1027), status: 'ready', updatedAt: '2026-12-10T09:00:00Z' },
    { ...row(1026), status: 'waiting_customer_approval', updatedAt: '2026-12-09T09:00:00Z' },
    { ...row(1025), status: 'cancelled', updatedAt: closedAt },
    { ...row(1024), status: 'unrepairable', closedAt },
    { ...row(1023), status: 'delivered', closedAt: '2026-12-20T19:00:01Z' },
  ]
  const offlinePage = { ...page(), source: 'local_cache', repairs: rows, lastClosedAt: closedAt }
  list.mockResolvedValueOnce({ ...offlinePage, lastClosedAt: null }).mockResolvedValue(offlinePage)
  const first = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(first.result.current.rows).toHaveLength(6))
  const groups = (value: ReturnType<typeof useDashboardRepairs>, search = '') =>
    groupRepairCards(value.rows, search, value.lastClosedAt)
  expect(groups(first.result.current).delivered).toHaveLength(2)
  act(() => emitCompatEvent('shift-updated', { status: 'closed' }))
  await waitFor(() => expect(first.result.current.lastClosedAt).toBe(closedAt))
  expect(groups(first.result.current).canceled).toHaveLength(0)
  expect(groups(first.result.current, '1028').delivered).toHaveLength(0)
  expect(groups(first.result.current).delivered.map(card => card.reference)).toEqual(['#1023'])
  first.unmount()
  shift('B')
  const second = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(second.result.current.lastClosedAt).toBe(closedAt))
  expect(groups(second.result.current).orders.map(card => card.reference)).toEqual(['#1027', '#1026'])
  expect(groups(second.result.current).delivered).toHaveLength(1)
  expect(isRepairSettlementOrder({ order_context: 'repair_settlement' })).toBe(true)
  expect(isRepairSettlementOrder({ order_context: 'retail' })).toBe(false)
})

it('reconciles a complete server list without hiding pending local work or repeating exhausted server pages', async () => {
  const rows = Array.from({ length: 50 }, (_, index) => row(index + 1))
  list.mockResolvedValueOnce({
    ...page(rows), source: 'authoritative_cache', boardServerCount: 1, boardServerIds: ['repair-1'],
    repairs: rows.map(item => item.id === 'repair-2' ? { ...item, syncState: 'queued' } : item),
    pagination: { count: 51 },
  }).mockResolvedValueOnce({
    ...page(), source: 'local_cache', repairs: [{ ...row(51), syncState: 'conflict' }], pagination: { count: 51 },
  })
  const { result } = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(result.current.rows).toHaveLength(3))
  expect(result.current.rows.map(card => card.id)).toEqual(['repair-1', 'repair-2', 'repair-51'])
  expect(list).toHaveBeenNthCalledWith(2, expect.objectContaining({ board: true, cacheOnly: true, offset: 50 }))
})

it('recovers a skipped open ticket when another till delivered a cached repair between pages', async () => {
  const active = Array.from({ length: 50 }, (_, index) => row(index + 1))
  const stale = row(51)
  const delivered = { ...row(51, 2), status: 'delivered' }
  const meta = { source: 'authoritative_cache', boardServerCount: 51, pagination: { count: 51 } }
  list.mockResolvedValueOnce({
    ...page([stale, ...active.slice(0, 49)]), ...meta, boardServerIds: active.map(item => item.id),
  }).mockResolvedValueOnce({
    ...page([delivered]), ...meta, boardServerIds: [delivered.id],
  }).mockResolvedValueOnce({
    ...page(active), source: 'local_cache', pagination: { count: 51 },
  }).mockResolvedValueOnce({
    ...page([delivered]), source: 'local_cache', pagination: { count: 51 },
  })
  const { result } = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(result.current.rows).toHaveLength(51))
  const groups = groupRepairCards(result.current.rows)
  expect(groups.orders).toHaveLength(50)
  expect(groups.orders.at(-1)?.id).toBe('repair-50')
  expect(groups.delivered.map(card => card.id)).toEqual(['repair-51'])
  expect(list).toHaveBeenCalledTimes(4)
  expect(list.mock.calls.slice(2).map(([args]) => args.cacheOnly)).toEqual([true, true])
  expect(ensureRight).not.toHaveBeenCalled()
})

it('keeps the cache during a partial read and refreshes only once on reconnect', async () => {
  list.mockResolvedValueOnce({
    ...page([row(7), row(8)]), source: 'authoritative_cache', boardServerCount: 2, boardServerIds: ['repair-7'],
  }).mockResolvedValueOnce(page([row(7)]))
  const { result } = renderHook(() => useDashboardRepairs(true))
  await waitFor(() => expect(result.current.rows).toHaveLength(2))
  act(() => {
    emitCompatEvent('network:status', { isOnline: false })
    emitCompatEvent('network:status', { isOnline: true })
    emitCompatEvent('network:status', { isOnline: true })
  })
  await waitFor(() => expect(result.current.rows).toHaveLength(1))
  expect(list).toHaveBeenCalledTimes(2)
})
