import { afterEach, describe, expect, it, vi } from 'vitest'

import type { RepairBridge } from '../contracts'
import { RepairService, type RepairServiceBridge } from '../service'
import {
  clearRepairShiftActor,
  ensureRepairShiftActor,
  getRepairShiftActorError,
  getRepairShiftActorSession,
  renewRepairShiftActor,
  type RepairShiftActorBridge,
} from '../shift-actor'

// Repair simulation #141 (03/12/2026): the desktop till signs in as a pseudo user («Administrator»), so Repairs never
// opened («Δεν ήταν δυνατή η φόρτωση των επισκευών»). The repair actor is the staff member on shift, published by
// native with the hosted session of their check-in; every repair request must carry that session.
const TILL_SESSION = '11111111-1111-4111-8111-111111111111'
const SHIFT_SESSION = 'e202edd3-8b87-4cee-bac8-4f6e288cef7d'
const DANAI = '9c8b5321-71a2-4c41-b2a7-099781e253df'
const BRANCH = '19bcc0de-af7f-43ff-a726-92816039761a'

function shiftSession() {
  return {
    sessionId: SHIFT_SESSION,
    staffId: DANAI,
    staffName: 'Δανάη Πάγκου',
    organizationId: '4a2f7a26-5233-4232-8853-6c7ccdcacc68',
    branchId: BRANCH,
    terminalId: 'terminal-e01ba178',
  }
}

function actorBridge(overrides: Partial<{
  publish: ReturnType<typeof vi.fn>
  verify: ReturnType<typeof vi.fn>
  fetchModules: ReturnType<typeof vi.fn>
}> = {}) {
  const publish = overrides.publish ?? vi.fn().mockResolvedValue({ published: true, session: shiftSession() })
  const verify = overrides.verify ?? vi.fn().mockResolvedValue({ success: true, source: 'server' })
  const fetchModules = overrides.fetchModules ?? vi.fn().mockResolvedValue({ success: true })
  const bridge: RepairShiftActorBridge = {
    repairs: { publishShiftActor: publish },
    modules: { fetchFromAdmin: fetchModules },
    staffAuth: { verifyCheckInPin: verify },
  }
  return { bridge, publish, verify, fetchModules }
}

function serviceWith(list: ReturnType<typeof vi.fn>): RepairService {
  const bridge: RepairServiceBridge = {
    staffAuth: { getSession: vi.fn().mockResolvedValue({ sessionId: TILL_SESSION, staffId: 'admin-user' }) },
    repairs: { list } as unknown as RepairBridge,
  }
  return new RepairService(bridge)
}

afterEach(() => clearRepairShiftActor())

describe('desktop repair actor = the staff member on shift (#141)', () => {
  it('sends repair requests with the shift actor session, not the till login', async () => {
    const { bridge, fetchModules } = actorBridge()
    await expect(ensureRepairShiftActor(bridge, DANAI)).resolves.toEqual({ ok: true, code: null })
    // Native finalizes repair access on a modules read once the actor exists.
    expect(fetchModules).toHaveBeenCalledTimes(1)
    const list = vi.fn().mockResolvedValue({ items: [] })
    await serviceWith(list).list({ status: null, search: null, limit: 10, offset: 0 })
    expect(list).toHaveBeenCalledWith(expect.objectContaining({ staffSessionId: SHIFT_SESSION }))
  })

  it('keeps the till session when the till is signed in as a real staff member', async () => {
    const { bridge } = actorBridge({ publish: vi.fn().mockResolvedValue({ published: false }) })
    await ensureRepairShiftActor(bridge, DANAI)
    expect(getRepairShiftActorSession()).toBeNull()
    const list = vi.fn().mockResolvedValue({ items: [] })
    await serviceWith(list).list({ status: null, search: null, limit: 10, offset: 0 })
    expect(list).toHaveBeenCalledWith(expect.objectContaining({ staffSessionId: TILL_SESSION }))
  })

  it('keeps the reason when the shift person has no usable check-in session', async () => {
    const { bridge } = actorBridge({ publish: vi.fn().mockRejectedValue('REPAIR_SHIFT_SESSION_UNAVAILABLE') })
    await expect(ensureRepairShiftActor(bridge, DANAI)).resolves.toEqual({
      ok: false,
      code: 'REPAIR_SHIFT_SESSION_UNAVAILABLE',
    })
    expect(getRepairShiftActorError()).toBe('REPAIR_SHIFT_SESSION_UNAVAILABLE')
  })

  it('renews with the person’s own PIN on the server, then publishes', async () => {
    const { bridge, verify, publish } = actorBridge()
    await expect(renewRepairShiftActor(bridge, { staffId: DANAI, branchId: BRANCH, pin: '1234' })).resolves.toBe('renewed')
    expect(verify).toHaveBeenCalledWith({ staffId: DANAI, branchId: BRANCH, pin: '1234' })
    expect(publish).toHaveBeenCalledWith({ staffId: DANAI })
    expect(getRepairShiftActorSession()?.sessionId).toBe(SHIFT_SESSION)
  })

  it('says offline when the till checked the PIN itself (no server session)', async () => {
    const { bridge, publish } = actorBridge({ verify: vi.fn().mockResolvedValue({ success: true, source: 'local' }) })
    await expect(renewRepairShiftActor(bridge, { staffId: DANAI, branchId: BRANCH, pin: '1234' })).resolves.toBe('offline')
    expect(publish).not.toHaveBeenCalled()
  })

  it('refuses a wrong PIN without publishing', async () => {
    const { bridge, publish } = actorBridge({ verify: vi.fn().mockResolvedValue({ success: false, reasonCode: 'invalid_pin' }) })
    await expect(renewRepairShiftActor(bridge, { staffId: DANAI, branchId: BRANCH, pin: '0000' })).resolves.toBe('refused')
    expect(publish).not.toHaveBeenCalled()
  })
})
