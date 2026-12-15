import { useCallback, useEffect, useRef, useState } from 'react'
import { storeLacksPlatforms, storeScope, useStoreLacks } from '../services/store-acquisitions'
import { posApiGet } from '../utils/api-helpers'

const BATCH_SIZE = 100
const CATALOG_ID = /^[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}$/i

type Platform = 'wolt' | 'efood' | 'box'
type ItemState =
  | { state: 'not_linked' }
  | { state: 'linked' }
  | { state: 'pending' | 'sent'; enabled: boolean; updated_at: string }

type PlatformItemAvailability = Map<Platform, Map<string, ItemState>>

interface LocalItemChange {
  enabled: boolean
  previousUpdates: Map<Platform, string>
  acknowledged: Set<Platform>
}

function availabilityIds(ids: string[]): string[] {
  return [...new Set(ids.filter(id => CATALOG_ID.test(id)))].sort()
}

function addPlatformRows(availability: PlatformItemAvailability, batch: string[], entries: unknown[]) {
  const requested = new Set(batch)
  for (const entry of entries) {
    if (!entry || typeof entry !== 'object' || !('plugin' in entry) || !('items' in entry)) continue
    const { plugin, items } = entry
    if ((plugin !== 'wolt' && plugin !== 'efood' && plugin !== 'box') || !Array.isArray(items)) continue

    const rows = availability.get(plugin) ?? new Map<string, ItemState>()
    availability.set(plugin, rows)
    for (const item of items) {
      if (!item || !requested.has(item.item_id)) continue
      const { item_id, state, enabled, updated_at } = item
      if (state === 'not_linked' || state === 'linked') {
        rows.set(item_id, { state })
      } else if ((state === 'pending' || state === 'sent') && typeof enabled === 'boolean' &&
        typeof updated_at === 'string') {
        rows.set(item_id, { state, enabled, updated_at })
      }
    }
  }
}

function recordLocalItemChange(
  availability: PlatformItemAvailability | null, id: string, enabled: boolean
): LocalItemChange {
  const previousUpdates = new Map<Platform, string>()
  for (const [plugin, rows] of availability ?? []) {
    const row = rows.get(id)
    if (row && (row.state === 'pending' || row.state === 'sent')) previousUpdates.set(plugin, row.updated_at)
  }
  return { enabled, previousUpdates, acknowledged: new Set() }
}

function reconcileLocalItemChanges(
  availability: PlatformItemAvailability, waiting: Map<string, LocalItemChange>, ids: string[]
) {
  for (const id of ids) {
    const change = waiting.get(id)
    if (!change) continue
    let stillWaiting = false
    for (const [plugin, rows] of availability) {
      const item = rows.get(id)
      if (!item || item.state === 'not_linked') continue
      if (item.state === 'linked') {
        // Paired with nothing queued: the server still sees the product on.
        if (change.enabled) change.acknowledged.add(plugin)
      // Matching an older receipt after a quick undo does not acknowledge the new write.
      } else if (item.enabled === change.enabled && item.updated_at !== change.previousUpdates.get(plugin)) {
        change.acknowledged.add(plugin)
      }
      if (!change.acknowledged.has(plugin)) stillWaiting = true
    }
    if (!stillWaiting) waiting.delete(id)
  }
}

function shouldPollAvailability(
  availability: PlatformItemAvailability | null, waiting: Map<string, LocalItemChange>, ids: string[]
): boolean {
  if (ids.some(id => waiting.has(id))) return true
  for (const rows of availability?.values() ?? []) {
    if (ids.some(id => rows.get(id)?.state === 'pending')) return true
  }
  return false
}

function platformStatusesFor(
  availability: PlatformItemAvailability | null, change: LocalItemChange | undefined, id: string, enabled: boolean
) {
  const statuses: { plugin: Platform; state: ItemState['state'] | 'awaitingSync' }[] = []
  for (const [plugin, rows] of availability ?? []) {
    const item = rows.get(id)
    if (!item) continue
    if (item.state === 'not_linked') {
      statuses.push({ plugin, state: item.state })
    } else if (change && !change.acknowledged.has(plugin)) {
      if (change.enabled === enabled) statuses.push({ plugin, state: 'awaitingSync' })
    } else if (item.state === 'linked' ? enabled : item.enabled === enabled) {
      statuses.push({ plugin, state: item.state })
    }
  }
  return statuses
}

