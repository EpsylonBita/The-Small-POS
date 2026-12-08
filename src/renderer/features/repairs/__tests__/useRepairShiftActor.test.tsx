import { act, cleanup, renderHook, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'

vi.mock('../../../services/terminal-credentials', () => ({
  getCachedTerminalCredentials: () => ({ organizationId: 'org', branchId: 'branch', terminalId: 'till' }),
}))

import { rememberStoreModules } from '../../../services/store-acquisitions'
import { clearRepairShiftActor, getRepairShiftActorSession } from '../shift-actor'
import { useRepairShiftActor } from '../useRepairShiftActor'

// Founder, 07/12/2026: nothing is asked about a module the store has not bought. Each check-in read the module list
// for the repairs of stores that have none. 08/12/2026: nor in a store with repairs, until somebody works on them.
const NIKOS = '9c8b5321-71a2-4c41-b2a7-099781e253d1'
const ELENI = '9c8b5321-71a2-4c41-b2a7-099781e253d2'
const bought = (...ids: string[]) => act(() => rememberStoreModules(ids.map((module_id) => ({ module_id }))))
// The session's id follows the person's.
const publishShiftActor = vi.fn(async ({ staffId }: { staffId: string }) =>
  ({ published: true, session: { sessionId: staffId.replace('9c8b5321', 'e202edd3'), staffId, terminalId: 'till' } }))
const fetchFromAdmin = vi.fn(async () => ({ success: true }))
const ensureRight = vi.fn(async () => 'held')
const bridge = { repairs: { publishShiftActor, ensureRight }, modules: { fetchFromAdmin }, staffAuth: { verifyCheckInPin: vi.fn() } }
const onShift = (staffId: string | null) =>
  renderHook(({ id }) => useRepairShiftActor(bridge, id), { initialProps: { id: staffId } })

beforeEach(() => { vi.clearAllMocks() })
afterEach(() => {
  expect(fetchFromAdmin).not.toHaveBeenCalled(); expect(ensureRight).not.toHaveBeenCalled()
  cleanup(); clearRepairShiftActor(); rememberStoreModules([]); localStorage.clear() })

it('asks nothing at check-in in a store without repairs', async () => {
  bought('menu', 'tables')
  const view = onShift(NIKOS)
  view.rerender({ id: null })
  view.rerender({ id: ELENI })
  await act(async () => {})
  expect(publishShiftActor).not.toHaveBeenCalled()
})

it('in a store with repairs each person on shift is the one who works on them, and nothing is asked yet', async () => {
  bought('menu', 'repairs')
  const view = onShift(NIKOS)
  await waitFor(() => expect(getRepairShiftActorSession()?.staffId).toBe(NIKOS))
  view.rerender({ id: NIKOS })
  view.rerender({ id: ELENI })
  await waitFor(() => expect(getRepairShiftActorSession()?.staffId).toBe(ELENI))
  expect(publishShiftActor).toHaveBeenCalledTimes(2)
  view.rerender({ id: null })
  expect(getRepairShiftActorSession()).toBeNull()
})

it('publishes as before while the till does not know yet what its store has', async () => {
  onShift(NIKOS)
  await waitFor(() => expect(getRepairShiftActorSession()?.staffId).toBe(NIKOS))
})

it('follows repairs bought or removed during a shift', async () => {
  bought('menu')
  onShift(NIKOS)
  bought('menu', 'repairs')
  await waitFor(() => expect(getRepairShiftActorSession()?.staffId).toBe(NIKOS))
  bought('menu')
  expect(getRepairShiftActorSession()).toBeNull()
})
