import { useEffect, useRef, useState, useSyncExternalStore } from 'react'
import { openRepairs } from './right'
import { clearPausedIntakes } from './intake-drafts'
import { readRepairCards, repairCardHints, type RepairCardRow } from '../../../../../shared/types/repair-board'
import { getBridge } from '../../../lib/ipc-adapter'
import { offEvent, onEvent } from '../../../lib/event-bridge'
import { getSecureSessionSync } from '../../lib/secure-session-cache'
import type { RepairCacheChangedEvent, RepairScopeResetEvent } from './contracts'
import { shouldRefetchForRepairCacheReason } from './event-policy'
import { shortRepairReference } from './repairReference'
import { resolveRepairStaffSessionId, subscribeRepairShiftActorSession } from './shift-actor'

export function dashboardRepairSession() {
  return resolveRepairStaffSessionId(getSecureSessionSync())
}

const empty: RepairCardRow[] = []
const openArchive = () => window.dispatchEvent(new CustomEvent('pos:navigate-view', { detail: { view: 'repairs' } }))

export function useDashboardRepairs(enabled: boolean) {
  const session = useSyncExternalStore(subscribeRepairShiftActorSession, enabled ? dashboardRepairSession : () => null)
  const [unavailable, setUnavailable] = useState(false)
  const retry = useRef<(() => void) | null>(null)
  const [snapshot, setSnapshot] = useState<{
    session: string
    scope: string
    rows: RepairCardRow[]
    lastClosedAt: string | null
  } | null>(null)
  const reload = useRef<(() => void) | null>(null)
  useEffect(() => {
    setSnapshot(null)
    setUnavailable(false)
    if (!enabled || !session) {
      repairCardHints.clear()
      return
    }
    let request = 0
    const refresh = (opened = false) => {
      const ticket = ++request
      const current = () => ticket === request && session === dashboardRepairSession()
      let scope: string | undefined
      let lastClosedAt: string | null = null
      let serverCount: number | undefined
      let complete = true
      let useCache = false
      let cacheCount = 0
      const serverIds = new Set<string>()
      const localChanges = new Set<string>()
      // Use the existing native read permission. Never request a grant from
      // dashboard mount, check-in, or a module notification.
      const readPage = async (offset: number, limit: number) => {
        if (opened && offset === 0 && !useCache) await openRepairs(getBridge())
        if (!current()) return { count: 0, rows: [] }
        const page = await getBridge().repairs.list({
          staffSessionId: session, status: null, search: null, limit, offset,
          board: true, ...(useCache ? { cacheOnly: true } : {}),
        })
        if (!current()) return { count: 0, rows: [] }
        if (scope !== undefined && page.scopeToken !== scope) throw new Error('REPAIR_SCOPE_CHANGED')
        scope = page.scopeToken
        lastClosedAt = page.lastClosedAt ?? lastClosedAt
        cacheCount = page.pagination.count
        if (!useCache) {
          const count = page.boardServerCount
          if (page.source === 'local_cache') {
            complete = false
            useCache = true
          } else if (typeof count === 'number' && page.boardServerIds) {
            if (serverCount !== undefined && count !== serverCount) complete = false
            serverCount = count
            page.boardServerIds.forEach(id => serverIds.add(id))
            useCache = offset + limit >= count
          } else complete = false
        }
        for (const row of page.repairs) {
          if (row.syncState === 'queued' || row.syncState === 'conflict') localChanges.add(row.id)
        }
        return {
          // Local pages also contain tickets created or changed offline. Older
          // bridges only report rows cached so far, so probe past a full page.
          count: Math.max(page.pagination.count, serverCount ?? 0,
            offset + page.repairs.length + Number(!useCache && page.repairs.length === limit)),
          rows: page.repairs.map(row => repairCardHints.describe(session, {
            id: row.id,
            reference: shortRepairReference(row.displayNumber, ...row.aliases),
            device: row.safeDeviceLabel,
            version: row.optimisticVersion,
            updatedAt: row.updatedAt,
            closedAt: row.closedAt,
            status: row.status,
          })),
        }
      }
      void readRepairCards(readPage, current).then(async rows => {
        if (!current()) return
        if (!scope) return
        // A delivery from another till can move a cached active row to the
        // end while we page. Re-read the final local sort once if a row jumped
        // behind our cursor. Never restart the network scan or open a grant.
        if (serverIds.size && cacheCount > 50 && cacheCount <= 10_050 && rows.length < cacheCount) {
          useCache = true
          rows = await readRepairCards(readPage, current)
          if (!current()) return
        }
        // An incomplete read cannot disprove local work. Only a complete,
        // stable server enumeration can replace stale cached membership.
        const authoritative = complete && serverCount !== undefined && serverIds.size === serverCount
        const visible = authoritative ? rows.filter(row => serverIds.has(row.id) || localChanges.has(row.id)) : rows
        setSnapshot({ session, scope, rows: visible, lastClosedAt })
        setUnavailable(false)
      }).catch(() => {
        if (!current()) return
        setSnapshot(null)
        setUnavailable(true)
        if (opened) openArchive()
      })
    }
    reload.current = () => refresh()
    retry.current = () => {
      setUnavailable(false)
      refresh(true)
    }
    const changed = (event: RepairCacheChangedEvent) => {
      if (shouldRefetchForRepairCacheReason(event.reason)) refresh()
    }
    // The native cursor advances at successful local close too. Neither
    // generating a preview nor a midnight clock tick advances that cursor.
    const shiftChanged = () => refresh()
    let offline = typeof navigator !== 'undefined' && navigator.onLine === false
    const networkChanged = (event: { isOnline?: boolean }) => {
      if (event?.isOnline === true && offline) refresh()
      if (typeof event?.isOnline === 'boolean') offline = !event.isOnline
    }
    const reset = () => {
      request++
      clearPausedIntakes()
      repairCardHints.clear()
      setSnapshot(null)
      setUnavailable(true)
    }
    onEvent<RepairCacheChangedEvent>('repairs:cache-changed', changed)
    onEvent<RepairScopeResetEvent>('repairs:scope-reset', reset)
    onEvent('shift-updated', shiftChanged)
    onEvent('network:status', networkChanged)
    refresh()
    return () => {
      retry.current = null
      reload.current = null
      request++
      offEvent<RepairCacheChangedEvent>('repairs:cache-changed', changed)
      offEvent<RepairScopeResetEvent>('repairs:scope-reset', reset)
      offEvent('shift-updated', shiftChanged)
      offEvent('network:status', networkChanged)
    }
  }, [enabled, session])
  return {
    scopeToken: enabled && session && snapshot?.session === session ? snapshot.scope : null,
    lastClosedAt: enabled && session && snapshot?.session === session ? snapshot.lastClosedAt : null,
    refresh: () => reload.current?.(),
    rows: enabled && session && snapshot?.session === session ? snapshot.rows : empty,
    openAccess: enabled && (!session || unavailable) ? () => {
      if (session && retry.current) retry.current()
      else openArchive()
    } : undefined,
  }
}
