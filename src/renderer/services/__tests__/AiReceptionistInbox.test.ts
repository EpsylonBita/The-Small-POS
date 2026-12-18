import { describe, expect, it, vi } from 'vitest'
import {
  AiReceptionistInbox, receptionistMessageIsFromToday, receptionistMessages, receptionistNewCount,
  type ReceptionistBinding, type ReceptionistMessage,
} from '../AiReceptionistInbox'

const token = '11111111-1111-4111-8111-111111111111'
const secondToken = '22222222-2222-4222-8222-222222222222'
const id = '33333333-3333-4333-8333-333333333333'
const handledId = '44444444-4444-4444-8444-444444444444'
const binding: ReceptionistBinding = {
  organizationId: 'org-a', branchId: 'branch-a', terminalId: 'till-a', timeZone: 'Europe/Athens', language: 'el',
  mark: { active: true, inboxRevision: 4, token },
}
const message: ReceptionistMessage = {
  id, caller_name: 'Test caller', callback_number: '+302100000000', reason: 'Please call back',
  created_at: '2026-11-24T20:00:00Z', urgency: 'urgent', kind: 'general', status: 'new', language: 'en',
}
const handled: ReceptionistMessage = { ...message, id: handledId, status: 'handled' }
type Reply = Awaited<ReturnType<ConstructorParameters<typeof AiReceptionistInbox>[0]['request']>>

function response(messages = [message, handled], revision = 4, source = 'remote'): Reply {
  return { success: true, source, data: { success: true, inbox_revision: revision, messages } }
}

function fixture(assigned: (value: string) => boolean = () => true, revoke = vi.fn()): {
  inbox: AiReceptionistInbox
  request: ReturnType<typeof vi.fn<ConstructorParameters<typeof AiReceptionistInbox>[0]['request']>>
  load: ReturnType<typeof vi.fn<ConstructorParameters<typeof AiReceptionistInbox>[0]['load']>>
  save: ReturnType<typeof vi.fn<ConstructorParameters<typeof AiReceptionistInbox>[0]['save']>>
  setTime: (time: string) => void
} {
  type Dependencies = ConstructorParameters<typeof AiReceptionistInbox>[0]
  const load = vi.fn<Dependencies['load']>().mockResolvedValue(null)
  const save = vi.fn<Dependencies['save']>().mockResolvedValue(true)
  const request = vi.fn<Dependencies['request']>().mockResolvedValue(response())
  let now = new Date('2026-11-24T21:59:59Z')
  return {
    inbox: new AiReceptionistInbox({ load, save, request, assigned, revoke, now: () => now }),
    request, load, save, setTime: time => { now = new Date(time) },
  }
}

function deferred(): { promise: Promise<Reply>; resolve: (value: Reply) => void } {
  let resolve!: (value: Reply) => void
  const promise = new Promise<Reply>(complete => { resolve = complete })
  return { promise, resolve }
}

