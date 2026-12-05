/**
 * Repair simulation #141 (03/12/2026): the desktop till signs in with a PIN for
 * a pseudo user («Administrator» / «Staff»), never a person, so Repairs, which
 * acts for a real staff member, could never sign in on a desktop till. The repair
 * actor is the staff member on shift on this till: native publishes them with the
 * hosted session the server issued at their check-in, and every repair reader
 * (`RepairService`, `RepairMoneyApiService`, the layout's actor key) uses that
 * session while it is published. A till signed in as a real staff member keeps
 * its own session.
 */

export interface RepairShiftActorSession {
  sessionId: string
  staffId: string
  staffName?: string
  organizationId: string
  branchId: string
  terminalId: string
  expiresAt?: string
}

const CANONICAL_UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i

let published: RepairShiftActorSession | null = null
let lastErrorCode: string | null = null
const listeners = new Set<() => void>()

/** Why the shift actor could not be published (e.g. `REPAIR_SHIFT_SESSION_UNAVAILABLE`), or null. */
export function getRepairShiftActorError(): string | null {
  return lastErrorCode
}

function setRepairShiftActorError(next: string | null): void {
  if (lastErrorCode === next) return
  lastErrorCode = next
  listeners.forEach((listener) => listener())
}

function errorCode(error: unknown): string {
  const text = typeof error === 'string' ? error : error instanceof Error ? error.message : String(error ?? '')
  const match = text.match(/[A-Z][A-Z0-9_]{5,}/)
  return match ? match[0] : 'REPAIR_SHIFT_SESSION_UNAVAILABLE'
}

export interface RepairShiftActorBridge {
  repairs: { publishShiftActor(input: { staffId: string }): Promise<{ published: boolean; session?: unknown }> }
  modules: { fetchFromAdmin(): Promise<unknown> }
  staffAuth: {
    verifyCheckInPin(request: { staffId: string; branchId: string; pin: string }): Promise<{
      success: boolean
      source?: string
      reasonCode?: string
    }>
  }
}

/**
 * Publish the staff member on shift as the repair actor. A newly published actor
 * runs one modules read, where native finalizes repair access. Without a usable
 * check-in session (the till's sign-out forgets them) the error is kept for the
 * Repairs screen, which asks that person for their PIN.
 */
export async function ensureRepairShiftActor(
  bridge: RepairShiftActorBridge,
  staffId: string,
): Promise<{ ok: boolean; code: string | null }> {
  try {
    const answer = await bridge.repairs.publishShiftActor({ staffId })
    if (!answer?.published) {
      setRepairShiftActorSession(null)
      setRepairShiftActorError(null)
      return { ok: true, code: null }
    }
    const session = parseRepairShiftActorSession(answer.session)
    if (!session) throw new Error('REPAIR_SHIFT_SESSION_UNAVAILABLE')
    const changed = published?.sessionId !== session.sessionId
    if (changed) await bridge.modules.fetchFromAdmin().catch(() => undefined)
    setRepairShiftActorError(null)
    setRepairShiftActorSession(session)
    return { ok: true, code: null }
  } catch (error) {
    const code = errorCode(error)
    setRepairShiftActorSession(null)
    setRepairShiftActorError(code)
    return { ok: false, code }
  }
}

/**
 * The on-shift person confirms with their own PIN: the server check-in alone,
 * which records a new hosted session (nothing opens, closes or charges), then
 * the actor is published again.
 */
export async function renewRepairShiftActor(
  bridge: RepairShiftActorBridge,
  request: { staffId: string; branchId: string; pin: string },
): Promise<'renewed' | 'offline' | 'refused'> {
  let answer: { success: boolean; source?: string; reasonCode?: string }
  try {
    answer = await bridge.staffAuth.verifyCheckInPin(request)
  } catch {
    return 'offline'
  }
  if (!answer?.success) return answer?.reasonCode === 'check_in_unavailable' ? 'offline' : 'refused'
  if (answer.source !== 'server') return 'offline'
  const result = await ensureRepairShiftActor(bridge, request.staffId)
  return result.ok ? 'renewed' : 'offline'
}

export function isRealStaffId(value: unknown): value is string {
  return typeof value === 'string' && CANONICAL_UUID.test(value.trim())
}

export function parseRepairShiftActorSession(value: unknown): RepairShiftActorSession | null {
  if (typeof value !== 'object' || value === null) return null
  const candidate = value as Record<string, unknown>
  const text = (key: string) => (typeof candidate[key] === 'string' ? (candidate[key] as string).trim() : '')
  const session: RepairShiftActorSession = {
    sessionId: text('sessionId'),
    staffId: text('staffId'),
    staffName: text('staffName') || undefined,
    organizationId: text('organizationId'),
    branchId: text('branchId'),
    terminalId: text('terminalId'),
    expiresAt: text('expiresAt') || undefined,
  }
  if (!isRealStaffId(session.sessionId) || !isRealStaffId(session.staffId) || !session.terminalId) return null
  return session
}

export function getRepairShiftActorSession(): RepairShiftActorSession | null {
  return published
}

export function clearRepairShiftActor(): void {
  setRepairShiftActorSession(null)
  setRepairShiftActorError(null)
}

export function setRepairShiftActorSession(next: RepairShiftActorSession | null): void {
  const changed = published?.sessionId !== next?.sessionId || published?.staffId !== next?.staffId
  published = next
  if (changed) listeners.forEach((listener) => listener())
}

export function subscribeRepairShiftActorSession(listener: () => void): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

/**
 * The staff session repair traffic must carry: the published shift actor, else
 * the till's own session when that names a real staff member, else nothing.
 */
export function resolveRepairStaffSessionId(tillSession: unknown): string | null {
  if (published) return published.sessionId
  if (typeof tillSession !== 'object' || tillSession === null) return null
  const sessionId = (tillSession as { sessionId?: unknown }).sessionId
  return isRealStaffId(sessionId) ? (sessionId as string) : null
}
