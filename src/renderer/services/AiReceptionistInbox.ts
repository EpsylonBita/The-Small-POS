import { z } from 'zod'
import { branchWallTime } from '../utils/branch-time'

const revision = z.number().int().nonnegative().max(Number.MAX_SAFE_INTEGER)
const messageSchema = z.object({
  id: z.string().uuid(),
  created_at: z.string().refine(value => Number.isFinite(Date.parse(value))),
  caller_name: z.string().nullable(),
  callback_number: z.string().nullable(),
  reason: z.string().nullable(),
  kind: z.enum(['general', 'complaint', 'late_order', 'order_change', 'order_cancel']),
  urgency: z.enum(['normal', 'urgent']),
  status: z.enum(['new', 'handled']),
  language: z.string().nullable(),
  related_order_id: z.string().uuid().optional(),
})
const inboxSchema = z.object({
  success: z.literal(true),
  inbox_revision: revision,
  messages: z.array(messageSchema),
})
const snapshotSchema = z.object({
  day: z.string().nullable(),
  // When the live answer arrived. The till deletes a saved copy older than
  // seven days when it reads it (ai_receptionist.rs), so a copy without this
  // is never shown.
  fetchedAt: z.number(),
  messages: z.array(messageSchema),
})
export const receptionistBindingSchema = z.object({
  organizationId: z.string().min(1),
  branchId: z.string().min(1),
  terminalId: z.string().min(1),
  timeZone: z.string().nullable(),
  language: z.string().nullable(),
  mark: z.object({ active: z.boolean(), inboxRevision: revision, token: z.string().uuid() }).nullable(),
})
export type ReceptionistMessage = z.infer<typeof messageSchema>
export type ReceptionistBinding = z.infer<typeof receptionistBindingSchema>
type Snapshot = z.infer<typeof snapshotSchema>
export type HandleResult = 'handled' | 'discarded' | 'offline' | 'signIn' | 'unavailableMessage' | 'handleError'

type Reply = { success?: boolean; source?: string; code?: string; data?: unknown }
type Dependencies = {
  load: (token: string) => Promise<unknown>
  save: (token: string, snapshot: Snapshot) => Promise<unknown>
  request: (token: string, path: string, method: 'GET' | 'POST', credential?: HandleCredential) => Promise<Reply>
  assigned: (token: string) => boolean
  revoke: () => void
  now: () => Date
}

type HandleCredential = { staffId: string; sessionId: string | null }

export type InboxState = {
  epoch: number
  opening: number
  binding: ReceptionistBinding | null
  mark: 'none' | 'active' | 'inactive'
  snapshot: Snapshot | null
  day: string | null
  open: boolean
  stale: boolean
  offline: boolean
  loading: boolean
  noticeIds: string[]
}

const initialState: InboxState = {
  epoch: 0, opening: 0,
  binding: null, mark: 'none', snapshot: null, day: null, open: false,
  stale: true, offline: false, loading: false, noticeIds: [],
}

export function receptionistMessages(state: InboxState): ReceptionistMessage[] {
  const snapshot = state.snapshot
  if (!snapshot) return []
  return snapshot.day === state.day && (state.day !== null || !state.stale)
    ? snapshot.messages
    : snapshot.messages.filter(message => message.status === 'new')
}

/**
 * Whether a message was taken on the branch's current local day. The inbox
 * keeps an open message for up to seven days, so a row from an earlier day
 * must name that day. With no known branch day or zone the answer is no: the
 * row then always names its day. Android has the same rule.
 */
export function receptionistMessageIsFromToday(
  message: Pick<ReceptionistMessage, 'created_at'>, today: string | null, timeZone: string | null | undefined,
): boolean {
  if (today === null || !timeZone) return false
  try { return branchWallTime(message.created_at, timeZone).slice(0, 10) === today } catch { return false }
}

export function receptionistNewCount(state: InboxState): number {
  return state.snapshot?.messages.filter(message => message.status === 'new').length ?? 0
}

function sameIdentity(a: ReceptionistBinding | null, b: ReceptionistBinding | null): boolean {
  return a?.organizationId === b?.organizationId && a?.branchId === b?.branchId && a?.terminalId === b?.terminalId
}

export class AiReceptionistInbox {
  private state = initialState
  private listeners = new Set<() => void>()
  private flight: Promise<void> | null = null
  private hydration = Promise.resolve()
  private writes = Promise.resolve()
  private confirmedRevision: number | null = null
  private handledVersion = 0
  private seen = new Set<string>()

