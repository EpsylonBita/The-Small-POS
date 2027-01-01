import React, { useCallback, useEffect, useRef, useState, useSyncExternalStore } from 'react'
import { useTranslation } from 'react-i18next'

import { getBridge } from '../../../lib/ipc-adapter'
import { offEvent, onEvent } from '../../../lib/event-bridge'
import type {
  RepairCacheChangedEvent,
  RepairCommand,
  RepairConflictEvent,
  RepairConflictResolution,
  RepairCustomerNotificationState,
  RepairPrintKind,
  RepairScopeResetEvent,
} from './contracts'
import { shouldRefetchForRepairCacheReason } from './event-policy'
import {
  RepairIntakeDialog,
  clearPausedIntakes,
  type RepairDeviceDraft,
  type RepairIntakeSubmission,
} from './RepairIntakeDialog'
import type { RepairIntent } from './navigation'
import { draftOwner, draftScope } from './intake-drafts'
import {
  evaluateRepairMutationPolicy,
  type RepairConnectivity,
  validateRepairAttachmentPolicy,
  validateRepairIntakePolicy,
} from './policy'
import { RepairsShell } from './RepairsShell'
import { openRepairs } from './right'
import { repairCardHints } from '../../../../../shared/types/repair-board'
import { dashboardRepairSession } from './useDashboardRepairs'
import { RepairShiftActorRenewal } from './RepairShiftActorRenewal'
import { getRepairShiftActorError, subscribeRepairShiftActorSession } from './shift-actor'
import { createSecureRepairId } from './secure-id'
import { repairService, type RepairListQuery } from './service'
import { repairStore, useRepairStore } from './store'
import { normalizeUuid } from '../../utils/staffAttribution'
import { useTerminalSettings } from '../../hooks/useTerminalSettings'
import { readBranchVatSettings } from '../../utils/branchVatSettings'
import {
  repairCatalogService,
  type RepairCatalogKind,
} from './RepairCatalogService'

export interface RepairsViewProps {
  finishOnly?: boolean
  intakeOverlay?: boolean
  onIntakeCreated?: (id: string) => void
  initialRepairId?: string
  onReturnToDashboard?: () => void
  initialIntent?: RepairIntent | null
  onIntentConsumed?: () => void
  connectivity: RepairConnectivity
  hasActiveShift: boolean
  actorKey: string | null
  currentStaffId?: string | null
  organizationId?: string | null
  branchId?: string | null
  /** #141: the staff member on shift, who acts in Repairs on a till signed in as a pseudo user. */
  shiftStaffId?: string | null
  shiftStaffName?: string | null
  shiftOpenedBySupport?: boolean
}

// Repair simulation #144: the shared contract (`posRepairListQuerySchema`) and native accept 1..=50 per page; 100
// made every list read fail with REPAIR_ONLINE_INPUT_INVALID.
export const REPAIR_LIST_PAGE_SIZE = 50
const LIST_QUERY = { status: null, search: null, limit: REPAIR_LIST_PAGE_SIZE, offset: 0 } as const

function hasString(value: unknown, key: string): value is Record<string, string> {
  return typeof value === 'object'
    && value !== null
    && typeof (value as Record<string, unknown>)[key] === 'string'
}

function commandCapability(command: RepairCommand, capabilities: NonNullable<ReturnType<typeof repairStore.getState>['workspace']>['capabilities']): boolean {
  if (command.command === 'record_approval') return capabilities.approve
  if (command.command === 'plan_line') return capabilities.planParts
  if (command.command === 'consume_nonstock_part'
    || command.command === 'reverse_nonstock_part'
    || command.command === 'consume_repair_part'
    || command.command === 'reverse_repair_part') return capabilities.consumeParts
  if (command.command === 'assign_repair') return capabilities.assign
  if (command.command === 'transition_status' && command.payload.target_status === 'cancelled') return capabilities.cancel
  return capabilities.update
}

