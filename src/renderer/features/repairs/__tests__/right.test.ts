import { beforeEach, expect, it, vi } from 'vitest'

import { ensureRepairRight, openRepairs } from '../right'

const ensureRight = vi.fn()
const fetchFromAdmin = vi.fn()
const bridge = { repairs: { ensureRight }, modules: { fetchFromAdmin } }
beforeEach(() => {
  ensureRight.mockReset().mockResolvedValue('held')
  fetchFromAdmin.mockReset().mockResolvedValue({ success: true })
})

it('asks quietly for the right of whoever works on repairs', async () => {
  await ensureRepairRight(bridge.repairs)
  expect(ensureRight).toHaveBeenCalledWith({ opened: false })
})

it('leaves the work to say itself that it may not run', async () => {
  ensureRight.mockRejectedValue(new Error('native'))
  await expect(ensureRepairRight(bridge.repairs)).resolves.toBeUndefined()
  await expect(openRepairs(bridge)).resolves.toBeUndefined()
})

it.each(['held', 'signed_out', 'module_required', 'denied', 'unavailable'])('opening Repairs reads no module list: %s', async (state) => {
  ensureRight.mockResolvedValue(state)
  await openRepairs(bridge)
  expect(ensureRight).toHaveBeenCalledWith({ opened: true })
  expect(fetchFromAdmin).not.toHaveBeenCalled()
})

it('opening Repairs reads the module list once when the last one left them closed', async () => {
  ensureRight.mockResolvedValue('closed')
  fetchFromAdmin.mockRejectedValue(new Error('offline'))
  await expect(openRepairs(bridge)).resolves.toBeUndefined()
  expect(fetchFromAdmin).toHaveBeenCalledTimes(1)
})