async function fetchPlatformItemAvailability(
  ids: string[], isCurrent: () => boolean
): Promise<PlatformItemAvailability | null> {
  const availability: PlatformItemAvailability = new Map()
  for (let offset = 0; offset < ids.length; offset += BATCH_SIZE) {
    if (!isCurrent()) return null
    const batch = ids.slice(offset, offset + BATCH_SIZE)
    const response = await posApiGet<{ success: boolean; platforms: unknown[] }>(
      `/pos/platform-item-availability?ids=${encodeURIComponent(batch.join(','))}`,
    )
    if (!isCurrent()) return null
    if (response.status === 401 || response.status === 403 || response.status === 404) return new Map()
    const body = response.data
    if (!response.success || response.stale || body?.success !== true || !Array.isArray(body.platforms)) return null
    if (body.platforms.length === 0) return new Map()
    addPlatformRows(availability, batch, body.platforms)
  }
  return availability
}

const POLL_MS = 30_000
const FILTER_DEBOUNCE_MS = 200

export function usePlatformItemAvailability(visibleIds: string[], showProducts: boolean, online: boolean) {
  const lacksPlatforms = useStoreLacks(storeLacksPlatforms)
  const enabled = showProducts && !lacksPlatforms
  const idsKey = enabled ? availabilityIds(visibleIds).join(',') : ''
  const scope = storeScope()
  const [snapshot, setSnapshot] = useState<{ scope: string; availability: PlatformItemAvailability } | null>(null)
  const lastResult = useRef<PlatformItemAvailability | null>(null)
  const waiting = useRef(new Map<string, LocalItemChange>())
  const noPlatforms = useRef(false)
  const read = useRef<(delay?: number) => void>(() => {})

  useEffect(() => {
    waiting.current.clear()
    lastResult.current = null
    noPlatforms.current = false
    setSnapshot(null)
  }, [scope, lacksPlatforms])

  useEffect(() => {
    if (enabled) noPlatforms.current = false
  }, [enabled])

  useEffect(() => {
    if (!idsKey) return
    const ids = idsKey.split(',')
    let generation = 0
    let timer: ReturnType<typeof setTimeout> | undefined
    const canRead = () => online && !document.hidden && document.hasFocus() &&
      !storeLacksPlatforms() && storeScope() === scope

    const restart = (delay = FILTER_DEBOUNCE_MS) => {
      clearTimeout(timer)
      const current = ++generation
      if (noPlatforms.current || !canRead()) return
      const isCurrent = () => generation === current && canRead()
      const load = async () => {
        if (!isCurrent()) return
        const result = await fetchPlatformItemAvailability(ids, isCurrent).catch(() => null)
        if (!isCurrent()) return

        if (result) {
          lastResult.current = result
          if (result.size === 0) {
            noPlatforms.current = true
            waiting.current.clear()
            setSnapshot(null)
            return
          }
          reconcileLocalItemChanges(result, waiting.current, ids)
        }
        setSnapshot(result ? { scope, availability: result } : null)
        if (shouldPollAvailability(lastResult.current, waiting.current, ids)) {
          timer = setTimeout(load, POLL_MS)
        }
      }
      if (delay === 0) void load()
      else timer = setTimeout(load, delay)
    }

    // Filtering the visible list debounces reads while the cashier types.
    read.current = restart
    const onFocus = () => {
      noPlatforms.current = false
      restart()
    }
    const onBlur = () => {
      ++generation
      clearTimeout(timer)
    }
    const onVisibility = () => {
      if (document.hidden) onBlur()
      else onFocus()
    }
    window.addEventListener('focus', onFocus)
    window.addEventListener('blur', onBlur)
    document.addEventListener('visibilitychange', onVisibility)
    restart()
    return () => {
      ++generation
      clearTimeout(timer)
      read.current = () => {}
      window.removeEventListener('focus', onFocus)
      window.removeEventListener('blur', onBlur)
      document.removeEventListener('visibilitychange', onVisibility)
    }
  }, [idsKey, online, scope])

  const refresh = useCallback(() => {
    noPlatforms.current = false
    read.current()
  }, [])

  const itemChanged = (id: string, available: boolean) => {
    if (storeLacksPlatforms() || noPlatforms.current || storeScope() !== scope || !CATALOG_ID.test(id)) return
    waiting.current.set(id, recordLocalItemChange(lastResult.current, id, available))
    setSnapshot(current => current && { ...current })
    read.current(0)
  }

  const statusesFor = (id: string, available: boolean) => {
    const availability = enabled && online && snapshot?.scope === scope ? snapshot.availability : null
    return platformStatusesFor(availability, waiting.current.get(id), id, available)
  }

  return { statusesFor, refresh, itemChanged }
}
