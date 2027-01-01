import React, { useCallback, useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { RefreshCw, Loader2, AlertTriangle, WifiOff } from 'lucide-react'
import { posApiGet, posApiPost } from '../../utils/api-helpers'
import { POSGlassSwitch } from '../ui/pos-glass-components'
import { StatusLine, solidButton, type StatusTone } from './SettingsKit'
import { EfoodWeeklyScheduleEditor } from './EfoodWeeklyScheduleEditor'
import { BoxWeeklyScheduleEditor, type BoxScheduleSaveResult } from './BoxWeeklyScheduleEditor'
import { isValidBoxWeeklySchedule, type BoxWeeklySchedule } from '../../../../../shared/platforms/box-weekly-schedule'
import { boxAvailabilityError, boxAvailabilityFeedbackEnglish, boxAvailabilityFeedbackKey } from '../../../../../shared/platforms/box-availability-error'
import type { EfoodDaySchedule } from '../../services/efoodWeeklySchedule'
import { useEfoodPartner } from '../../hooks/useEfoodPartner'

const EFOOD_PLUGIN_ID = 'efood'

// efood accepts an open/close write at once, but its own status read can lag
// for many minutes. While any platform waits for that confirmation the list is
// re-read on a fixed cadence measured from when the wait began: after 30 s,
// then every 60 s, for at most 15 minutes. Manual refresh stays available.
const CONFIRMATION_FIRST_REFRESH_MS = 30_000
const CONFIRMATION_REFRESH_INTERVAL_MS = 60_000
const CONFIRMATION_REFRESH_WINDOW_MS = 15 * 60_000

export interface Platform {
  plugin_id: string
  name: string
  open: boolean | null
  controllable: boolean
  auto_open?: boolean
  wolt_availability_mode?: 'manual' | 'shifts' | 'off' | 'off_pending'
  last_requested_open?: boolean | null
  wolt_weekly_schedule_unavailable?: true
  last_requested_at?: string | null
  weekly_schedule?: BoxWeeklySchedule | null
  weekly_schedule_at?: string | null
  weekly_schedule_revision?: string
  weekly_schedule_pending?: boolean
  box_follow_up_error?: 'provider_rejected' | 'box_throttled'
  /** Wolt-only: true when the provider is online AND actually taking orders right now. */
  accepting_orders?: boolean | null
  reason?: string | null
  checked_at?: string | null
  /**
   * efood: the provider accepted the change but its status has not caught up
   * yet. While true, `open` is the REQUESTED state, not a confirmed one.
   */
  pending?: boolean
  /**
   * efood: end of the current closure as Athens local wall time
   * 'YYYY-MM-DDTHH:mm:ss' (no offset), present while an efood closure interval
   * keeps the store closed.
   */
  closed_until?: string | null
  /**
   * efood: the status code of the closure in force as efood reports it, e.g.
   * 'close_indefinite' (a bounded machine code, or null when it is not one).
   */
  closure_status?: string | null
}

// The API helper (posApiFetch) already unwraps the HTTP envelope into
// `response.data`, so the route's own JSON body — {success, platforms} /
// {success, platform} — is `response.data` directly, not `response.data.data`.
interface PlatformsListBody {
  success?: boolean
  platforms?: Platform[]
  error?: string
}

interface PlatformActionBody {
  success?: boolean
  platform?: Platform
  error?: string
}

type PendingAction = 'open' | 'close' | 'automation' | 'schedule'
type PlatformChange =
  | { open: boolean }
  | { auto_open: boolean }
  | { weekly_schedule: BoxWeeklySchedule; expected_schedule_revision: string }

// The backend returns this exact marker only for a proved provider 403 on a
// platform write (HTTP 502 {success:false, error:'provider_forbidden'}); the
// Tauri IPC transport embeds it as "provider_forbidden (HTTP 502): ...", the
// same wrapping used for MODULE_REQUIRED. Never inferred from a bare 403.
function isProviderForbiddenError(error?: string | null): boolean {
  return typeof error === 'string' && /^provider_forbidden(?:$| \(HTTP 502\)(?::|$))/.test(error)
}

// efood refused the change itself (HTTP 502 {success:false,
// error:'provider_rejected'}), wrapped by the IPC transport the same way.
// Nothing changed at the provider, so the previous status is still accurate.
function isProviderRejectedError(error?: string | null): boolean {
  return typeof error === 'string' && /^provider_rejected(?:$| \(HTTP 502\)(?::|$))/.test(error)
}

// Accepted by the provider but not yet reflected in its status. Without a
// requested open/closed state there is nothing to wait for.
function isAwaitingProvider(platform: Platform): boolean {
  return platform.pending === true && typeof platform.open === 'boolean'
}

// efood closure reasons, sent with `open === false`. Each already says how the
// closure ends, so the status reads Closed with that explanation and never
// Opening…/Closing…, even while `pending` keeps the re-read loop running.
//  - closed_until_day_start: closed by the POS or the Z report until the first
//    cashier check-in; `closed_until` is only a distant safety bound, not shown.
//  - reopens_at_opening: ends when opening hours start, at `closed_until`.
const CLOSED_UNTIL_DAY_START_REASON = 'closed_until_day_start'
const REOPENS_AT_OPENING_REASON = 'reopens_at_opening'

function hasClosureReason(platform: Platform): boolean {
  return platform.open === false
    && (platform.reason === CLOSED_UNTIL_DAY_START_REASON || platform.reason === REOPENS_AT_OPENING_REASON)
}

const CLOSED_UNTIL_PATTERN = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2}))?$/

const padTwo = (value: number): string => String(value).padStart(2, '0')