  constructor(private readonly deps: Dependencies) {}

  getSnapshot = (): InboxState => this.state
  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener)
    return () => { this.listeners.delete(listener) }
  }

  private publish(update: Partial<InboxState>): void {
    this.state = { ...this.state, ...update }
    for (const listener of this.listeners) listener()
  }

  private day(): string | null {
    const zone = this.state.binding?.timeZone
    if (!zone) return null
    try { return branchWallTime(this.deps.now(), zone).slice(0, 10) } catch { return null }
  }

  isActive(token: string, epoch: number): boolean {
    return this.state.mark === 'active' && this.state.binding?.mark?.token === token &&
      this.state.epoch === epoch && this.deps.assigned(token)
  }

  private denied(reply: Reply): boolean {
    if (reply.code !== 'PLUGIN_REQUIRED' && reply.code !== 'AI_RECEPTIONIST_TERMINAL_REQUIRED' &&
      reply.code !== 'AI_RECEPTIONIST_INACTIVE') return false
    this.observe(null)
    this.deps.revoke()
    return true
  }

  observe(binding: ReceptionistBinding | null): void {
    if (binding?.mark?.active && !this.deps.assigned(binding.mark.token)) binding = null
    const previous = this.state.binding
    const mark = binding?.mark
    const sameScope = sameIdentity(previous, binding)
    const changed = !sameScope || mark?.token !== previous?.mark?.token
    if (changed) {
      const epoch = this.state.epoch + 1
      this.flight = null
      this.confirmedRevision = null
      if (!sameScope) this.seen.clear()
      this.publish({
        ...initialState,
        epoch,
        binding,
        mark: mark ? mark.active ? 'active' : 'inactive' : 'none',
        offline: this.state.offline,
        // Kept in memory only for the same pairing while the plugin is on:
        // when it is off the till has deleted its saved copy as well.
        snapshot: sameScope && mark?.active ? this.state.snapshot : null,
      })
      this.hydration = mark?.active && !this.state.snapshot
        ? this.writes.then(async () => {
          if (!this.isActive(mark.token, epoch)) return
          const saved = snapshotSchema.safeParse(await this.deps.load(mark.token))
          if (!saved.success || !this.isActive(mark.token, epoch)) return
          for (const message of saved.data.messages) this.seen.add(message.id)
          this.publish({ snapshot: saved.data, stale: true })
        }).catch(() => undefined)
        : Promise.resolve()
    } else if (previous?.mark?.inboxRevision !== mark?.inboxRevision ||
      previous?.timeZone !== binding?.timeZone || previous?.language !== binding?.language) {
      this.publish({ binding })
    }
    if (!mark?.active) return
    this.checkDay()
    // The startup list or a late heartbeat can be older than a live GET.
    // An old revision is never a reason to keep fetching the same inbox.
    if (this.confirmedRevision === null || mark.inboxRevision > this.confirmedRevision) void this.refresh()
  }

  open = (): void => {
    const token = this.state.binding?.mark?.token
    if (!token || !this.isActive(token, this.state.epoch)) return
    this.publish({ open: true, opening: this.state.opening + 1 })
    this.checkDay()
    void this.refresh()
  }

  close = (): void => {
    if (this.state.open) this.publish({ open: false })
  }

  takeNotice(): number {
    const count = this.state.noticeIds.length
    if (count) this.publish({ noticeIds: [] })
    return count
  }

  checkDay = (): void => {
    const token = this.state.binding?.mark?.token
    if (!token || !this.isActive(token, this.state.epoch)) return
    const day = this.day()
    if (day === this.state.day) return
    this.publish({ day, stale: true })
    void this.refresh()
  }

  setOffline(offline: boolean): void {
    if (offline === this.state.offline) return
    this.publish({ offline, stale: true })
    if (!offline) {
      this.checkDay()
      void this.refresh()
    }
  }

  private persist(token: string, epoch: number, snapshot: Snapshot): void {
    this.writes = this.writes.then(async () => {
      if (this.isActive(token, epoch)) await this.deps.save(token, snapshot)
    }).catch(() => undefined)
  }

  refresh = (): Promise<void> => {
    if (this.flight) return this.flight
    const mark = this.state.binding?.mark
    if (!mark?.active || this.state.offline || !this.deps.assigned(mark.token)) return Promise.resolve()

    const { token, inboxRevision } = mark
    const epoch = this.state.epoch
    const day = this.state.day
    const handledVersion = this.handledVersion
    let followUp = false
    const flight = this.hydration.then(async () => {
      if (!this.isActive(token, epoch) || this.state.offline) return
      const reply = await this.deps.request(token, '/api/pos/ai-receptionist/inbox', 'GET')
      if (!this.isActive(token, epoch) || this.denied(reply)) return
      const currentDay = this.day()
      followUp = currentDay !== day || handledVersion !== this.handledVersion
      if (followUp) {
        this.publish({ day: currentDay, stale: true })
        return
      }
      const result = inboxSchema.safeParse(reply.data)
      const advertised = this.state.binding?.mark?.inboxRevision
      followUp = advertised !== undefined && advertised > inboxRevision &&
        (!result.success || result.data.inbox_revision < advertised)
      if (followUp || (result.success && result.data.inbox_revision < Math.max(advertised ?? 0, this.confirmedRevision ?? 0))) {
        this.publish({ stale: true })
        return
      }
      if (!reply.success || reply.source !== 'remote' || !result.success || this.state.offline) {
        this.publish({ stale: true })
        return
      }

      const messages = result.data.messages
      const newMessages = messages.filter(message => message.status === 'new')
      const snapshot = {
        day, fetchedAt: this.deps.now().getTime(),
        messages: [...newMessages, ...messages.filter(message => message.status === 'handled')],
      }
      const arrived = newMessages.filter(message => !this.seen.has(message.id)).map(message => message.id)
      const currentIds = new Set(newMessages.map(message => message.id))
      for (const message of messages) this.seen.add(message.id)
      this.confirmedRevision = result.data.inbox_revision
      this.persist(token, epoch, snapshot)
      this.publish({
        snapshot, stale: false,
        noticeIds: [...this.state.noticeIds.filter(id => currentIds.has(id)), ...arrived],
      })
    }).catch(() => {
      if (this.isActive(token, epoch)) {
        followUp = (this.state.binding?.mark?.inboxRevision ?? 0) > inboxRevision
        this.publish({ stale: true })
      }
    }).finally(() => {
      if (this.flight !== flight) return
      this.flight = null
      if (!this.isActive(token, epoch)) return
      this.publish({ loading: false })
      if (followUp) void this.refresh()
    })
    this.flight = flight
    this.publish({ loading: true })
    return flight
  }

  async markHandled(token: string, epoch: number, id: string, credential: HandleCredential | null): Promise<HandleResult> {
    if (!this.isActive(token, epoch)) return 'discarded'
    if (this.state.offline) return 'offline'
    if (!credential) return 'signIn'

    try {
      const reply = await this.deps.request(token, `/api/pos/ai-receptionist/messages/${id}/handled`, 'POST', credential)
      if (!this.isActive(token, epoch) || this.denied(reply)) return 'discarded'
      if (reply.code === 'AI_RECEPTIONIST_STAFF_SESSION_REQUIRED') return 'signIn'
      if (reply.code === 'AI_RECEPTIONIST_MESSAGE_NOT_FOUND') return 'unavailableMessage'
      const result = z.object({ success: z.literal(true), id: z.literal(id), status: z.literal('handled') }).safeParse(reply.data)
      if (!reply.success || reply.source !== 'remote' || !result.success) return 'handleError'

      const snapshot = this.state.snapshot
      const message = snapshot?.messages.find(row => row.id === id && row.status === 'new')
      if (snapshot && message) {
        this.handledVersion += 1
        const sameDay = snapshot.day === this.day()
        const remaining = snapshot.messages.filter(row => row.id !== id)
        const next: Snapshot = {
          ...snapshot,
          messages: [
            ...remaining.filter(row => row.status === 'new'),
            ...(sameDay ? [{ ...message, status: 'handled' as const }] : []),
            ...remaining.filter(row => row.status === 'handled'),
          ],
        }
        this.persist(token, epoch, next)
        this.publish({ snapshot: next, noticeIds: this.state.noticeIds.filter(messageId => messageId !== id) })
        if (!sameDay) this.checkDay()
      }
      return 'handled'
    } catch {
      return this.isActive(token, epoch) ? 'handleError' : 'discarded'
    }
  }
}