describe('AI Receptionist inbox', () => {
  it('never reads a restored snapshot or requests the inbox for an unassigned heartbeat', async () => {
    const { inbox, request, load, save } = fixture(() => false)
    inbox.observe(binding)
    inbox.open()
    await inbox.refresh()
    expect(request).not.toHaveBeenCalled()
    expect(load).not.toHaveBeenCalled()
    expect(save).not.toHaveBeenCalled()
    expect(inbox.getSnapshot()).toMatchObject({ mark: 'none', open: false, snapshot: null })
  })

  it('discards late replies and disallows actions even before React cleans up', async () => {
    let assigned = true
    const { inbox, request, save } = fixture(() => assigned)
    const pending = deferred()
    request.mockReturnValueOnce(pending.promise)
    inbox.observe(binding)
    const first = inbox.refresh()
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(1))
    const epoch = inbox.getSnapshot().epoch
    assigned = false
    pending.resolve(response())
    await first
    expect(inbox.getSnapshot().snapshot).toBeNull()
    expect(save).not.toHaveBeenCalled()
    expect(await inbox.markHandled(token, epoch, id, { staffId: handledId, sessionId: secondToken })).toBe('discarded')
    expect(request).toHaveBeenCalledTimes(1)
  })

  it.each(['PLUGIN_REQUIRED', 'AI_RECEPTIONIST_TERMINAL_REQUIRED', 'AI_RECEPTIONIST_INACTIVE'])(
    'drops the snapshot, notice and transport on an explicit %s denial', async code => {
      const revoke = vi.fn()
      const { inbox, request } = fixture(() => true, revoke)
      inbox.observe(binding)
      await inbox.refresh()
      expect(receptionistNewCount(inbox.getSnapshot())).toBe(1)
      request.mockResolvedValueOnce({ success: false, code })
      inbox.open()
      await inbox.refresh()
      expect(inbox.getSnapshot()).toMatchObject({ mark: 'none', snapshot: null, noticeIds: [], open: false })
      expect(revoke).toHaveBeenCalledTimes(1)
    })

  it('clears an open inbox when the handled action reports lost access', async () => {
    const revoke = vi.fn()
    const { inbox, request } = fixture(() => true, revoke)
    inbox.observe(binding)
    await inbox.refresh()
    request.mockResolvedValueOnce({ success: false, code: 'AI_RECEPTIONIST_TERMINAL_REQUIRED' })
    const result = await inbox.markHandled(token, inbox.getSnapshot().epoch, id, { staffId: handledId, sessionId: secondToken })
    expect(result).toBe('discarded')
    expect(inbox.getSnapshot().snapshot).toBeNull()
    expect(revoke).toHaveBeenCalledTimes(1)
  })

  // An open message stays listed for up to seven days, so a row must know
  // whether its hour belongs to the branch's current day. Same rule as Android.
  it('tells a message of the branch’s current day from an earlier one, in the branch’s own zone', () => {
    const zone = 'Europe/Athens'
    // 23:30 in Athens on the 23rd, although UTC says 21:30.
    expect(receptionistMessageIsFromToday({ created_at: '2026-11-23T21:30:00Z' }, '2026-11-23', zone)).toBe(true)
    // Half an hour later it is the 24th in Athens while UTC still says the 23rd.
    expect(receptionistMessageIsFromToday({ created_at: '2026-11-23T22:30:00Z' }, '2026-11-23', zone)).toBe(false)
    expect(receptionistMessageIsFromToday({ created_at: '2026-11-23T22:30:00Z' }, '2026-11-24', zone)).toBe(true)
    // A message left open from three days ago is not today's.
    expect(receptionistMessageIsFromToday({ created_at: '2026-11-21T18:00:00Z' }, '2026-11-24', zone)).toBe(false)
    // With no known branch day or zone the row always names its day.
    expect(receptionistMessageIsFromToday({ created_at: '2026-11-24T10:00:00Z' }, null, zone)).toBe(false)
    expect(receptionistMessageIsFromToday({ created_at: '2026-11-24T10:00:00Z' }, '2026-11-24', null)).toBe(false)
  })

  it('starts at none, and on inactive hides, closes and drops the callers from memory', async () => {
    const { inbox, request, save } = fixture()
    inbox.observe({ ...binding, mark: null })
    expect(inbox.getSnapshot().mark).toBe('none')
    expect(request).not.toHaveBeenCalled()
    inbox.observe(binding)
    await inbox.refresh()
    inbox.open()
    expect(inbox.getSnapshot().open).toBe(true)
    inbox.observe({ ...binding, mark: { active: false, token: secondToken, inboxRevision: 5 } })
    // The till deletes its saved copy on the same signal (ai_receptionist.rs); the window keeps nothing either.
    expect(inbox.getSnapshot()).toMatchObject({ mark: 'inactive', open: false, snapshot: null })
    expect(receptionistMessages(inbox.getSnapshot())).toEqual([])
    await inbox.refresh()
    expect(save).toHaveBeenCalledTimes(1)
    // A later activation asks the till again and fetches the newly advertised revision.
    request.mockResolvedValueOnce(response(undefined, 5))
    inbox.observe({ ...binding, mark: { active: true, token: id, inboxRevision: 5 } })
    await inbox.refresh()
    expect(request).toHaveBeenCalledTimes(2)
    expect(receptionistNewCount(inbox.getSnapshot())).toBe(1)
  })

  it('never shows a saved copy that does not say when it was fetched', async () => {
    const { inbox, load, request } = fixture()
    load.mockResolvedValueOnce({ day: '2026-11-24', messages: [message] })
    request.mockRejectedValueOnce(new Error('offline'))
    inbox.observe(binding)
    await inbox.refresh()
    expect(inbox.getSnapshot()).toMatchObject({ mark: 'active', stale: true, snapshot: null })
  })

  it.each(['organizationId', 'branchId', 'terminalId'] as const)('drops late replies and starts at none after %s changes', async key => {
    const { inbox, request, save } = fixture()
    const pending = deferred()
    request.mockReturnValueOnce(pending.promise)
    inbox.observe(binding)
    const first = inbox.refresh()
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(1))
    inbox.observe({ ...binding, [key]: 'new-binding', mark: null })
    pending.resolve(response())
    await first
    expect(inbox.getSnapshot()).toMatchObject({ mark: 'none', snapshot: null })
    expect(save).not.toHaveBeenCalled()
  })

  it('discards an earlier active reply even after the same scope reactivates', async () => {
    const { inbox, request, save } = fixture()
    const pending = deferred()
    request.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(response([], 6))
    inbox.observe(binding)
    const first = inbox.refresh()
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(1))
    inbox.observe({ ...binding, mark: { active: false, token: secondToken, inboxRevision: 5 } })
    inbox.observe({ ...binding, mark: { active: true, token: id, inboxRevision: 6 } })
    await inbox.refresh()
    pending.resolve(response())
    await first
    expect(inbox.getSnapshot().snapshot?.messages).toEqual([])
    expect(save).toHaveBeenCalledExactlyOnceWith(id, { day: '2026-11-24', fetchedAt: Date.parse('2026-11-24T21:59:59Z'), messages: [] })
  })

  it('never publishes or persists a reply older than the assigned revision', async () => {
    const { inbox, request, save } = fixture()
    request.mockResolvedValueOnce(response(undefined, 3))
    inbox.observe(binding)
    await inbox.refresh()
    expect(inbox.getSnapshot()).toMatchObject({ snapshot: null, stale: true, noticeIds: [] })
    expect(save).not.toHaveBeenCalled()
  })

  it('does not ask again for an older startup or heartbeat revision after a newer live answer', async () => {
    const { inbox, request } = fixture()
    request.mockResolvedValueOnce(response([], 8))
    inbox.observe(binding)
    await inbox.refresh()
    inbox.observe(binding)
    inbox.observe({ ...binding, mark: { active: true, token, inboxRevision: 7 } })
    await Promise.resolve()
    expect(request).toHaveBeenCalledTimes(1)
    expect(inbox.getSnapshot().loading).toBe(false)
  })

  it('coalesces triggers, then fetches a newly advertised revision after the in-flight response', async () => {
    const { inbox, request, save } = fixture()
    const pending = deferred()
    request.mockReturnValueOnce(pending.promise).mockResolvedValueOnce(response([], 5))
    inbox.observe(binding)
    const first = inbox.refresh()
    inbox.open()
    inbox.observe({ ...binding, mark: { active: true, token, inboxRevision: 5 } })
    expect(inbox.refresh()).toBe(first)
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(1))
    pending.resolve(response())
    await first
    await inbox.refresh()
    expect(request).toHaveBeenCalledTimes(2)
    expect(save).toHaveBeenCalledTimes(1)
    expect(inbox.getSnapshot().snapshot?.messages).toEqual([])
  })

  it('keeps its scoped copy stale after a cached answer and retries the same revision', async () => {
    const { inbox, request, load, save } = fixture()
    load.mockResolvedValueOnce({ day: '2026-11-24', fetchedAt: Date.parse('2026-11-24T21:00:00Z'), messages: [message] })
    request.mockResolvedValueOnce(response([], 4, 'cache'))
    inbox.observe(binding)
    await inbox.refresh()
    expect(inbox.getSnapshot()).toMatchObject({ stale: true, snapshot: { messages: [message] } })
    expect(save).not.toHaveBeenCalled()
    inbox.observe(binding)
    await inbox.refresh()
    expect(request).toHaveBeenCalledTimes(2)
    expect(inbox.getSnapshot().stale).toBe(false)
    expect(inbox.takeNotice()).toBe(0)
  })

  it('refetches at branch midnight, on opening and on reconnection at the same revision', async () => {
    const { inbox, request, setTime } = fixture()
    inbox.observe(binding)
    await inbox.refresh()
    expect(receptionistNewCount(inbox.getSnapshot())).toBe(1)
    expect(inbox.takeNotice()).toBe(1)
    expect(inbox.takeNotice()).toBe(0)
    request.mockResolvedValue(response([message]))
    setTime('2026-11-24T22:00:00Z')
    inbox.checkDay()
    expect(receptionistMessages(inbox.getSnapshot())).toEqual([message])
    expect(inbox.getSnapshot()).toMatchObject({ day: '2026-11-25', stale: true })
    await inbox.refresh()
    inbox.open()
    await inbox.refresh()
    inbox.setOffline(true)
    expect(inbox.getSnapshot().stale).toBe(true)
    inbox.setOffline(false)
    await inbox.refresh()
    expect(request).toHaveBeenCalledTimes(4)
    expect(inbox.getSnapshot().stale).toBe(false)
    expect(inbox.takeNotice()).toBe(0)
  })

  it('only displays handled rows from a fresh reply when the branch timezone is unknown', async () => {
    const { inbox, load, request } = fixture()
    load.mockResolvedValueOnce({ day: null, fetchedAt: Date.parse('2026-11-24T21:00:00Z'), messages: [message, handled] })
    request.mockRejectedValueOnce(new Error('offline'))
    inbox.observe({ ...binding, timeZone: null })
    await inbox.refresh()
    expect(receptionistMessages(inbox.getSnapshot())).toEqual([message])
    await inbox.refresh()
    expect(receptionistMessages(inbox.getSnapshot())).toEqual([message, handled])
  })

  it('marks handled online, requires a session and puts a successful row first among handled rows', async () => {
    const { inbox, request } = fixture()
    inbox.observe(binding)
    await inbox.refresh()
    const epoch = inbox.getSnapshot().epoch
    const credential = { staffId: handledId, sessionId: secondToken }
    expect(await inbox.markHandled(token, epoch, id, null)).toBe('signIn')
    inbox.setOffline(true)
    expect(await inbox.markHandled(token, epoch, id, credential)).toBe('offline')
    expect(request).toHaveBeenCalledTimes(1)
    inbox.setOffline(false)
    await inbox.refresh()
    request.mockResolvedValueOnce({ code: 'AI_RECEPTIONIST_STAFF_SESSION_REQUIRED' })
    expect(await inbox.markHandled(token, epoch, id, credential)).toBe('signIn')
    expect(receptionistNewCount(inbox.getSnapshot())).toBe(1)
    request.mockResolvedValueOnce({ success: true, source: 'remote', data: { success: true, id, status: 'handled' } })
    expect(await inbox.markHandled(token, epoch, id, credential)).toBe('handled')
    expect(request).toHaveBeenLastCalledWith(token, `/api/pos/ai-receptionist/messages/${id}/handled`, 'POST', credential)
    expect(receptionistNewCount(inbox.getSnapshot())).toBe(0)
    expect(receptionistMessages(inbox.getSnapshot())).toEqual([{ ...message, status: 'handled' }, handled])
  })

  it('keeps a successful handle when an older in-flight GET still says new', async () => {
    const { inbox, request } = fixture()
    inbox.observe(binding)
    await inbox.refresh()
    const pending = deferred()
    const updated = { ...message, status: 'handled' as const }
    request.mockReturnValueOnce(pending.promise)
      .mockResolvedValueOnce({ success: true, source: 'remote', data: { success: true, id, status: 'handled' } })
      .mockResolvedValueOnce(response([updated, handled], 5))
    const reading = inbox.refresh()
    await vi.waitFor(() => expect(request).toHaveBeenCalledTimes(2))
    await inbox.markHandled(token, inbox.getSnapshot().epoch, id, { staffId: handledId, sessionId: null })
    pending.resolve(response())
    await reading
    await inbox.refresh()
    expect(receptionistMessages(inbox.getSnapshot())).toEqual([updated, handled])
    expect(request).toHaveBeenCalledTimes(4)
  })
})