// `closed_until` is Athens wall time with no offset, so its components are read
// as written: `new Date(string)` would reinterpret them in this register's
// timezone. Ends today: "HH:mm"; any other day: short weekday + "HH:mm".
// A malformed value shows nothing rather than a wrong time.
function formatClosedUntil(value: string | null | undefined, language: string | undefined): string | null {
  if (typeof value !== 'string') return null
  const match = CLOSED_UNTIL_PATTERN.exec(value)
  if (!match) return null
  const [, yearText, monthText, dayText, hourText, minuteText, secondText] = match
  if (Number(hourText) > 23 || Number(minuteText) > 59 || Number(secondText ?? '0') > 59) return null

  const year = Number(yearText)
  const month = Number(monthText)
  const day = Number(dayText)
  const calendarDay = new Date(Date.UTC(year, month - 1, day))
  if (
    calendarDay.getUTCFullYear() !== year
    || calendarDay.getUTCMonth() !== month - 1
    || calendarDay.getUTCDate() !== day
  ) {
    return null
  }

  const time = `${hourText}:${minuteText}`
  const now = new Date()
  const today = `${now.getFullYear()}-${padTwo(now.getMonth() + 1)}-${padTwo(now.getDate())}`
  if (`${yearText}-${monthText}-${dayText}` === today) return time

  let weekday: string
  try {
    weekday = calendarDay.toLocaleDateString(language, { weekday: 'short', timeZone: 'UTC' })
  } catch {
    // An unusable language tag must not hide when the closure ends.
    weekday = calendarDay.toLocaleDateString(undefined, { weekday: 'short', timeZone: 'UTC' })
  }
  return `${weekday} ${time}`
}

const REASON_DEFAULTS: Record<string, { key: string; defaultValue: string }> = {
  box_automation_unconfirmed: {
    key: 'settings.platforms.box.automationUnconfirmed',
    defaultValue: 'Could not confirm the setting was saved. Refresh to check.',
  },
  box_request_unconfirmed: {
    key: 'settings.platforms.box.requestUnconfirmed',
    defaultValue: 'Could not confirm the request. Check the shop in BOX Merchant.',
  },
  module_disabled: {
    key: 'settings.platforms.reason.moduleDisabled',
    defaultValue: 'A required module is not enabled on this register.',
  },
  unsupported: {
    key: 'settings.platforms.reason.unsupported',
    defaultValue: 'This platform cannot be opened or closed from here.',
  },
  wrong_terminal: {
    key: 'settings.platforms.reason.wrongTerminal',
    defaultValue: 'Manage this platform from its assigned register.',
  },
  production_not_connected: {
    key: 'settings.platforms.reason.productionNotConnected',
    defaultValue: 'This platform is not connected to a live store yet.',
  },
  provider_unavailable: {
    key: 'settings.platforms.reason.providerUnavailable',
    defaultValue: 'The platform is temporarily unavailable.',
  },
  busy: {
    key: 'settings.platforms.reason.busy',
    defaultValue: 'The platform is busy. Try again shortly.',
  },
  outcome_unknown: {
    key: 'settings.platforms.reason.outcomeUnknown',
    defaultValue: 'Status unknown. Refresh to check again.',
  },
  provider_forbidden: {
    key: 'settings.platforms.reason.providerForbidden',
    defaultValue:
      'The platform rejected this change (403). Use its app and ask its support to check API store-status permissions.',
  },
  outside_hours: {
    key: 'settings.platforms.reason.outsideHours',
    defaultValue: 'Online, but outside the scheduled ordering hours — not receiving orders.',
  },
  awaiting_provider_confirmation: {
    key: 'settings.platforms.reason.awaitingProviderConfirmation',
    defaultValue: 'The platform accepted the change. Its status can take a few minutes to update.',
  },
  provider_rejected: {
    key: 'settings.platforms.reason.providerRejected',
    defaultValue:
      "The platform refused this change. Outside opening hours, try again during them or use the platform's own app.",
  },
  provider_reports_closed: {
    key: 'settings.platforms.reason.providerReportsClosed',
    defaultValue: "The platform reports the store as closed. Check the platform's tablet or app.",
  },
  [CLOSED_UNTIL_DAY_START_REASON]: {
    key: 'settings.platforms.reason.closedUntilDayStart',
    defaultValue: 'Opens automatically when the first cashier checks in.',
  },
  // efood closed the store again after accepting an open: while its Partner
  // app is disconnected it keeps the store closed, whatever the API is told.
  closed_by_provider: {
    key: 'settings.platforms.reason.closedByProvider',
    defaultValue:
      'efood closed the store again after accepting the open. This usually means the efood Partner app is disconnected: open it, or ask efood to stop requiring a device.',
  },
  // reopens_at_opening is worded in describeReason: it needs the opening time.
}