export default function RepairsView({
  finishOnly = false,
  intakeOverlay: requestedOverlay = false,
  onIntakeCreated,
  initialRepairId,
  onReturnToDashboard,
  initialIntent = null,
  onIntentConsumed,
  connectivity,
  hasActiveShift,
  actorKey,
  currentStaffId = null,
  organizationId = null,
  branchId = null,
  shiftStaffId = null,
  shiftStaffName = null,
  shiftOpenedBySupport = false,
}: RepairsViewProps) {
  const { t } = useTranslation()
  // #153: catalogue lines take the branch VAT policy this till holds, as order lines do.
  const { getSetting } = useTerminalSettings()
  const branchVatSettings = readBranchVatSettings(getSetting)
  const shiftActorError = useSyncExternalStore(
    subscribeRepairShiftActorSession,
    getRepairShiftActorError,
    getRepairShiftActorError,
  )
  const needsShiftActorPin = hasActiveShift
    && Boolean(shiftStaffId && branchId)
    && shiftActorError === 'REPAIR_SHIFT_SESSION_UNAVAILABLE'
  const repairs = useRepairStore((state) => state.repairs)
  const pagination = useRepairStore((state) => state.pagination)
  const workspace = useRepairStore((state) => state.workspace)
  useEffect(() => {
    if (workspace?.capabilities?.read) repairCardHints.remember(dashboardRepairSession(), workspace)
  }, [workspace])
  const settingsSnapshot = useRepairStore((state) => state.settings)
  const conflicts = useRepairStore((state) => state.conflicts)
  const attachmentsByRepairId = useRepairStore((state) => state.attachmentsByRepairId)
  const selectedRepairId = useRepairStore((state) => state.selectedRepairId)
  const [isLoading, setIsLoading] = useState(true)
  const [isMutating, setIsMutating] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [intakeIntent, setIntakeIntent] = useState<RepairIntent | null>(null)
  const [guidedId, setGuidedId] = useState<string | null>(initialRepairId ?? null)
  const eventRefreshInFlight = useRef(false)
  const eventRefreshPending = useRef(false)
  const eventRefreshRepairIds = useRef<Set<string>>(new Set())
  const selectionInFlight = useRef(false)
  const pendingSelection = useRef<string | null>(null)
  const selectionGeneration = useRef(0)
  const [notification, setNotification] = useState<{
    repairId: string
    state: RepairCustomerNotificationState
  } | null>(null)
  const activeActorKey = hasActiveShift && actorKey ? actorKey : null
  const intakeOverlay = requestedOverlay && !finishOnly
  const needsIntakeCatalog = !finishOnly && !initialRepairId
  const activeActorRef = useRef<string | null>(activeActorKey)
  const connectivityRef = useRef<RepairConnectivity>(connectivity)
  activeActorRef.current = activeActorKey
  connectivityRef.current = connectivity
  const [staffDirectory, setStaffDirectory] = useState<{
    branchId: string
    names: Record<string, string>
  } | null>(null)
  const settings = settingsSnapshot?.settings ?? null
  const scopedOrganizationId = normalizeUuid(organizationId) ?? null
  const scopedBranchId = normalizeUuid(branchId) ?? null

  useEffect(() => {
    if (!scopedBranchId || !activeActorKey) return
    let cancelled = false
    const loadDirectory = async () => {
      try {
        const raw = await getBridge().settings.get({
          category: 'staff_auth_cache',
          key: `branch_${scopedBranchId}`,
          defaultValue: '',
        })
        if (!raw || typeof raw !== 'string' || cancelled) return
        const directory = JSON.parse(raw) as {
          branch_id?: string
          staff?: Array<{ id?: string; name?: string; first_name?: string; last_name?: string }>
        }
        if (directory.branch_id && directory.branch_id !== scopedBranchId) return
        if (!Array.isArray(directory.staff)) return
        const names: Record<string, string> = {}
        for (const member of directory.staff) {
          const id = normalizeUuid(member?.id)
          const name = member?.name?.trim() || [member?.first_name, member?.last_name].filter(Boolean).join(' ').trim()
          if (id && name) names[id] = name
        }
        setStaffDirectory({ branchId: scopedBranchId, names })
      } catch {
        // The queue can still distinguish assigned from unassigned without a local name.
      }
    }
    void loadDirectory()
    return () => { cancelled = true }
  }, [activeActorKey, scopedBranchId])

  const refresh = useCallback(async (showLoading = true) => {
    const actorAtStart = activeActorRef.current
    if (!actorAtStart) {
      setIsLoading(false)
      return
    }
    if (showLoading) setIsLoading(true)
    setError(null)
    // An event that reloads the list is not somebody opening Repairs.
    if (showLoading) {
      await openRepairs(getBridge())
      if (activeActorRef.current !== actorAtStart) return
    }
    const store = repairStore.getState()
    if (intakeOverlay) {
      try {
        await store.loadSettings(needsIntakeCatalog)
      } catch {
        if (activeActorRef.current === actorAtStart) setError(t('repairs.messages.settingsUnavailable'))
      } finally {
        if (activeActorRef.current === actorAtStart) setIsLoading(false)
      }
      return
    }
    const listQuery = store.lastListQuery ?? LIST_QUERY
    const results = await Promise.allSettled([
      store.loadSettings(needsIntakeCatalog),
      store.loadRepairs(listQuery),
      store.loadConflicts(),
    ])
    if (activeActorRef.current !== actorAtStart) return
    if (results.some((result) => result.status === 'rejected')) {
      setError(t('repairs.messages.loadFailed'))
    }
    const current = repairStore.getState()
    const repairId = current.selectedRepairId ?? initialRepairId ?? current.repairs[0]?.id ?? null
    if (repairId) {
      current.selectRepair(repairId)
      const detailResults = await Promise.allSettled([
        current.loadWorkspace(repairId),
        current.loadAttachments(repairId),
      ])
      if (activeActorRef.current !== actorAtStart) return
      if (detailResults.some((result) => result.status === 'rejected')) {
        setError(t('repairs.messages.loadFailed'))
      }
    }
    if (showLoading) setIsLoading(false)
  }, [initialRepairId, intakeOverlay, needsIntakeCatalog, t])

  useEffect(() => {
    selectionGeneration.current += 1
    pendingSelection.current = null
    selectionInFlight.current = false
    repairStore.getState().clearSession()
    setGuidedId(initialRepairId ?? null)
    if (initialRepairId && activeActorKey) repairStore.getState().selectRepair(initialRepairId)
    setNotification(null)
    setIntakeIntent(null)
    setError(null)
    if (!activeActorKey) {
      setIsLoading(false)
      return
    }
    void refresh()
    return () => {
      selectionGeneration.current += 1
      pendingSelection.current = null
      selectionInFlight.current = false
      repairStore.getState().clearSession()
    }
  }, [activeActorKey, initialRepairId, refresh])

  useEffect(() => {
    if (finishOnly) {
      setIntakeIntent(null)
      return
    }
    if (!initialIntent || !activeActorKey) return
    setIntakeIntent(initialIntent)
    if (!intakeOverlay) onIntentConsumed?.()
  }, [activeActorKey, finishOnly, initialIntent, intakeOverlay, onIntentConsumed])

  useEffect(() => {
    if (!activeActorKey) return
    const runEventRefresh = async () => {
      if (eventRefreshInFlight.current) return
      eventRefreshInFlight.current = true
      try {
        do {
          eventRefreshPending.current = false
          const repairIds = eventRefreshRepairIds.current
          eventRefreshRepairIds.current = new Set()
          const current = repairStore.getState()
          try {
            const loaded = await current.loadRepairs(current.lastListQuery ?? LIST_QUERY)
            const refreshed = repairStore.getState()
            if (!loaded || activeActorRef.current !== activeActorKey || refreshed.epoch !== current.epoch) return
            const repairId = refreshed.selectedRepairId
            const selectedRow = refreshed.repairs.find(row => row.id === repairId)
            const loadedVersion = refreshed.workspace?.repair.version ?? 0
            const workspaceOutdated = selectedRow && selectedRow.authoritativeVersion > loadedVersion
            if (repairId && (repairIds.has(repairId) || workspaceOutdated)) {
              await Promise.allSettled([
                refreshed.loadWorkspace(repairId),
                refreshed.loadAttachments(repairId),
              ])
            }
            const latest = repairStore.getState()
            if (latest.selectedRepairId
              && latest.workspace?.repair.id !== latest.selectedRepairId) {
              await Promise.allSettled([
                latest.loadWorkspace(latest.selectedRepairId),
                latest.loadAttachments(latest.selectedRepairId),
              ])
            }
          } catch {
            setError(t('repairs.messages.loadFailed'))
          }
        } while (eventRefreshPending.current)
      } finally {
        eventRefreshInFlight.current = false
      }
    }
    const cacheChanged = (event: RepairCacheChangedEvent) => {
      if (!hasString(event, 'scopeToken') || typeof event.reason !== 'string') return
      if (!shouldRefetchForRepairCacheReason(event.reason)) return
      if (repairStore.getState().applyCacheChangedEvent(event) !== true) return
      eventRefreshPending.current = true
      if (event.repairId) eventRefreshRepairIds.current.add(event.repairId)
      void runEventRefresh()
    }
    const conflict = (event: RepairConflictEvent) => {
      if (!hasString(event, 'scopeToken') || !event.conflict) return
      repairStore.getState().applyConflictEvent(event)
    }
    const scopeReset = (event: RepairScopeResetEvent) => {
      if (!hasString(event, 'scopeToken') || (event.reason !== 'module_revoked' && event.reason !== 'identity_rebound')) return
      if (!repairStore.getState().applyScopeResetEvent(event)) return
      clearPausedIntakes()
      eventRefreshPending.current = false
      eventRefreshRepairIds.current.clear()
      setNotification(null)
      setIntakeIntent(null)
      if (event.reason === 'identity_rebound') void refresh(false)
    }
    onEvent<RepairCacheChangedEvent>('repairs:cache-changed', cacheChanged)
    onEvent<RepairConflictEvent>('repairs:conflict', conflict)
    onEvent<RepairScopeResetEvent>('repairs:scope-reset', scopeReset)
    return () => {
      offEvent<RepairCacheChangedEvent>('repairs:cache-changed', cacheChanged)
      offEvent<RepairConflictEvent>('repairs:conflict', conflict)
      offEvent<RepairScopeResetEvent>('repairs:scope-reset', scopeReset)
    }
  }, [activeActorKey, refresh, t])

  const selectRepair = async (repairId: string) => {
    const actorAtStart = activeActorRef.current
    if (!actorAtStart) return
    setGuidedId(repairId)
    pendingSelection.current = repairId
    if (selectionInFlight.current) return
    selectionInFlight.current = true
    const generation = selectionGeneration.current
    try {
      while (pendingSelection.current
        && generation === selectionGeneration.current
        && activeActorRef.current === actorAtStart) {
        const nextRepairId = pendingSelection.current
        pendingSelection.current = null
        const store = repairStore.getState()
        store.selectRepair(nextRepairId)
        setNotification((current) => current?.repairId === nextRepairId ? current : null)
        setError(null)
        const results = await Promise.allSettled([
          store.loadWorkspace(nextRepairId),
          store.loadAttachments(nextRepairId),
        ])
        if (generation !== selectionGeneration.current || activeActorRef.current !== actorAtStart) return
        if (results.some((result) => result.status === 'rejected')) {
          setError(t('repairs.messages.loadFailed'))
        }
      }
    } finally {
      if (generation === selectionGeneration.current) selectionInFlight.current = false
    }
  }

  const loadListPage = async (query: { status: RepairListQuery['status']; search: string | null; offset: number }) => {
    const actorAtStart = activeActorRef.current
    if (!actorAtStart) return
    setIsLoading(true)
    setError(null)
    try {
      await repairStore.getState().loadRepairs({
        status: query.status,
        search: query.search,
        limit: LIST_QUERY.limit,
        offset: Math.max(0, query.offset),
      })
      if (activeActorRef.current !== actorAtStart) return
    } catch {
      if (activeActorRef.current === actorAtStart) setError(t('repairs.messages.loadFailed'))
    } finally {
      if (activeActorRef.current === actorAtStart) setIsLoading(false)
    }
  }

  const submitIntake = async ({ repairId, command }: RepairIntakeSubmission) => {
    const actorAtStart = activeActorRef.current
    if (!actorAtStart) throw new Error('REPAIR_STAFF_SESSION_REQUIRED')
    if (finishOnly) throw new Error('REPAIR_MODULE_REQUIRED')
    const currentSettings = repairStore.getState().settings
    const policy = validateRepairIntakePolicy({
      intakeMode: command.payload.intake_mode,
      isAnonymous: command.payload.is_anonymous,
      customerId: command.payload.customer_id,
      customerDeviceId: command.payload.customer_device_id,
    }, currentSettings ? { quickServiceEnabled: currentSettings.settings.quickServiceEnabled } : null)
    const mutation = evaluateRepairMutationPolicy({
      connectivity: connectivityRef.current,
      command,
      hasCapability: currentSettings?.capabilities.create,
      hasActiveShift,
    })
    const operationId = createSecureRepairId()
    if (!policy.ok || !mutation.allowed || !operationId) throw new Error('REPAIR_INTAKE_BLOCKED')

    setIsMutating(true)
    try {
      const result = await repairStore.getState().executeCommand({
        operationId,
        repairId,
        expectedVersion: 0,
        occurredAt: new Date().toISOString(),
        command,
      })
      if (!result) throw new Error('REPAIR_SCOPE_CHANGED')
      if (activeActorRef.current !== actorAtStart) throw new Error('REPAIR_STAFF_SESSION_CHANGED')
      if (result.kind === 'applied') {
        setNotification({ repairId: result.repairId, state: result.customerNotificationState })
        setIntakeIntent(null)
        if (intakeOverlay && onIntakeCreated) {
          onIntakeCreated(result.repairId)
          return
        }
        // The create command refreshes the list, but the new ticket was not yet selected.
        await selectRepair(result.repairId)
      } else {
        throw new Error('REPAIR_INVALID_STATE')
      }
    } finally {
      setIsMutating(false)
    }
  }

  const executeCommand = async (command: RepairCommand) => {
    const actorAtStart = activeActorRef.current
    const state = repairStore.getState()
    const current = state.workspace
    const operationId = createSecureRepairId()
    if (!actorAtStart
      || actorAtStart !== activeActorKey
      || !current?.capabilities.read
      || current.repair.id !== workspace?.repair.id
      || current.scopeToken !== workspace.scopeToken
      || state.selectedRepairId !== current.repair.id
      || !operationId) throw new Error('REPAIR_COMMAND_BLOCKED')
    const policy = evaluateRepairMutationPolicy({
      connectivity: connectivityRef.current,
      command,
      hasCapability: commandCapability(command, current.capabilities),
      hasActiveShift,
    })
    if (!policy.allowed) throw new Error(policy.code)

    setIsMutating(true)
    try {
      const result = await repairStore.getState().executeCommand({
        operationId,
        repairId: current.repair.id,
        expectedVersion: current.repair.version,
        occurredAt: new Date().toISOString(),
        command,
      })
      if (!result) throw new Error('REPAIR_SCOPE_CHANGED')
      if (activeActorRef.current !== actorAtStart) throw new Error('REPAIR_STAFF_SESSION_CHANGED')
      if (result.kind !== 'applied') throw new Error('REPAIR_INVALID_STATE')
      setNotification({ repairId: result.repairId, state: result.customerNotificationState })
    } finally {
      setIsMutating(false)
    }
  }

  const stagePhoto = async (file: File) => {
    const actorAtStart = activeActorRef.current
    const before = repairStore.getState()
    const current = before.workspace
    const attachmentId = createSecureRepairId()
    const operationId = createSecureRepairId()
    if (!actorAtStart
      || !current
      || before.selectedRepairId !== current.repair.id
      || !before.scopeToken
      || !attachmentId
      || !operationId) throw new Error('REPAIR_ATTACHMENT_BLOCKED')
    const attachmentPolicy = before.settings?.settings.attachmentPolicy ?? null
    const policy = validateRepairAttachmentPolicy({ mimeType: file.type, byteSize: file.size }, attachmentPolicy)
    if (!policy.ok
      || !current.capabilities.manageAttachments
      || activeActorRef.current !== actorAtStart
      || (connectivityRef.current !== 'online' && connectivityRef.current !== 'offline')) {
      throw new Error(policy.ok ? 'REPAIR_ATTACHMENT_BLOCKED' : policy.code)
    }
    setIsMutating(true)
    try {
      const buffer = await file.arrayBuffer()
      const fresh = repairStore.getState()
      const freshWorkspace = fresh.workspace
      const freshAttachmentPolicy = fresh.settings?.settings.attachmentPolicy ?? null
      const freshPolicy = validateRepairAttachmentPolicy({
        mimeType: file.type,
        byteSize: buffer.byteLength,
      }, freshAttachmentPolicy)
      if (!freshPolicy.ok
        || activeActorRef.current !== actorAtStart
        || fresh.epoch !== before.epoch
        || fresh.scopeToken !== before.scopeToken
        || fresh.selectedRepairId !== current.repair.id
        || freshWorkspace?.repair.id !== current.repair.id
        || !freshWorkspace.capabilities.manageAttachments
        || (connectivityRef.current !== 'online' && connectivityRef.current !== 'offline')) {
        throw new Error(freshPolicy.ok ? 'REPAIR_ATTACHMENT_CONTEXT_CHANGED' : freshPolicy.code)
      }
      const result = await repairStore.getState().stageAttachment({
        attachmentId,
        operationId,
        repairId: current.repair.id,
        expectedVersion: freshWorkspace.repair.version,
        occurredAt: new Date().toISOString(),
        attachmentType: 'repair',
        filename: file.name.slice(0, 255) || 'repair-photo',
        caption: null,
        mimeType: file.type,
        bytes: Array.from(new Uint8Array(buffer)),
      })
      if (!result) throw new Error('REPAIR_SCOPE_CHANGED')
      if (activeActorRef.current !== actorAtStart) throw new Error('REPAIR_STAFF_SESSION_CHANGED')
    } finally {
      setIsMutating(false)
    }
  }

  const openAttachment = async (attachmentId: string) => {
    const actorAtStart = activeActorRef.current
    const before = repairStore.getState()
    const repairId = before.selectedRepairId
    if (!actorAtStart
      || connectivityRef.current !== 'online'
      || !repairId
      || before.workspace?.repair.id !== repairId
      || before.workspace.capabilities.manageAttachments !== true
      || !before.scopeToken) {
      setError(t('repairs.messages.attachmentOpenFailed'))
      return
    }
    setIsMutating(true)
    setError(null)
    try {
      const result = await repairService.openAttachment({ repairId, attachmentId })
      const after = repairStore.getState()
      if (activeActorRef.current !== actorAtStart
        || connectivityRef.current !== 'online'
        || after.epoch !== before.epoch
        || after.scopeToken !== before.scopeToken
        || result.scopeToken !== before.scopeToken
        || result.attachmentId !== attachmentId
        || result.opened !== true) {
        throw new Error('REPAIR_SCOPE_CHANGED')
      }
    } catch {
      setError(t('repairs.messages.attachmentOpenFailed'))
    } finally {
      setIsMutating(false)
    }
  }

  const searchCatalog = async (kind: RepairCatalogKind, query: string) => {
    const actorAtStart = activeActorRef.current
    const before = repairStore.getState()
    if (!actorAtStart
      || connectivityRef.current !== 'online'
      || !before.scopeToken
      || !scopedOrganizationId
      || !scopedBranchId) return []
    const items = await repairCatalogService.search({
      organizationId: scopedOrganizationId,
      branchId: scopedBranchId,
      kind,
      query,
      vatSettings: branchVatSettings,
    })
    const after = repairStore.getState()
    return activeActorRef.current === actorAtStart
      && connectivityRef.current === 'online'
      && after.epoch === before.epoch
      && after.scopeToken === before.scopeToken
      ? items
      : []
  }

  const lookupCatalogBarcode = async (barcode: string) => {
    const actorAtStart = activeActorRef.current
    const before = repairStore.getState()
    if (!actorAtStart
      || connectivityRef.current !== 'online'
      || !before.scopeToken
      || !scopedOrganizationId
      || !scopedBranchId) return null
    const item = await repairCatalogService.lookupBarcode({
      organizationId: scopedOrganizationId,
      branchId: scopedBranchId,
      barcode,
      vatSettings: branchVatSettings,
    })
    const after = repairStore.getState()
    return activeActorRef.current === actorAtStart
      && connectivityRef.current === 'online'
      && after.epoch === before.epoch
      && after.scopeToken === before.scopeToken
      ? item
      : null
  }

  const printRepair = async (kind: RepairPrintKind) => {
    const actorAtStart = activeActorRef.current
    const before = repairStore.getState()
    const repairId = before.selectedRepairId
    if (!actorAtStart
      || connectivityRef.current !== 'online'
      || !repairId
      || before.workspace?.repair.id !== repairId
      || !before.scopeToken) {
      setError(t('repairs.messages.printFailed', { defaultValue: 'The repair document could not be queued securely.' }))
      return
    }
    setIsMutating(true)
    setError(null)
    try {
      const queued = await repairService.enqueuePrint({
        scopeToken: before.scopeToken,
        repairId,
        kind,
      })
      const afterQueue = repairStore.getState()
      if (activeActorRef.current !== actorAtStart
        || connectivityRef.current !== 'online'
        || afterQueue.epoch !== before.epoch
        || afterQueue.scopeToken !== before.scopeToken
        || queued.scopeToken !== before.scopeToken
        || queued.repairId !== repairId
        || queued.kind !== kind
        || queued.queued !== true) {
        throw new Error('REPAIR_SCOPE_CHANGED')
      }
    } catch {
      setError(t('repairs.messages.printFailed', { defaultValue: 'The repair document could not be queued securely.' }))
    } finally {
      setIsMutating(false)
    }
  }

  const refreshAuthoritativeRepair = async (repairId: string) => {
    const actorAtStart = activeActorRef.current
    const before = repairStore.getState()
    if (!actorAtStart
      || connectivityRef.current !== 'online'
      || before.selectedRepairId !== repairId
      || before.workspace?.repair.id !== repairId) {
      throw new Error('REPAIR_SCOPE_CHANGED')
    }
    const results = await Promise.allSettled([
      before.loadRepairs(before.lastListQuery ?? LIST_QUERY),
      before.loadWorkspace(repairId),
      before.loadAttachments(repairId),
    ])
    const after = repairStore.getState()
    if (results.some((result) => result.status === 'rejected')
      || activeActorRef.current !== actorAtStart
      || connectivityRef.current !== 'online'
      || after.selectedRepairId !== repairId) {
      throw new Error('REPAIR_REFRESH_FAILED')
    }
  }

  const resolveConflict = async (conflictId: string, resolution: RepairConflictResolution) => {
    const actorAtStart = activeActorRef.current
    if (!actorAtStart
      || connectivityRef.current !== 'online'
      || repairStore.getState().settings?.capabilities.update !== true) {
      setError(t('repairs.messages.commandFailed'))
      return
    }
    setIsMutating(true)
    setError(null)
    try {
      const result = await repairStore.getState().resolveConflict(conflictId, resolution)
      if (!result) throw new Error('REPAIR_SCOPE_CHANGED')
      if (activeActorRef.current !== actorAtStart) throw new Error('REPAIR_STAFF_SESSION_CHANGED')
    } catch {
      setError(t('repairs.messages.commandFailed'))
    } finally {
      setIsMutating(false)
    }
  }

  const selectedAttachments = selectedRepairId
    ? attachmentsByRepairId[selectedRepairId] ?? []
    : []
  const visibleWorkspace = workspace?.capabilities?.read && workspace.repair.id === selectedRepairId ? workspace : null

  // Roster presence selects whose PIN the existing renewal asks for. A published actor
  // lends authority only after native verification, so the prompt must work without one.
  const renewal = needsShiftActorPin && shiftStaffId && branchId
    ? <RepairShiftActorRenewal staffId={shiftStaffId} staffName={shiftStaffName} branchId={branchId} />
    : null;
  if (!activeActorKey) {
    return (
      <div className="m-4 space-y-3 text-slate-950 dark:text-white">
        <h1 className="text-2xl font-bold tracking-tight">{t('repairs.title')}</h1>
        <p role="status" className="rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) p-4 text-sm">
          {t('repairs.messages.activeShiftRequired')}
        </p>
        {shiftOpenedBySupport ? renewal : null}
      </div>
    )
  }

  return (
    <div className={intakeOverlay ? 'contents' : 'flex h-full min-h-0 flex-col'}>
      {renewal}
      {!intakeOverlay && <>
      {error && !needsShiftActorPin && <div role="alert" className="mx-4 mt-3 shrink-0 rounded-xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-3 text-sm text-red-800 dark:text-red-200">{error}</div>}
      <div className="min-h-0 flex-1">
        <RepairsShell
          guided={!finishOnly && guidedId !== null}
          onLater={() => {
            setGuidedId(null)
            onReturnToDashboard?.()
          }}
          key={`${scopedOrganizationId ?? 'no-org'}:${scopedBranchId ?? 'no-branch'}:${activeActorKey ?? 'no-actor'}`}
          repairs={repairs}
          pagination={pagination}
          workspace={!guidedId || guidedId === visibleWorkspace?.repair.id ? visibleWorkspace : null}
          staffNames={staffDirectory?.branchId === scopedBranchId ? staffDirectory?.names : undefined}
          attachments={selectedAttachments}
          conflicts={conflicts}
          isLoading={isLoading}
          isOffline={connectivity === 'offline'}
          quickServiceEnabled={settings?.quickServiceEnabled === true}
          finishOnly={finishOnly}
          canCreateRepair={!finishOnly && settingsSnapshot?.capabilities.create === true}
          canResolveConflicts={connectivity === 'online'
            && hasActiveShift
            && settingsSnapshot?.capabilities.update === true
            && !isMutating}
          notificationState={notification && notification.repairId === visibleWorkspace?.repair.id ? notification.state : null}
          attachmentPolicy={settings?.attachmentPolicy ?? null}
          connectivity={connectivity}
          hasActiveShift={hasActiveShift}
          currentStaffId={normalizeUuid(currentStaffId) ?? null}
          isMutating={isMutating}
          onRefresh={() => void refresh()}
          onListQueryChange={(query) => void loadListPage(query)}
          onSelectRepair={(repairId) => void selectRepair(repairId)}
          onNewRepair={() => !finishOnly && settingsSnapshot?.capabilities.create && setIntakeIntent('new_repair')}
          onQuickService={() => !finishOnly && settingsSnapshot?.capabilities.create && settings?.quickServiceEnabled === true && setIntakeIntent('quick_service')}
          onResolveConflict={(conflictId, resolution) => void resolveConflict(conflictId, resolution)}
          onExecuteCommand={executeCommand}
          onStagePhoto={stagePhoto}
          onOpenAttachment={(attachmentId) => void openAttachment(attachmentId)}
          onCatalogSearch={scopedOrganizationId && scopedBranchId ? searchCatalog : undefined}
          onCatalogBarcodeLookup={scopedOrganizationId && scopedBranchId ? lookupCatalogBarcode : undefined}
          repairDepositSupported={settings?.repairDepositSupported === true}
          onMoneyBusyChange={setIsMutating}
          onAuthoritativeRefresh={refreshAuthoritativeRepair}
          onPrintRepair={printRepair}
        />
      </div>
      </>}
      <RepairIntakeDialog
        isOpen={!finishOnly && intakeIntent !== null && (!isLoading || (!intakeOverlay && settings !== null))}
        draftScope={settingsSnapshot?.capabilities.create && scopedOrganizationId && scopedBranchId
          ? draftScope(draftOwner(scopedOrganizationId, scopedBranchId, activeActorKey), settingsSnapshot.scopeToken)
          : undefined}
        onLater={() => {
          setIntakeIntent(null)
          onReturnToDashboard?.()
        }}
        intent={intakeIntent ?? 'new_repair'}
        settings={settingsSnapshot?.capabilities.create ? settings : null}
        connectivity={connectivity}
        isSubmitting={isMutating}
        onClose={() => {
          if (isMutating) return
          setIntakeIntent(null)
          if (intakeOverlay) onReturnToDashboard?.()
        }}
        onSearchCustomers={async (search) => {
          const actorAtStart = activeActorRef.current
          const before = repairStore.getState()
          if (!actorAtStart || connectivityRef.current !== 'online' || !before.scopeToken) return []
          const response = await repairService.searchCustomers({ search, limit: 20, offset: 0 })
          const after = repairStore.getState()
          return activeActorRef.current === actorAtStart
            && connectivityRef.current === 'online'
            && after.epoch === before.epoch
            && after.scopeToken === before.scopeToken
            && response.scopeToken === before.scopeToken
            ? response.customers
            : []
        }}
        onLoadDevices={async (customerId) => {
          const actorAtStart = activeActorRef.current
          const before = repairStore.getState()
          if (!actorAtStart || connectivityRef.current !== 'online' || !before.scopeToken) return []
          const response = await repairService.customerDevices(customerId)
          const after = repairStore.getState()
          return activeActorRef.current === actorAtStart
            && connectivityRef.current === 'online'
            && after.epoch === before.epoch
            && after.scopeToken === before.scopeToken
            && response.scopeToken === before.scopeToken
            ? response.devices
            : []
        }}
        onCreateDevice={async (draft: RepairDeviceDraft) => {
          const actorAtStart = activeActorRef.current
          const before = repairStore.getState()
          if (!actorAtStart || connectivityRef.current !== 'online' || !before.scopeToken) return []
          const response = await repairService.createCustomerDevice(draft)
          const after = repairStore.getState()
          return activeActorRef.current === actorAtStart
            && connectivityRef.current === 'online'
            && after.epoch === before.epoch
            && after.scopeToken === before.scopeToken
            && response.scopeToken === before.scopeToken
            ? response.devices
            : []
        }}
        onSubmit={submitIntake}
      />
    </div>
  )
}
