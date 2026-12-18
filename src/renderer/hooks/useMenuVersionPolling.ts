import { useCallback, useEffect, useRef, useState } from 'react'
import { toast } from 'react-hot-toast'
import i18n from '../../lib/i18n'
import { isTauri, offEvent, onEvent } from '../../lib'
import { observeMenuSync, resetMenuSnapshot } from '../services/menuSnapshot'

interface PollState {
  isPolling: boolean
  lastSeen: string | null
  error: string | null
  checks: number
}

function normalizeVersion(value: unknown): string | null {
  if (typeof value !== 'string') return null
  const trimmed = value.trim()
  return trimmed.length > 0 ? trimmed : null
}

function emitMenuRefreshed(latest: string | null, change: unknown) {
  try {
    window.dispatchEvent(new CustomEvent('menu-sync:refreshed', { detail: { latest, change } }))
  } catch {}
}

export function useMenuVersionPolling(options?: { intervalMs?: number; enabled?: boolean; trackStatus?: boolean }) {
  const enabled = options?.enabled ?? true
  const trackStatus = options?.trackStatus ?? true
  const [state, setState] = useState<PollState>({
    isPolling: false,
    lastSeen: null,
    error: null,
    checks: 0,
  })
  const generation = useRef(0)
  const lastToastedVersionRef = useRef<string | null>(null)

  useEffect(() => {
    if (!enabled) {
      lastToastedVersionRef.current = null
      resetMenuSnapshot()
      return
    }
    if (!isTauri()) return

    const active = ++generation.current
    const handleVersionChecked = (payload: any) => {
      if (active !== generation.current) return

      const success = payload?.success !== false
      const updated = payload?.updated === true
      const source = typeof payload?.source === 'string' ? payload.source : ''
      const isMonitorUpdate = source === 'menu_version_monitor'
      const version =
        normalizeVersion(payload?.version) ??
        normalizeVersion(payload?.timestamp) ??
        null
      const error = success
        ? null
        : (typeof payload?.error === 'string' ? payload.error : i18n.t('menu.sync.syncError'))

      if (trackStatus) setState((prev) => ({
        isPolling: false,
        lastSeen: version ?? prev.lastSeen,
        error,
        checks: prev.checks + 1,
      }))

      if (success && updated) {
        observeMenuSync(payload)
        emitMenuRefreshed(version, payload)
        if (isMonitorUpdate && (!version || lastToastedVersionRef.current !== version)) {
          lastToastedVersionRef.current = version
          toast.success(i18n.t('menu.sync.syncSuccess'))
        }
      }
    }

    onEvent('menu:sync', observeMenuSync)
    // A replacement admin host can use the same terminal and branch IDs.
    onEvent('terminal-credentials-updated', resetMenuSnapshot)
    onEvent('menu:version-checked', handleVersionChecked)
    return () => {
      generation.current++
      offEvent('menu:sync', observeMenuSync)
      offEvent('terminal-credentials-updated', resetMenuSnapshot)
      offEvent('menu:version-checked', handleVersionChecked)
    }
  }, [enabled, trackStatus])

  const checkNow = useCallback(async () => {
    if (!enabled) return
    const active = generation.current

    if (trackStatus) setState((prev) => ({ ...prev, isPolling: true, error: null }))
    try {
      const { menuService } = await import('../services/MenuService')
      if (active !== generation.current) return
      const result = await menuService.syncMenu()
      const success = result?.success !== false
      const version =
        normalizeVersion(result?.version) ??
        normalizeVersion(result?.timestamp) ??
        null
      const error = success
        ? null
        : (typeof result?.error === 'string' ? result.error : i18n.t('menu.sync.syncError'))

      if (active !== generation.current) return

      if (trackStatus) setState((prev) => ({
        isPolling: false,
        lastSeen: version ?? prev.lastSeen,
        error,
        checks: prev.checks + 1,
      }))
    } catch (error: any) {
      if (active !== generation.current) return
      if (trackStatus) setState((prev) => ({
        ...prev,
        isPolling: false,
        checks: prev.checks + 1,
        error: error?.message || i18n.t('menu.sync.syncError'),
      }))
    }
  }, [enabled, trackStatus])

  return { ...state, checkNow }
}

export default useMenuVersionPolling