export const PlatformsSection: React.FC = () => {
  const { t, i18n } = useTranslation()
  const [platforms, setPlatforms] = useState<Platform[]>([])
  const [woltDetail, setWoltDetail] = useState<Platform | null>(null)
  const [woltDetailFailed, setWoltDetailFailed] = useState(false)
  const [woltAutomationUnconfirmed, setWoltAutomationUnconfirmed] = useState(false)
  const woltListed = useRef(false)
  const woltReadGeneration = useRef(0)
  const [box, setBox] = useState<Platform | null>(null)
  const [boxDetailFailed, setBoxDetailFailed] = useState(false)
  const [boxBusy, setBoxBusy] = useState(false)
  const boxListed = useRef(false)
  const boxReadGeneration = useRef(0)
  const [lastKnownOpen, setLastKnownOpen] = useState<Record<string, boolean>>({})
  const [isLoading, setIsLoading] = useState(true)
  const [isRefreshing, setIsRefreshing] = useState(false)
  const [loadFailed, setLoadFailed] = useState(false)
  const [pending, setPending] = useState<Record<string, PendingAction>>({})
  const [uncertain, setUncertain] = useState<Record<string, boolean>>({})
  const [isOnline, setIsOnline] = useState<boolean>(
    typeof navigator === 'undefined' || navigator.onLine !== false,
  )
  const [weeklyScheduleOpenFor, setWeeklyScheduleOpenFor] = useState<string | null>(null)
  // Lifted above the editor so an outstanding (unconfirmed) efood schedule
  // write survives closing and reopening the "Weekly hours" panel.
  const [efoodPendingSchedule, setEfoodPendingSchedule] = useState<EfoodDaySchedule[] | null>(null)
  // Bumped whenever a write comes back accepted-but-unconfirmed, so the
  // automatic re-read cadence restarts for that newest change.
  const [confirmationWaitRestarts, setConfirmationWaitRestarts] = useState(0)
  // efood Partner (Live Orders) hosted in the POS: its two local switches.
  const efoodPartner = useEfoodPartner()

  // Refs (not React state) so races are resolved deterministically and are not
  // sensitive to whether a re-render has happened yet:
  //  - listGenerationRef: every loadPlatforms() call claims the next number; a
  //    response is applied only if it is still the newest in flight, so an
  //    older/slower GET can never clobber a newer one.
  //  - mutationGenerationRef: bumped once when a toggle starts and once when it
  //    finishes. A refresh snapshots this map at request time; on response, any
  //    plugin whose counter is odd (mutation still in flight) or has moved since
  //    the snapshot (a mutation started and/or finished meanwhile) keeps its
  //    current in-memory value instead of being overwritten by the refresh.
  //  - inFlightRef: blocks a second toggle on the same plugin from starting
  //    before React has had a chance to re-render the disabled control.
  //  - confirmationWaitStartedAtRef: when the current wait for provider
  //    confirmation began (Date.now()), or null while nothing is waiting.
  const listGenerationRef = useRef(0)
  const mutationGenerationRef = useRef<Record<string, number>>({})
  const inFlightRef = useRef<Set<string>>(new Set())
  const mountedRef = useRef(true)
  const confirmationWaitStartedAtRef = useRef<number | null>(null)

  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  const loadBoxDetails = useCallback(async (placeholder?: Platform) => {
    if (!boxListed.current) return false
    const read = ++boxReadGeneration.current
    const mutation = mutationGenerationRef.current.box || 0
    if (placeholder) {
      setBox(previous => previous ?? placeholder)
    }
    const response = await posApiGet<PlatformsListBody>('/pos/platforms?plugin_id=box').catch(() => null)
    const generation = mutationGenerationRef.current.box || 0
    if (!mountedRef.current || read !== boxReadGeneration.current || generation !== mutation) return false
    const received = response?.data?.platforms?.find(entry => entry.plugin_id === 'box')
    if (!response?.success || response.data?.success === false || !received
      || (!received.controllable && !['unsupported', 'wrong_terminal', 'module_disabled'].includes(received.reason ?? ''))
      || (received.controllable && !received.weekly_schedule_revision)) {
      setBoxDetailFailed(true)
      return false
    }
    if (generation % 2 === 1) return false
    setBox(previous => received.controllable ? received : { ...previous, ...received })
    setBoxDetailFailed(false)
    setBoxBusy(false)
    return received.controllable && Boolean(received.weekly_schedule_revision)
  }, [])

  const loadWoltDetails = useCallback(async (afterManualAction = false) => {
    const read = ++woltReadGeneration.current
    const mutation = mutationGenerationRef.current.wolt || 0
    const response = await posApiGet<PlatformsListBody>('/pos/platforms?plugin_id=wolt').catch(() => null)
    if (!mountedRef.current || read !== woltReadGeneration.current ||
      mutation % 2 || mutation !== (mutationGenerationRef.current.wolt || 0)) return false
    const row = response?.data?.platforms?.find(entry => entry.plugin_id === 'wolt')
    if (!response?.success || response.data?.success === false || !row ||
      (row.weekly_schedule != null && !isValidBoxWeeklySchedule(row.weekly_schedule))) {
      setWoltDetailFailed(true)
      return false
    }
    setWoltDetail(row)
    if (row.wolt_availability_mode || afterManualAction) {
      setPlatforms(current => current.map(entry => entry.plugin_id === 'wolt' ? row : entry))
      if (typeof row.open === 'boolean') {
        const observed = row.open
        setLastKnownOpen(current => ({ ...current, wolt: observed }))
      }
      if (typeof row.open === 'boolean' || row.reason === 'wolt_request_unconfirmed') {
        setUncertain(current => current.wolt ? { ...current, wolt: false } : current)
      }
    }
    setWoltDetailFailed(false)
    return Boolean(row.controllable && row.weekly_schedule_revision && row.weekly_schedule)
  }, [])

  const loadPlatforms = useCallback(async (options?: { refresh?: boolean }) => {
    const myGeneration = ++listGenerationRef.current
    const mutationSnapshot = { ...mutationGenerationRef.current }

    if (options?.refresh) {
      setIsRefreshing(true)
    } else {
      setIsLoading(true)
    }

    let response: Awaited<ReturnType<typeof posApiGet<PlatformsListBody>>> | null = null
    try {
      response = await posApiGet<PlatformsListBody>('/pos/platforms')
    } catch {
      response = { success: false }
    }

    if (!mountedRef.current || myGeneration !== listGenerationRef.current) return

    const body = response.data
    const incoming = body?.platforms
    const legacyOk = response.success && body?.success !== false && Array.isArray(incoming)
    if (legacyOk && incoming.some(entry => entry.plugin_id === 'wolt' && entry.controllable)) {
      woltListed.current = true
      const mutation = mutationGenerationRef.current.wolt || 0
      if (!(mutation % 2) && mutation === (mutationSnapshot.wolt || 0)) void loadWoltDetails()
    } else {
      ++woltReadGeneration.current
      if (legacyOk && woltListed.current) {
        mutationGenerationRef.current.wolt = (mutationGenerationRef.current.wolt || 0) + 2
        woltListed.current = false
      }
      setWoltAutomationUnconfirmed(false)
      setWoltDetail(null)
      setWoltDetailFailed(false)
    }
    const announcedBox = legacyOk ? incoming.find(entry => entry.plugin_id === 'box') : undefined
    if (announcedBox) {
      boxListed.current = true
      void loadBoxDetails(announcedBox)
    } else if (legacyOk && boxListed.current) {
      boxListed.current = false
      ++boxReadGeneration.current
      // Invalidate a write without changing its in-flight parity.
      mutationGenerationRef.current.box = (mutationGenerationRef.current.box || 0) + 2
      setBox(previous => previous?.controllable ? { ...previous, controllable: false } : previous)
      setBoxDetailFailed(true)
      setBoxBusy(false)
    }
    if (!legacyOk) {
      // A failed read started before a toggle cannot invalidate the newer
      // confirmed write (or hide the operator's pending/unknown recovery UI).
      const supersededByMutation = Object.entries(mutationGenerationRef.current)
        .some(([pluginId, generation]) => pluginId !== 'box' && (generation % 2 === 1
          || generation !== (mutationSnapshot[pluginId] || 0)))
      if (!supersededByMutation) {
        setLoadFailed(true)
      } else {
        setPlatforms(current => current.map(entry => {
          const generation = mutationGenerationRef.current[entry.plugin_id] || 0
          return generation % 2 === 1 || generation !== (mutationSnapshot[entry.plugin_id] || 0)
            ? entry
            : { ...entry, open: null, pending: false, closed_until: null, reason: 'provider_unavailable' }
        }))
      }
      setIsLoading(false)
      setIsRefreshing(false)
      return
    }

    const list = incoming.filter(entry => entry.plugin_id !== 'box')
    setLoadFailed(false)
    setPlatforms((current) => {
      const stalePluginIds = new Set(
        Object.keys(mutationGenerationRef.current).filter((pluginId) => {
          const generation = mutationGenerationRef.current[pluginId] || 0
          const isMidMutation = generation % 2 === 1
          const movedSinceSnapshot = generation !== (mutationSnapshot[pluginId] || 0)
          return isMidMutation || movedSinceSnapshot
        }),
      )
      const incomingIds = new Set(list.map(entry => entry.plugin_id))
      const next = list.map((incoming) => {
        if (!stalePluginIds.has(incoming.plugin_id)) return incoming
        const existing = current.find((entry) => entry.plugin_id === incoming.plugin_id)
        return existing ?? incoming
      })
      // A newer server-confirmed mutation also supersedes an older list that
      // omitted its row. A fresh read with no intervening mutation can remove
      // revoked acquisitions normally.
      return next.concat(current.filter(entry => stalePluginIds.has(entry.plugin_id)
        && !incomingIds.has(entry.plugin_id)))
    })
    setUncertain((current) => {
      const next = { ...current }
      for (const incoming of list) {
        const generation = mutationGenerationRef.current[incoming.plugin_id] || 0
        const isMidMutation = generation % 2 === 1
        const movedSinceSnapshot = generation !== (mutationSnapshot[incoming.plugin_id] || 0)
        if (!isMidMutation && !movedSinceSnapshot) {
          delete next[incoming.plugin_id]
        }
      }
      return next
    })
    setIsLoading(false)
    setIsRefreshing(false)
    return true
  }, [loadBoxDetails, loadWoltDetails])

  useEffect(() => {
    void loadPlatforms()
  }, [loadPlatforms])

  useEffect(() => {
    const handleOnline = () => {
      setIsOnline(true)
      void loadPlatforms({ refresh: true })
    }
    const handleOffline = () => setIsOnline(false)
    const handleFocus = () => {
      if (navigator.onLine !== false) void loadPlatforms({ refresh: true })
    }
    window.addEventListener('online', handleOnline)
    window.addEventListener('offline', handleOffline)
    window.addEventListener('focus', handleFocus)
    return () => {
      window.removeEventListener('online', handleOnline)
      window.removeEventListener('offline', handleOffline)
      window.removeEventListener('focus', handleFocus)
    }
  }, [loadPlatforms])

  const anyAwaitingProvider = platforms.some(isAwaitingProvider)

  useEffect(() => {
    if (!anyAwaitingProvider) {
      confirmationWaitStartedAtRef.current = null
      return undefined
    }
    if (confirmationWaitStartedAtRef.current === null) {
      confirmationWaitStartedAtRef.current = Date.now()
    }
    if (!isOnline) return undefined

    const startedAt = confirmationWaitStartedAtRef.current
    const elapsed = Date.now() - startedAt
    // Re-read n is due 30 s + n × 60 s after the wait began. Resuming (after
    // reconnecting, say) continues at the next slot still ahead, and nothing
    // is scheduled past the window.
    let slot = elapsed < CONFIRMATION_FIRST_REFRESH_MS
      ? 0
      : Math.floor((elapsed - CONFIRMATION_FIRST_REFRESH_MS) / CONFIRMATION_REFRESH_INTERVAL_MS) + 1
    let timer: ReturnType<typeof setTimeout> | undefined

    const scheduleNext = () => {
      const dueAfter = CONFIRMATION_FIRST_REFRESH_MS + slot * CONFIRMATION_REFRESH_INTERVAL_MS
      if (dueAfter > CONFIRMATION_REFRESH_WINDOW_MS) return
      const delay = Math.min(
        Math.max(dueAfter - (Date.now() - startedAt), 0),
        CONFIRMATION_REFRESH_INTERVAL_MS,
      )
      timer = setTimeout(() => {
        timer = undefined
        slot += 1
        if (navigator.onLine !== false) void loadPlatforms({ refresh: true })
        scheduleNext()
      }, delay)
    }

    scheduleNext()
    return () => {
      if (timer !== undefined) clearTimeout(timer)
    }
  }, [anyAwaitingProvider, isOnline, confirmationWaitRestarts, loadPlatforms])

  const setPlatform = (pluginId: string, next: Platform) => {
    if (pluginId === 'box') {setBox(next); return}
    setPlatforms((current) =>
      current.map((entry) => (entry.plugin_id === pluginId ? next : entry)),
    )
  }

  const handleChange = async (platform: Platform, change: PlatformChange): Promise<BoxScheduleSaveResult | undefined> => {
    const isBox = platform.plugin_id === 'box'
    const woltSetting = platform.plugin_id === 'wolt' && !('open' in change)
    if (platform.plugin_id === 'wolt' && 'open' in change && change.open &&
      (platform.wolt_availability_mode === 'off' || platform.wolt_availability_mode === 'off_pending')) return
    if (!isOnline || (isBox && !boxListed.current) || inFlightRef.current.has(platform.plugin_id)) return
    inFlightRef.current.add(platform.plugin_id)
    const mutation = (mutationGenerationRef.current[platform.plugin_id] || 0) + 1
    mutationGenerationRef.current[platform.plugin_id] = mutation
    const canApply = () => mountedRef.current && (!isBox || (boxListed.current && mutationGenerationRef.current.box === mutation)) &&
      (platform.plugin_id !== 'wolt' || (woltListed.current && mutationGenerationRef.current.wolt === mutation))

    if (platform.open !== null) {
      setLastKnownOpen((current) => ({ ...current, [platform.plugin_id]: platform.open === true }))
    }
    const action: PendingAction = 'weekly_schedule' in change ? 'schedule'
      : 'auto_open' in change ? 'automation' : change.open ? 'open' : 'close'
    setPending((current) => ({ ...current, [platform.plugin_id]: action }))
    setUncertain((current) => ({ ...current, [platform.plugin_id]: false }))
    if (isBox) setBoxBusy(false)
    if (woltSetting && action === 'automation') setWoltAutomationUnconfirmed(false)

    let readWoltAfterAction = false
    const showUnconfirmedChange = () => {
      if (woltSetting) {
        if (action === 'automation') setWoltAutomationUnconfirmed(true)
        return
      }
      if (platform.plugin_id === 'box') {
        setPlatform(platform.plugin_id, {
          ...platform,
          reason: action === 'automation' ? 'box_automation_unconfirmed' : 'box_request_unconfirmed',
        })
        return
      }
      readWoltAfterAction = platform.plugin_id === 'wolt'
      setPlatform(platform.plugin_id, {
        ...platform,
        open: null,
        pending: false,
        closed_until: null,
        reason: 'outcome_unknown',
      })
      setUncertain((current) => ({ ...current, [platform.plugin_id]: true }))
    }

    try {
      const response = await posApiPost<PlatformActionBody>(isBox || woltSetting ? `/pos/platforms?plugin_id=${platform.plugin_id}` : '/pos/platforms', {
        plugin_id: platform.plugin_id,
        ...change,
      })
      if (!canApply()) return
      const body = response.data

      if (response.success && body?.success !== false && body?.platform) {
        const next = body.platform
        if (woltSetting) {
          if (next.plugin_id !== 'wolt' ||
            ('auto_open' in change && (next.auto_open !== change.auto_open ||
              (change.auto_open ? next.wolt_availability_mode !== 'shifts' : next.wolt_availability_mode !== 'off' || next.open !== false))) ||
            ('weekly_schedule' in change && (next.weekly_schedule_pending === true || !isValidBoxWeeklySchedule(next.weekly_schedule) || !next.weekly_schedule_revision))) {
            if (action === 'automation') setWoltAutomationUnconfirmed(true)
            return 'failed'
          }
          setWoltDetail(next)
          if (next.wolt_availability_mode) setPlatform('wolt', next)
          setWoltDetailFailed(false)
        } else {
          setPlatform(platform.plugin_id, next)
        }
        setUncertain((current) => ({ ...current, [platform.plugin_id]: false }))
        if (!isBox && isAwaitingProvider(next)) {
          // Accepted, but not yet visible in the provider's status: restart the
          // automatic re-read cadence from this newest change.
          confirmationWaitStartedAtRef.current = Date.now()
          setConfirmationWaitRestarts((current) => current + 1)
        }
        return 'saved'
      }

      const boxError = isBox || woltSetting
        ? boxAvailabilityError(body?.error) ?? boxAvailabilityError(response.error) : undefined
      if (action === 'schedule') return boxError ?? 'failed'
      if (woltSetting) {
        setWoltAutomationUnconfirmed(true)
        return
      }
      if (boxError === 'busy' && (action === 'open' || action === 'close')) {
        setBoxBusy(true)
        return
      }
      if (boxError === 'busy' || boxError === 'provider_rejected') {
        setPlatform(platform.plugin_id, boxError === 'provider_rejected'
          && ['box_request_unconfirmed', 'outcome_unknown', 'box_throttled'].includes(platform.reason ?? '')
          ? { ...platform, box_follow_up_error: boxError }
          : { ...platform, reason: boxError })
        return
      }

      if (action === 'automation') {
        showUnconfirmedChange()
        return
      }

      if (isProviderForbiddenError(response.error) || isProviderForbiddenError(body?.error)) {
        // A proved provider refusal, not an unconfirmed request: status stays
        // Unknown (the write did not take effect) but this is not the generic
        // "could not confirm" uncertainty banner.
        setPlatform(platform.plugin_id, {
          ...platform,
          open: null,
          pending: false,
          closed_until: null,
          reason: 'provider_forbidden',
        })
        setUncertain((current) => ({ ...current, [platform.plugin_id]: false }))
        return
      }

      if (platform.plugin_id !== 'box' && (isProviderRejectedError(response.error) || isProviderRejectedError(body?.error))) {
        // efood refused the change outright, so nothing changed there: keep the
        // previous status (not Unknown) and say why, without the uncertainty banner.
        setPlatform(platform.plugin_id, { ...platform, reason: 'provider_rejected' })
        setUncertain((current) => ({ ...current, [platform.plugin_id]: false }))
        return
      }

      // The action's outcome could not be confirmed: show Unknown rather than
      // claiming the previous open/closed value is still accurate.
      showUnconfirmedChange()
    } catch {
      if (!canApply()) return
      if (action === 'schedule') return 'failed'
      showUnconfirmedChange()
    } finally {
      const refreshBox = isBox && !canApply()
      mutationGenerationRef.current[platform.plugin_id] =
        (mutationGenerationRef.current[platform.plugin_id] || 0) + 1
      inFlightRef.current.delete(platform.plugin_id)
      if (mountedRef.current) {
        setPending((current) => {
          const next = { ...current }
          delete next[platform.plugin_id]
          return next
        })
        if (refreshBox) void loadBoxDetails()
        if (woltListed.current && (readWoltAfterAction || (woltSetting && action === 'automation'))) void loadWoltDetails(readWoltAfterAction)
      }
    }
  }

  const describeReason = (reason: string | null | undefined, closureEndTime: string | null): string | null => {
    if (!reason) return null
    if (reason === REOPENS_AT_OPENING_REASON) {
      // The sentence is about the opening time; without a readable one, say
      // nothing rather than an incomplete "Opens automatically at".
      return closureEndTime
        ? t('settings.platforms.reason.reopensAtOpening', {
            time: closureEndTime,
            defaultValue: 'Opens automatically at {{time}}.',
          })
        : null
    }
    const entry = REASON_DEFAULTS[reason]
    return entry
      ? t(entry.key, entry.defaultValue)
      : t('settings.platforms.reason.outcomeUnknown', 'Status unknown. Refresh to check again.')
  }

  const statusLabel = (open: boolean | null): string =>
    open === true
      ? t('settings.platforms.status.open', 'Open')
      : open === false
        ? t('settings.platforms.status.closed', 'Closed')
        : t('settings.platforms.status.unknown', 'Unknown')

  // One status line per platform (wave 7Ε): open = ok, closed = idle, unknown = warn.
  const statusTone = (open: boolean | null): StatusTone =>
    open === true ? 'ok' : open === false ? 'idle' : 'warn'

  return (
    <div id="settings-section-platforms" className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        {/* The pane title (the rail label) names the section; this line only explains it. */}
        <p className="min-w-0 text-sm liquid-glass-modal-text-muted">
          {t(
            'settings.platforms.helpText',
            'Open or close connected delivery platforms for this store',
          )}
        </p>
        <button
          type="button"
          onClick={() => void loadPlatforms({ refresh: true })}
          disabled={isLoading || isRefreshing}
          className={solidButton('secondary', 'md')}
        >
          <RefreshCw className={`h-4 w-4 ${isRefreshing ? 'animate-spin' : ''}`} />
          {t('settings.platforms.refresh', 'Refresh')}
        </button>
      </div>

      <p className="text-sm liquid-glass-modal-text-muted">
        {t(
          'settings.platforms.manualClosureNote',
          'efood opens automatically when the first cashier checks in and closes when the Z report is issued. Closing it here keeps it closed until the next check-in, unless you open it again.',
        )}
      </p>

      {!isOnline && (
        <div className="pos-notice pos-notice--warn">
          <WifiOff className="pos-notice__icon h-5 w-5" />
          <span className="text-sm liquid-glass-modal-text">
            {t(
              'settings.platforms.offline',
              'This register is offline. Reconnect to open or close platforms.',
            )}
          </span>
        </div>
      )}

      {!isLoading && loadFailed && (
        <div role="alert" className="pos-notice pos-notice--bad">
          <AlertTriangle className="pos-notice__icon h-5 w-5" />
          <span className="text-sm">{t('settings.platforms.loadFailed', 'Could not load platforms')}</span>
        </div>
      )}
      {isLoading ? (
        <div className="flex items-center justify-center gap-2 py-8 text-sm liquid-glass-modal-text-muted">
          <Loader2 className="h-5 w-5 animate-spin" />
          {t('settings.platforms.loading', 'Loading platforms...')}
        </div>
      ) : loadFailed && !box ? null : platforms.length === 0 && !box ? (
        <section className="pos-group">
          <div className="pos-row">
            <div className="pos-row__label">
              <span className="pos-row__title">{t('settings.platforms.empty', 'No delivery platforms connected')}</span>
              <span className="pos-row__help">
                {t(
                  'settings.platforms.emptyHelp',
                  'Connect a delivery platform from the admin dashboard to manage it here.',
                )}
              </span>
            </div>
          </div>
        </section>
      ) : (
        <div className="space-y-4">
          {[...(loadFailed ? [] : platforms), ...(box ? [box] : [])].map((platform) => {
            const isBox = platform.plugin_id === 'box'
            const isWolt = platform.plugin_id === 'wolt'
            const settings = isWolt ? woltDetail : platform
            const woltMode = isWolt ? platform.wolt_availability_mode ?? settings?.wolt_availability_mode : undefined
            const woltHeld = woltMode === 'off' || woltMode === 'off_pending'
            const woltCloseUnconfirmed = woltHeld && (woltMode === 'off_pending' || platform.open !== false)
            const canEditWoltWeek = isWolt && Boolean(settings?.weekly_schedule && settings.weekly_schedule_revision)
            const boxActionTime = isBox && platform.last_requested_at ? Date.parse(platform.last_requested_at) : NaN
            const action = pending[platform.plugin_id]
            const isPending = Boolean(action)
            const awaitingProvider = isAwaitingProvider(platform)
            const closureExplained = hasClosureReason(platform)
            const showConfirmationLabel = awaitingProvider && !closureExplained
            // An accepted change that the provider has yet to reflect is not
            // an unconfirmed outcome, so it never carries the uncertainty banner.
            const isUncertain = Boolean(uncertain[platform.plugin_id]) && !awaitingProvider
            const closureEndTime =
              platform.open === false ? formatClosedUntil(platform.closed_until, i18n?.language) : null
            const reason = isBox && boxDetailFailed && platform.reason === 'unsupported' ? null : platform.reason
            const boxMessageKey = isBox && reason && ['box_request_unconfirmed', 'outcome_unknown', 'provider_rejected', 'busy', 'box_throttled'].includes(reason)
              ? boxAvailabilityFeedbackKey(reason) : null
            const boxActionMessage = boxMessageKey ? t(boxMessageKey, boxAvailabilityFeedbackEnglish[boxMessageKey]) : null
            const boxFollowUpKey = isBox && platform.box_follow_up_error ? boxAvailabilityFeedbackKey(platform.box_follow_up_error) : null
            const woltUnavailable = isWolt && platform.controllable && (woltDetailFailed || (woltDetail?.weekly_schedule === null && !canEditWoltWeek))
            const woltScheduleUnavailable = woltDetail?.wolt_weekly_schedule_unavailable === true ||
              (typeof woltDetail?.open === 'boolean' && woltDetail.weekly_schedule === null)
            const hasCardHints = (isBox && (boxDetailFailed || boxFollowUpKey || boxBusy || platform.controllable))
              || (isWolt && woltAutomationUnconfirmed) || woltUnavailable || woltCloseUnconfirmed || woltMode === 'manual'
            const requestAt = isWolt && reason === 'wolt_request_unconfirmed' && platform.last_requested_at ? Date.parse(platform.last_requested_at) : NaN
            const reasonText = Number.isFinite(requestAt) && typeof platform.last_requested_open === 'boolean'
              ? t(platform.last_requested_open ? 'settings.platforms.wolt.openRequestUnconfirmed' : 'settings.platforms.wolt.closeRequestUnconfirmed', {
                  time: new Date(requestAt).toLocaleString(i18n?.language, { dateStyle: 'short', timeStyle: 'short' }),
                })
              : boxActionMessage ?? describeReason(reason, closureEndTime)
            // A closure reason already explains the end (or deliberately hides a
            // safety bound), so the generic "Closed until" line is for the rest.
            const showClosedUntil = closureEndTime !== null && !awaitingProvider && !closureExplained
            const showExplicitActions = platform.controllable && (isBox || platform.open === null)
            const knownBefore = lastKnownOpen[platform.plugin_id]
            const showAcceptingOrders =
              platform.open === true && typeof platform.accepting_orders === 'boolean'
            const isEfood = platform.plugin_id === EFOOD_PLUGIN_ID
            const canManageEfoodSchedule = isEfood && platform.controllable
            const isScheduleOpen = weeklyScheduleOpenFor === platform.plugin_id

            return (
              <section
                key={platform.plugin_id}
                className="pos-group"
                data-platform={platform.plugin_id}
              >
                <div className="pos-row">
                  <div className="pos-row__label">
                    <span
                      id={`platform-${platform.plugin_id}-label`}
                      className="pos-row__title truncate"
                    >
                      {platform.name}
                    </span>
                    {isBox ? (
                      <>
                        <span className="pos-row__help">
                          {t('settings.platforms.box.statusHelp', 'BOX does not report live availability.')}
                        </span>
                        {typeof platform.last_requested_open === 'boolean' && Number.isFinite(boxActionTime) && (
                          <span className="pos-row__help" role="status">
                            {t('settings.platforms.box.lastAction', {
                              action: platform.last_requested_open
                                ? t('settings.platforms.open', 'Open')
                                : t('settings.platforms.close', 'Close'),
                              time: new Date(boxActionTime).toLocaleString(i18n?.language, { dateStyle: 'short', timeStyle: 'short' }),
                              defaultValue: 'Last accepted POS request · {{action}}, {{time}}',
                            })}
                          </span>
                        )}
                      </>
                    ) : showConfirmationLabel ? (
                      <StatusLine tone="warn">
                        <span className="inline-flex items-center gap-1.5">
                          <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin" aria-hidden="true" />
                          {platform.open
                            ? t('settings.platforms.status.opening', 'Opening…')
                            : t('settings.platforms.status.closing', 'Closing…')}
                        </span>
                      </StatusLine>
                    ) : (
                      <StatusLine tone={statusTone(platform.open)}>
                        {statusLabel(platform.open)}
                      </StatusLine>
                    )}
                    {showClosedUntil && (
                      <span className="pos-row__help">
                        {t('settings.platforms.closedUntil', {
                          time: closureEndTime,
                          defaultValue: 'Closed until {{time}}',
                        })}
                      </span>
                    )}
                    {showAcceptingOrders && (
                      <span className="pos-row__help">
                        {platform.accepting_orders
                          ? t('settings.platforms.acceptingOrders', 'Receiving orders')
                          : t(
                              'settings.platforms.notAcceptingOrders',
                              'Not receiving orders right now',
                            )}
                      </span>
                    )}
                    {reasonText && (
                      <span className="pos-row__help">
                        {reasonText}
                      </span>
                    )}
                    {isWolt && platform.reason === 'wolt_request_unconfirmed' && platform.last_requested_open === true && platform.open === false && (
                      <span className="pos-row__help">{t('settings.platforms.wolt.checkMerchant')}</span>
                    )}
                    {platform.open === false && platform.closure_status && (
                      <span className="pos-row__help">
                        {t('settings.platforms.closureStatus', {
                          status: platform.closure_status,
                          defaultValue: 'efood status: {{status}}',
                        })}
                      </span>
                    )}
                    {isUncertain && (
                      <span className="pos-row__help mt-1 flex items-center gap-1.5">
                        <AlertTriangle className="pos-notice__icon h-4 w-4 shrink-0" aria-hidden="true" />
                        {t(
                          'settings.platforms.uncertain',
                          'Could not confirm the result. Refresh to check the current status.',
                        )}
                      </span>
                    )}
                    {platform.open === null && typeof knownBefore === 'boolean' && (
                      <span className="pos-row__help">
                        {t('settings.platforms.lastKnown', {
                          status: knownBefore
                            ? t('settings.platforms.status.open', 'Open')
                            : t('settings.platforms.status.closed', 'Closed'),
                          defaultValue: 'Last known: {{status}}',
                        })}
                      </span>
                    )}
                  </div>

                  <div className="pos-row__control">
                  {woltHeld || (!platform.controllable && platform.open === null) ? null : !platform.controllable ? (
                    <POSGlassSwitch
                      aria-labelledby={`platform-${platform.plugin_id}-label`}
                      checked={false}
                      disabled
                    />
                  ) : showExplicitActions ? (
                    <div className="flex shrink-0 items-center gap-2">
                      <button
                        type="button"
                        onClick={() => void handleChange(platform, { open: true })}
                        disabled={!isOnline || isPending}
                        className={solidButton('secondary', 'md')}
                      >
                        {action === 'open' && <Loader2 className="h-4 w-4 animate-spin" />}
                        {t('settings.platforms.open', 'Open')}
                      </button>
                      <button
                        type="button"
                        onClick={() => void handleChange(platform, { open: false })}
                        disabled={!isOnline || isPending}
                        className={solidButton('secondary', 'md')}
                      >
                        {action === 'close' && <Loader2 className="h-4 w-4 animate-spin" />}
                        {t('settings.platforms.close', 'Close')}
                      </button>
                    </div>
                  ) : (
                    <div className="flex shrink-0 items-center gap-2">
                      {isPending && <Loader2 className="h-4 w-4 animate-spin liquid-glass-modal-text-muted" />}
                      <POSGlassSwitch
                        aria-labelledby={`platform-${platform.plugin_id}-label`}
                        checked={platform.open === true}
                        disabled={!isOnline || isPending}
                        onChange={(next) => void handleChange(platform, { open: next })}
                      />
                    </div>
                  )}
                  </div>
                </div>

                {hasCardHints && (
                  <div className="pos-row pos-row--stack" data-platform-hints={platform.plugin_id}>
                    {isBox && boxDetailFailed && (
                      <p role="alert" className="pos-row__help">
                        {t('settings.platforms.box.detailUnavailable', 'Could not refresh BOX. Try again.')}
                      </p>
                    )}
                    {boxFollowUpKey && (
                      <p role="alert" className="pos-row__help">
                        {t(boxFollowUpKey, boxAvailabilityFeedbackEnglish[boxFollowUpKey])}
                      </p>
                    )}
                    {isBox && boxBusy && (
                      <p role="alert" className="pos-row__help">
                        {t(boxAvailabilityFeedbackKey('busy'), boxAvailabilityFeedbackEnglish['settings.platforms.reason.busy'])}
                      </p>
                    )}
                    {isBox && platform.controllable && (
                      <p className="pos-row__help">
                        {t('settings.platforms.box.customerHoursHelp', 'Customers only see the shop as open when it is open here and within BOX opening hours.')}
                      </p>
                    )}
                    {woltMode === 'manual' && <p className="pos-row__help">{t('settings.platforms.wolt.legacyManual')}</p>}
                    {woltCloseUnconfirmed && <p className="pos-row__help" role="alert">{t('settings.platforms.wolt.closePending')}</p>}
                    {(woltMode === 'manual' || woltCloseUnconfirmed) && platform.controllable && (
                      <div><button type="button" className={solidButton('secondary', 'sm')}
                        disabled={!isOnline || isPending} onClick={() => void handleChange(platform, { auto_open: false })}>
                        {t(woltCloseUnconfirmed ? 'settings.platforms.wolt.retryClose' : 'settings.platforms.wolt.holdClosed')}
                      </button></div>
                    )}
                    {isWolt && woltAutomationUnconfirmed && !woltCloseUnconfirmed && (
                      <p className="pos-row__help" role="alert">{t('settings.platforms.uncertain')}</p>
                    )}
                    {woltUnavailable && (
                      <p className="pos-row__help" role="status">{t(!woltDetailFailed && woltScheduleUnavailable
                        ? 'settings.platforms.wolt.scheduleUnavailable' : 'settings.platforms.wolt.unavailable')}</p>
                    )}
                  </div>
                )}
                {(isBox || (isWolt && woltMode)) && platform.controllable && settings?.controllable && typeof settings.auto_open === 'boolean' && (
                  <div className="pos-row">
                    <div className="pos-row__label">
                      <span id={`${platform.plugin_id}-auto-open-label`} className="pos-row__title">
                        {isWolt ? t('settings.platforms.wolt.automatic') : t('settings.platforms.box.autoOpen', 'Automatic BOX opening')}
                      </span>
                      <span className="pos-row__help">
                        {isWolt ? t('settings.platforms.wolt.automaticHelp') : t('settings.platforms.box.autoHelp', 'Opens at the first cashier check-in and closes with the Z report.')}
                      </span>
                    </div>
                    <div className="pos-row__control flex items-center gap-2">
                      {action === 'automation' && <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" />}
                      <POSGlassSwitch
                        aria-labelledby={`${platform.plugin_id}-auto-open-label`}
                        checked={settings.auto_open}
                        disabled={!isOnline || isPending || (isWolt && woltDetailFailed)}
                        onChange={(next) => void handleChange(platform, { auto_open: next })}
                      />
                    </div>
                  </div>
                )}

                {settings && ((isBox && settings.weekly_schedule !== undefined) || canEditWoltWeek) && (
                  <BoxWeeklyScheduleEditor
                    provider={isWolt ? 'wolt' : 'box'}
                    schedule={settings.weekly_schedule ?? null}
                    savedAt={settings.weekly_schedule_at ?? null}
                    revision={settings.weekly_schedule_revision}
                    providerPending={isWolt && settings.weekly_schedule_pending === true}
                    disabled={!isOnline || isPending}
                    detailUnavailable={(isWolt ? woltDetailFailed : boxDetailFailed) || !platform.controllable || !settings.controllable}
                    reload={isWolt ? loadWoltDetails : () => loadBoxDetails()}
                    save={(weekly_schedule, expected_schedule_revision) =>
                      handleChange(platform, { weekly_schedule, expected_schedule_revision })}
                  />
                )}

                {/* efood: weekly hours, the efood page inside the POS and its schedule editor. */}
                {canManageEfoodSchedule && (
                  <div className="pos-row pos-row--stack">
                  <div>
                    <button
                      type="button"
                      onClick={() =>
                        setWeeklyScheduleOpenFor((current) =>
                          current === platform.plugin_id ? null : platform.plugin_id,
                        )
                      }
                      disabled={isPending}
                      className={solidButton('secondary', 'sm')}
                    >
                      {t('settings.platforms.weeklySchedule.action', 'Weekly hours')}
                    </button>
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      aria-pressed={efoodPartner.settings.enabled}
                      onClick={() => efoodPartner.updateSettings({ enabled: !efoodPartner.settings.enabled })}
                      className={`pos-choice${efoodPartner.settings.enabled ? ' is-selected' : ''}`}
                    >
                      {t('settings.platforms.efoodPartner.pageToggle', 'efood page inside the POS')}
                    </button>
                    <span className="pos-row__help block w-full">
                      {t(
                        'settings.platforms.efoodPartner.help',
                        'efood keeps the shop closed unless its own app is connected. The POS keeps the efood Live Orders page running here, so no separate browser is needed: open it from the efood icon in the sidebar.',
                      )}
                    </span>
                  </div>
                  {isScheduleOpen && (
                    <EfoodWeeklyScheduleEditor
                      onClose={() => setWeeklyScheduleOpenFor(null)}
                      parentActionPending={isPending}
                      isOnline={isOnline}
                      pendingSubmission={efoodPendingSchedule}
                      onPendingSubmissionChange={setEfoodPendingSchedule}
                    />
                  )}
                  </div>
                )}
              </section>
            )
          })}
        </div>
      )}
    </div>
  )
}

export default PlatformsSection
