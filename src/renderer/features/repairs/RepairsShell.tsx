import { isRepairEstimateOpen, repairDeliveryQuote, repairEstimateState } from '../../../../../shared/types/repair-estimate-state'
import React, { useEffect, useMemo, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import {
  AlertTriangle,
  ArrowLeft,
  Camera,
  CircleDollarSign,
  Clock3,
  ExternalLink,
  List,
  Plus,
  Printer,
  RefreshCw,
  Search,
  ShieldAlert,
  Smartphone,
  Wrench,
  Zap,
} from 'lucide-react'
import type {
  RepairAttachmentSnapshot,
  RepairAttachmentPolicySnapshot,
  RepairCommand,
  RepairConflictResolution,
  RepairConflictSnapshot,
  RepairListItemSnapshot,
  RepairPaginationSnapshot,
  RepairPriority,
  RepairStatus,
  RepairSyncState,
  RepairWorkspaceSnapshot,
} from './contracts'
import { repairSearchQuery, shortRepairReference } from './repairReference'
import { RepairWorkspaceActions } from './RepairWorkspaceActions'
import { RepairGuide } from './RepairGuide'
import { repairGuideStep } from '../../../../../shared/types/repair-guide'
import type { RepairCatalogItem, RepairCatalogKind } from './RepairCatalogService'
import { RepairMoneyPanel, type RepairMoneyService } from './RepairMoneyPanel'
import type { RepairConnectivity } from './policy'
import { CustomerMessagingPanel } from '../customer-messaging/CustomerMessagingPanel'
import { useCustomerMessagingAssignment } from '../../services/store-acquisitions'

export type RepairTabId =
  | 'overview'
  | 'diagnosis'
  | 'partsLabour'
  | 'estimateApproval'
  | 'timeline'
  | 'photos'
  | 'payments'
  | 'communication'

type DueFilter = 'all' | 'overdue'

interface RepairsShellProps {
  guided?: boolean
  onLater?: () => void
  repairs: RepairListItemSnapshot[]
  pagination?: RepairPaginationSnapshot | null
  workspace: RepairWorkspaceSnapshot | null
  staffNames?: Readonly<Record<string, string>>
  attachments: RepairAttachmentSnapshot[]
  conflicts: RepairConflictSnapshot[]
  isLoading: boolean
  isOffline: boolean
  quickServiceEnabled: boolean
  finishOnly?: boolean
  canCreateRepair?: boolean
  canResolveConflicts?: boolean
  notificationState?: string | null
  onRefresh: () => void
  onListQueryChange?: (query: { status: RepairStatus | null; search: string | null; offset: number }) => void
  onSelectRepair: (repairId: string) => void
  onNewRepair: () => void
  onQuickService: () => void
  onResolveConflict: (
    conflictId: string,
    resolution: RepairConflictResolution,
  ) => void
  attachmentPolicy?: RepairAttachmentPolicySnapshot | null
  connectivity?: RepairConnectivity
  hasActiveShift?: boolean
  currentStaffId?: string | null
  isMutating?: boolean
  onExecuteCommand?: (command: RepairCommand) => Promise<void>
  onStagePhoto?: (file: File) => Promise<void>
  onOpenAttachment?: (attachmentId: string) => void
  onCatalogSearch?: (kind: RepairCatalogKind, query: string) => Promise<RepairCatalogItem[]>
  onCatalogBarcodeLookup?: (barcode: string) => Promise<RepairCatalogItem | null>
  repairDepositSupported?: boolean
  moneyService?: RepairMoneyService
  onMoneyBusyChange?: (busy: boolean) => void
  onAuthoritativeRefresh?: (repairId: string) => Promise<void>
  onPrintRepair?: (kind: 'repair_intake' | 'repair_label') => Promise<void>
}

const TAB_IDS: RepairTabId[] = [
  'overview',
  'diagnosis',
  'partsLabour',
  'estimateApproval',
  'timeline',
  'photos',
  'payments',
  'communication',
]

const TERMINAL_STATUSES = new Set<RepairStatus>([
  'delivered',
  'cancelled',
  'unrepairable',
])

const TIMELINE_EVENT_KEYS: Readonly<Record<string, string>> = {
  created: 'repairs.timeline.created',
  status_changed: 'repairs.timeline.status_changed',
  note_added: 'repairs.timeline.note_added',
  assignment_changed: 'repairs.timeline.assignment_changed',
  diagnosis_updated: 'repairs.timeline.diagnosis_updated',
  line_changed: 'repairs.timeline.line_changed',
  part_consumed: 'repairs.timeline.part_consumed',
  part_reversed: 'repairs.timeline.part_reversed',
  estimate_created: 'repairs.timeline.estimate_created',
  approval_recorded: 'repairs.timeline.approval_recorded',
  attachment_added: 'repairs.timeline.attachment_added',
  attachment_retention_changed: 'repairs.timeline.attachment_retention_changed',
  settlement_linked: 'repairs.timeline.settlement_linked',
  branch_transferred: 'repairs.timeline.branch_transferred',
  reopened: 'repairs.timeline.reopened',
}

const cardClass =
  'rounded-2xl border border-slate-200 bg-white/85 shadow-xs backdrop-blur-xl dark:border-white/10 dark:bg-zinc-950/75'

function isRepairOverdue(repair: RepairListItemSnapshot, now: number): boolean {
  if (!repair.dueAt || TERMINAL_STATUSES.has(repair.status)) return false
  const due = Date.parse(repair.dueAt)
  return Number.isFinite(due) && due < now
}

function LockedSurface({
  icon: Icon,
  message,
}: {
  icon: React.ComponentType<{ className?: string; 'aria-hidden'?: boolean }>
  message: string
}) {
  return (
    <div className="flex gap-3 rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) p-4 text-sm text-slate-950 dark:text-zinc-100">
      <Icon aria-hidden className="mt-0.5 h-5 w-5 shrink-0" />
      <p>{message}</p>
    </div>
  )
}

function RepairStatusPill({
  status,
  syncState,
}: {
  status: RepairStatus
  syncState: RepairSyncState
}) {
  const { t } = useTranslation()
  const tone = status === 'ready'
    ? 'border-(--pos-s-border) bg-(--pos-s-surface-2) text-emerald-800 dark:text-emerald-200'
    : status === 'cancelled' || status === 'unrepairable'
      ? 'border-(--pos-s-border) bg-(--pos-s-surface-2) text-red-800 dark:text-red-200'
      : 'border-(--pos-s-border) bg-(--pos-s-surface-2) text-blue-800 dark:text-blue-200'

  return (
    <span className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-1 text-xs font-semibold ${tone}`}>
      <span aria-hidden className="h-1.5 w-1.5 rounded-full bg-current" />
      {t(`repairs.status.${status}`)}
      {/* #157: «needs_refetch» is the cache's own note that a workspace is reread on open; every list read sets
          it, so «Needs refresh» stayed on every card even after a refresh. Staff see only what they act on. */}
      {(syncState === 'queued' || syncState === 'conflict') && (
        <span className="font-normal opacity-80">· {t(`repairs.sync.${syncState === 'queued' ? 'pending' : syncState}`)}</span>
      )}
    </span>
  )
}

// Repair simulation #155 (03/12/2026): amounts read «129.00 EUR»; the money panel already formats with Intl.
// Unit prices keep up to four decimals, as the catalogue snapshot stores them.
export function formatRepairMoney(amount: number, currency: string, language: string, maxFractionDigits = 2): string {
  try {
    return new Intl.NumberFormat(language, {
      style: 'currency',
      currency,
      minimumFractionDigits: 2,
      maximumFractionDigits: Math.max(2, maxFractionDigits),
    }).format(amount)
  } catch {
    return `${amount.toFixed(2)} ${currency}`
  }
}

function RepairConflictInbox({
  conflicts,
  onResolve,
  canResolve,
}: {
  conflicts: RepairConflictSnapshot[]
  onResolve: RepairsShellProps['onResolveConflict']
  canResolve: boolean
}) {
  const { t } = useTranslation()

  return (
    <section
      aria-label={t('repairs.panels.conflictsTitle')}
      className={`${cardClass} p-4`}
      role="region"
    >
      <div className="mb-3 flex items-center gap-2">
        <ShieldAlert aria-hidden className="h-5 w-5 text-blue-500" />
        <h2 className="text-base font-semibold text-slate-900 dark:text-white">
          {t('repairs.panels.conflictsTitle')}
        </h2>
      </div>
      {conflicts.length > 0 && !canResolve && (
        <p id="repair-conflict-disabled-reason" className="mb-3 rounded-xl border border-(--pos-s-border) bg-(--pos-s-surface-2) p-3 text-sm">
          {t('repairs.messages.conflictResolutionUnavailable')}
        </p>
      )}
      {conflicts.length === 0 ? (
        <p className="text-sm text-slate-600 dark:text-zinc-400">
          {t('repairs.panels.conflictsEmpty')}
        </p>
      ) : (
        <ul className="space-y-3">
          {conflicts.map((conflict) => (
            <li key={conflict.conflictId} className="rounded-xl border border-(--pos-s-border) p-3">
              <p className="font-semibold text-slate-900 dark:text-white">
                {shortRepairReference(conflict.displayNumber) ?? t('repairs.fields.notRecorded')}
              </p>
              <p className="mt-1 text-xs text-slate-600 dark:text-zinc-400">
                {t(`repairs.status.${conflict.status}`)} · v{conflict.expectedVersion} → v{conflict.currentVersion}
              </p>
              <div className="mt-3 flex flex-wrap gap-2">
                <button
                  type="button"
                  disabled={!canResolve}
                  aria-describedby={!canResolve ? 'repair-conflict-disabled-reason' : undefined}
                  className="min-h-11 rounded-xl border border-slate-300 px-3 py-2 text-sm font-semibold disabled:opacity-45 dark:border-white/15"
                  onClick={() => onResolve(conflict.conflictId, 'accept_server')}
                >
                  {t('repairs.actions.acceptServer')}
                </button>
                <button
                  type="button"
                  disabled={!canResolve}
                  aria-describedby={!canResolve ? 'repair-conflict-disabled-reason' : undefined}
                  className="min-h-11 rounded-xl bg-(--pos-s-sel-bg) px-3 py-2 text-sm font-semibold text-black disabled:opacity-45"
                  onClick={() => onResolve(conflict.conflictId, 'rebase')}
                >
                  {t('repairs.actions.rebase')}
                </button>
              </div>
            </li>
          ))}
        </ul>
      )}
    </section>
  )
}

function WorkspacePanel({
  tab,
  assigneeLabel,
  workspace,
  attachments,
  attachmentPolicy,
  connectivity,
  hasActiveShift,
  currentStaffId,
  isMutating,
  onExecuteCommand,
  onStagePhoto,
  onOpenAttachment,
  onCatalogSearch,
  onCatalogBarcodeLookup,
  repairDepositSupported,
  moneyService,
  onMoneyBusyChange,
  onAuthoritativeRefresh,
  onOpenEstimate,
  onPrintRepair,
}: {
  tab: RepairTabId
  assigneeLabel: string
  workspace: RepairWorkspaceSnapshot
  attachments: RepairAttachmentSnapshot[]
  attachmentPolicy: RepairAttachmentPolicySnapshot | null
  connectivity: RepairConnectivity
  hasActiveShift: boolean
  currentStaffId: string | null
  isMutating: boolean
  onExecuteCommand?: (command: RepairCommand) => Promise<void>
  onStagePhoto?: (file: File) => Promise<void>
  onOpenAttachment?: (attachmentId: string) => void
  onCatalogSearch?: (kind: RepairCatalogKind, query: string) => Promise<RepairCatalogItem[]>
  onCatalogBarcodeLookup?: (barcode: string) => Promise<RepairCatalogItem | null>
  repairDepositSupported: boolean
  moneyService?: RepairMoneyService
  onMoneyBusyChange: (busy: boolean) => void
  onAuthoritativeRefresh: (repairId: string) => Promise<void>
  onOpenEstimate: () => void
  onPrintRepair?: (kind: 'repair_intake' | 'repair_label') => Promise<void>
}) {
  const { t, i18n } = useTranslation()
  const repair = workspace.repair
  const dateFormatter = useMemo(
    () => new Intl.DateTimeFormat(i18n.language, { dateStyle: 'medium', timeStyle: 'short' }),
    [i18n.language],
  )
  const actions = onExecuteCommand && onStagePhoto ? (
    <RepairWorkspaceActions
      tab={tab}
      workspace={workspace}
      attachmentPolicy={attachmentPolicy}
      connectivity={connectivity}
      hasActiveShift={hasActiveShift}
      currentStaffId={currentStaffId}
      isBusy={isMutating}
      onExecuteCommand={onExecuteCommand}
      onStagePhoto={onStagePhoto}
      onCatalogSearch={onCatalogSearch}
      onCatalogBarcodeLookup={onCatalogBarcodeLookup}
    />
  ) : null

  if (tab === 'overview') {
    return (
      <div className="space-y-4">
        <dl className="grid gap-3 sm:grid-cols-2 xl:grid-cols-3">
          <div><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.fields.customer')}</dt><dd className="mt-1 text-sm">{workspace.customer?.displayName ?? t('repairs.fields.anonymous')}</dd></div>
          <div><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.fields.device')}</dt><dd className="mt-1 text-sm">{workspace.device?.label || [workspace.device?.manufacturer, workspace.device?.model].filter(Boolean).join(' ') || t('repairs.fields.notRecorded')}</dd></div>
          <div><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.fields.assignedTo')}</dt><dd className="mt-1 text-sm">{assigneeLabel}</dd></div>
          <div><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.fields.dueAt')}</dt><dd className="mt-1 text-sm">{repair.dueAt ? dateFormatter.format(new Date(repair.dueAt)) : t('repairs.fields.notRecorded')}</dd></div>
          <div className="sm:col-span-2"><dt className="text-xs font-semibold uppercase text-slate-500">{t('repairs.fields.intakeNotes')}</dt><dd className="mt-1 whitespace-pre-wrap text-sm">{repair.intakeNotes || t('repairs.fields.notRecorded')}</dd></div>
        </dl>
        {onPrintRepair ? (
          <div className="flex flex-wrap gap-2">
            <button type="button" disabled={connectivity !== 'online' || !hasActiveShift || isMutating} onClick={() => void onPrintRepair('repair_intake')} className="inline-flex min-h-11 items-center gap-2 rounded-xl border border-blue-500 px-4 text-sm font-semibold disabled:opacity-45"><Printer aria-hidden className="h-4 w-4" />{t('repairs.actions.printIntake', { defaultValue: 'Print intake' })}</button>
            <button type="button" disabled={connectivity !== 'online' || !hasActiveShift || isMutating} onClick={() => void onPrintRepair('repair_label')} className="inline-flex min-h-11 items-center gap-2 rounded-xl border border-blue-500 px-4 text-sm font-semibold disabled:opacity-45"><Printer aria-hidden className="h-4 w-4" />{t('repairs.actions.printLabel', { defaultValue: 'Print label' })}</button>
          </div>
        ) : <LockedSurface icon={Wrench} message={t('repairs.locked.printing')} />}
        {actions}
      </div>
    )
  }

  if (tab === 'diagnosis') {
    return (
      <div className="space-y-4">
        <h3 className="text-base font-semibold">{t('repairs.tabs.diagnosis')}</h3>
        <p className="mt-3 whitespace-pre-wrap text-sm text-slate-700 dark:text-zinc-300">
          {repair.diagnosis || t('repairs.fields.notRecorded')}
        </p>
        {actions}
      </div>
    )
  }

  if (tab === 'partsLabour') {
    return (
      <div className="space-y-4">
        {workspace.lines.length === 0 ? (
          <p className="text-sm text-slate-600 dark:text-zinc-400">{t('repairs.panels.partsEmpty')}</p>
        ) : (
          <ul className="divide-y divide-slate-200 dark:divide-white/10">
            {workspace.lines.map((line) => (
              <li key={line.id} className="flex justify-between gap-4 py-3 text-sm">
                <span>{line.nameSnapshot}</span>
                <span>{line.quantity} × {formatRepairMoney(line.unitPriceSnapshot, repair.currency, i18n.language, 4)}</span>
              </li>
            ))}
          </ul>
        )}
        {!onCatalogSearch && <LockedSurface icon={Search} message={t('repairs.locked.catalog')} />}
        {actions}
      </div>
    )
  }

  if (tab === 'estimateApproval') {
    return (
      <div className="space-y-4">
        {workspace.estimates.length === 0 ? (
          <p className="text-sm text-slate-600 dark:text-zinc-400">{t('repairs.panels.estimateEmpty')}</p>
        ) : (
          <ul className="space-y-3">
            {workspace.estimates.map((estimate) => (
              <li key={estimate.id} className="rounded-xl border border-slate-200 p-3 dark:border-white/10">
                <span className="font-semibold">v{estimate.version}</span>
                <span className="float-right font-semibold">{formatRepairMoney(estimate.totalAmount, estimate.currency, i18n.language)}</span>
              </li>
            ))}
          </ul>
        )}
        {actions}
      </div>
    )
  }

  if (tab === 'timeline') {
    return workspace.timeline.length === 0 ? (
      <p className="text-sm text-slate-600 dark:text-zinc-400">{t('repairs.panels.timelineEmpty')}</p>
    ) : (
      <ol className="space-y-3">
        {workspace.timeline.map((event) => (
          <li key={event.id} className="flex gap-3 text-sm">
            <Clock3 aria-hidden className="mt-0.5 h-4 w-4 shrink-0 text-blue-500" />
            <span>{t(TIMELINE_EVENT_KEYS[event.eventType] ?? 'repairs.timeline.unknown')}</span>
            <time className="ml-auto text-slate-500">{dateFormatter.format(new Date(event.occurredAt))}</time>
          </li>
        ))}
      </ol>
    )
  }

  if (tab === 'photos') {
    return (
      <div className="space-y-4">
        {attachments.length === 0 ? (
          <p className="text-sm text-slate-600 dark:text-zinc-400">{t('repairs.panels.photosEmpty')}</p>
        ) : (
          <ul className="grid gap-3 sm:grid-cols-2">
            {attachments.map((attachment) => (
              <li key={attachment.id} className="flex items-center gap-3 rounded-xl border border-slate-200 p-3 dark:border-white/10">
                <Camera aria-hidden className="h-5 w-5 text-blue-500" />
                <div className="min-w-0 flex-1"><p className="text-sm font-semibold">{attachment.mimeType}</p><p className="text-xs text-slate-500">{Math.ceil(attachment.byteSize / 1024)} KB</p></div>
                <button
                  type="button"
                  disabled={connectivity !== 'online' || !onOpenAttachment || isMutating}
                  onClick={() => onOpenAttachment?.(attachment.id)}
                  className="inline-flex min-h-11 items-center gap-2 rounded-xl border border-slate-300 px-3 py-2 text-sm font-semibold disabled:cursor-not-allowed disabled:opacity-45 dark:border-white/15"
                >
                  <ExternalLink aria-hidden className="h-4 w-4" />
                  {t('repairs.actions.openAttachment')}
                </button>
              </li>
            ))}
          </ul>
        )}
        {actions}
      </div>
    )
  }

  if (tab === 'payments') {
    const lastTransferVersion = Math.max(0, ...workspace.timeline
      .filter(event => event.eventType === 'branch_transferred').map(event => event.aggregateVersion))
    const estimate = repairEstimateState(workspace.estimates, workspace.approvals, lastTransferVersion)
    const quote = estimate.accepted && repairDeliveryQuote(
      estimate.accepted, workspace.estimates, workspace.approvals,
      workspace.timeline.filter(event => event.eventType === 'settlement_linked').map(event => event.aggregateVersion),
      snapshot => ({ totalMinor: Math.round(snapshot.totalAmount * 100), taxMinor: Math.round(snapshot.taxAmount * 100) }),
    )
    return <RepairMoneyPanel
      repairId={repair.id}
      repairVersion={repair.version}
      repairStatus={repair.status}
      currency={repair.currency}
      capabilities={workspace.capabilities}
      allowedTransitions={workspace.allowedTransitions}
      acceptedQuote={quote}
      requiresReissue={isRepairEstimateOpen(repair.status) && estimate.requiresReissue}
      pendingEstimateVersion={isRepairEstimateOpen(repair.status) ? estimate.pendingVersion : null}
      rejectedWithoutAcceptance={estimate.rejectedWithoutAcceptance}
      onOpenEstimate={onOpenEstimate}
      repairDepositSupported={repairDepositSupported}
      connectivity={connectivity}
      hasActiveShift={hasActiveShift}
      isBusy={isMutating}
      moneyService={moneyService}
      onBusyChange={onMoneyBusyChange}
      onAuthoritativeRefresh={onAuthoritativeRefresh}
    />
  }

  return <CustomerMessagingPanel
    customerId={workspace.customer?.id ?? null}
    repairId={repair.id}
    ready={repair.status === 'ready'}
    repairVersion={repair.version}
    repairNumber={repair.displayNumber}
    customerName={workspace.customer?.displayName ?? t('repairs.fields.anonymous')}
    deviceLabel={workspace.device?.label || [workspace.device?.manufacturer, workspace.device?.model].filter(Boolean).join(' ') || t('repairs.fields.notRecorded')}
    online={connectivity === 'online'}
  />
}

function RepairWorkspace({
  guided = false,
  onLater,
  assigneeLabel,
  workspace,
  attachments,
  attachmentPolicy,
  connectivity,
  hasActiveShift,
  currentStaffId,
  isMutating,
  onExecuteCommand,
  onStagePhoto,
  onOpenAttachment,
  onCatalogSearch,
  onCatalogBarcodeLookup,
  repairDepositSupported,
  moneyService,
  onMoneyBusyChange,
  onAuthoritativeRefresh,
  onPrintRepair,
}: {
  guided?: boolean
  onLater?: () => void
  workspace: RepairWorkspaceSnapshot
  assigneeLabel: string
  attachments: RepairAttachmentSnapshot[]
  attachmentPolicy: RepairAttachmentPolicySnapshot | null
  connectivity: RepairConnectivity
  hasActiveShift: boolean
  currentStaffId: string | null
  isMutating: boolean
  onExecuteCommand?: (command: RepairCommand) => Promise<void>
  onStagePhoto?: (file: File) => Promise<void>
  onOpenAttachment?: (attachmentId: string) => void
  onCatalogSearch?: (kind: RepairCatalogKind, query: string) => Promise<RepairCatalogItem[]>
  onCatalogBarcodeLookup?: (barcode: string) => Promise<RepairCatalogItem | null>
  repairDepositSupported: boolean
  moneyService?: RepairMoneyService
  onMoneyBusyChange: (busy: boolean) => void
  onAuthoritativeRefresh: (repairId: string) => Promise<void>
  onPrintRepair?: (kind: 'repair_intake' | 'repair_label') => Promise<void>
}) {
  const { t } = useTranslation()
  const messagingAssignment = useCustomerMessagingAssignment()
  const tabs = messagingAssignment === null ? TAB_IDS.filter(tab => tab !== 'communication') : TAB_IDS
  const [selectedTab, setActiveTab] = useState<RepairTabId>('overview')
  const [details, setDetails] = useState(false)
  // An unanswered quote can still have a raw status of "diagnosing".
  const showWaiting = guided && !details && workspace.repair.status === 'diagnosing' && repairGuideStep(workspace) === 'approval'
  const activeTab = selectedTab === 'communication' && messagingAssignment === null ? 'overview' : selectedTab
  useEffect(() => {
    if (selectedTab !== activeTab) setActiveTab(activeTab)
  }, [activeTab, selectedTab])
  const tabRefs = useRef<Array<HTMLButtonElement | null>>([])
  const repairReference = shortRepairReference(workspace.repair.displayNumber, ...workspace.aliases)
    ?? t('repairs.fields.notRecorded')

  const selectTab = (index: number) => {
    const normalizedIndex = (index + tabs.length) % tabs.length
    setActiveTab(tabs[normalizedIndex])
    tabRefs.current[normalizedIndex]?.focus()
  }

  const openDetails = (tab: RepairTabId) => {
    setActiveTab(tab)
    setDetails(true)
  }
  const renderPanel = (tab: RepairTabId) => (
    <WorkspacePanel
      tab={tab}
      assigneeLabel={assigneeLabel}
      onOpenEstimate={() => openDetails('estimateApproval')}
      workspace={workspace}
      attachments={attachments}
      attachmentPolicy={attachmentPolicy}
      connectivity={connectivity}
      hasActiveShift={hasActiveShift}
      currentStaffId={currentStaffId}
      isMutating={isMutating}
      onExecuteCommand={onExecuteCommand}
      onStagePhoto={onStagePhoto}
      onOpenAttachment={onOpenAttachment}
      onCatalogSearch={onCatalogSearch}
      onCatalogBarcodeLookup={onCatalogBarcodeLookup}
      repairDepositSupported={repairDepositSupported}
      moneyService={moneyService}
      onMoneyBusyChange={onMoneyBusyChange}
      onAuthoritativeRefresh={onAuthoritativeRefresh}
      onPrintRepair={onPrintRepair}
    />
  )
  return (
    <section className={`${cardClass} flex min-h-0 flex-col overflow-hidden`} aria-label={t('repairs.a11y.currentRepair', { number: repairReference })}>
      <header className="border-b border-slate-200 p-4 dark:border-white/10">
        <div className="flex flex-wrap items-center justify-between gap-3">
          {guided && <button type="button" disabled={isMutating} onClick={details ? () => setDetails(false) : onLater}
            className="pos-glass-field inline-flex min-h-11 items-center gap-2 px-4 text-sm font-semibold disabled:opacity-50">
            <ArrowLeft aria-hidden size={17} />
            {details ? t('repairs.guide.backToGuide') : t(workspace.repair.status === 'delivered' ? 'repairs.actions.close' : 'repairs.guide.later')}
          </button>}
          <div>
            <p className="text-lg font-bold text-slate-950 dark:text-white">{repairReference}</p>
            <p className="mt-1 text-sm text-slate-600 dark:text-zinc-400">
              {guided && workspace.customer && <>{workspace.customer.displayName} · </>}
              {workspace.device?.label || [workspace.device?.manufacturer, workspace.device?.model].filter(Boolean).join(' ') || t('repairs.fields.notRecorded')}
            </p>
          </div>
          <RepairStatusPill status={showWaiting ? 'waiting_customer_approval' : workspace.repair.status} syncState={workspace.syncState} />
          {guided && !details && <button type="button" disabled={isMutating} onClick={() => openDetails('overview')}
            className="pos-glass-field inline-flex min-h-11 items-center gap-2 px-4 text-sm font-semibold disabled:opacity-50">
            <List aria-hidden size={17} />{t('repairs.guide.all')}
          </button>}
        </div>
      </header>
      {guided && !details && onExecuteCommand && onStagePhoto ? (
        <RepairGuide
          workspace={workspace}
          assigneeLabel={assigneeLabel}
          connectivity={connectivity}
          hasActiveShift={hasActiveShift}
          currentStaffId={currentStaffId}
          isBusy={isMutating}
          onExecuteCommand={onExecuteCommand}
          onStagePhoto={onStagePhoto}
          onCatalogSearch={onCatalogSearch}
          onCatalogBarcodeLookup={onCatalogBarcodeLookup}
          attachmentPolicy={attachmentPolicy}
          renderPanel={renderPanel}
          formatMoney={formatRepairMoney}
          onPrintRepair={onPrintRepair}
        />
      ) : <>
      <div
        aria-label={t('repairs.a11y.tabHint')}
        className="flex shrink-0 gap-1 overflow-x-auto border-b border-slate-200 px-3 py-2 dark:border-white/10"
        role="tablist"
      >
        {tabs.map((tab, index) => (
          <button
            key={tab}
            ref={(node) => { tabRefs.current[index] = node }}
            id={`repair-tab-${tab}`}
            type="button"
            role="tab"
            aria-selected={activeTab === tab}
            aria-controls={`repair-panel-${tab}`}
            tabIndex={activeTab === tab ? 0 : -1}
            onClick={() => setActiveTab(tab)}
            onKeyDown={(event) => {
              if (event.key === 'ArrowRight') {
                event.preventDefault()
                selectTab(index + 1)
              } else if (event.key === 'ArrowLeft') {
                event.preventDefault()
                selectTab(index - 1)
              } else if (event.key === 'Home') {
                event.preventDefault()
                selectTab(0)
              } else if (event.key === 'End') {
                event.preventDefault()
                selectTab(tabs.length - 1)
              }
            }}
            className={`min-h-11 shrink-0 rounded-xl px-3 py-2 text-sm font-semibold ${activeTab === tab ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)' : 'text-slate-700 dark:text-zinc-300'}`}
          >
            {t(`repairs.tabs.${tab}`)}
          </button>
        ))}
      </div>
      <div
        id={`repair-panel-${activeTab}`}
        role="tabpanel"
        aria-labelledby={`repair-tab-${activeTab}`}
        className="min-h-0 flex-1 overflow-y-auto p-4 text-slate-900 dark:text-white"
      >
        {renderPanel(activeTab)}
      </div>
      </>}
    </section>
  )
}

export function RepairsShell({
  guided = false,
  onLater,
  repairs,
  pagination = null,
  workspace,
  staffNames,
  attachments,
  conflicts,
  isLoading,
  isOffline,
  quickServiceEnabled,
  finishOnly = false,
  canCreateRepair = false,
  canResolveConflicts = false,
  notificationState,
  onRefresh,
  onListQueryChange,
  onSelectRepair,
  onNewRepair,
  onQuickService,
  onResolveConflict,
  attachmentPolicy = null,
  connectivity = 'unknown',
  hasActiveShift = false,
  currentStaffId = null,
  isMutating = false,
  onExecuteCommand,
  onStagePhoto,
  onOpenAttachment,
  onCatalogSearch,
  onCatalogBarcodeLookup,
  repairDepositSupported = false,
  moneyService,
  onMoneyBusyChange = () => undefined,
  onAuthoritativeRefresh = async () => undefined,
  onPrintRepair,
}: RepairsShellProps) {
  const { t, i18n } = useTranslation()
  const [search, setSearch] = useState('')
  const [statusFilter, setStatusFilter] = useState<'all' | RepairStatus>('all')
  const [priorityFilter, setPriorityFilter] = useState<'all' | RepairPriority>('all')
  const [dueFilter, setDueFilter] = useState<DueFilter>('all')
  const [syncFilter, setSyncFilter] = useState<'all' | RepairSyncState>('all')
  const didMountListQuery = useRef(false)
  const onListQueryChangeRef = useRef(onListQueryChange)
  onListQueryChangeRef.current = onListQueryChange

  useEffect(() => {
    if (!didMountListQuery.current) {
      didMountListQuery.current = true
      return
    }
    const timer = window.setTimeout(() => {
      onListQueryChangeRef.current?.({
        status: statusFilter === 'all' ? null : statusFilter,
        search: repairSearchQuery(search) || null,
        offset: 0,
      })
    }, 250)
    return () => window.clearTimeout(timer)
  }, [search, statusFilter])

  const filteredRepairs = useMemo(() => {
    const needle = repairSearchQuery(search).toLocaleLowerCase(i18n.language)
    const now = Date.now()
    return repairs.filter((repair) => {
      if (statusFilter !== 'all' && repair.status !== statusFilter) return false
      if (priorityFilter !== 'all' && repair.priority !== priorityFilter) return false
      // #157: a row the cache only marked for reread is synced as far as staff are concerned.
      const visibleSync = repair.syncState === 'needs_refetch' ? 'synced' : repair.syncState
      if (syncFilter !== 'all' && visibleSync !== syncFilter) return false
      if (dueFilter === 'overdue' && !isRepairOverdue(repair, now)) return false
      if (!needle) return true
      const haystack = [repair.displayNumber, ...repair.aliases, repair.safeDeviceLabel ?? '']
        .join(' ')
        .toLocaleLowerCase(i18n.language)
      return haystack.includes(needle)
    })
  }, [dueFilter, i18n.language, priorityFilter, repairs, search, statusFilter, syncFilter])

  const assigneeLabel = (staffId: string | null | undefined) => staffId
    ? staffNames?.[staffId] ?? t('repairs.fields.assigned')
    : t('repairs.fields.unassigned')
  const workspaceRow = repairs.find(row => row.id === workspace?.repair.id)
  const queueAssigneeCurrent = workspace && workspaceRow?.assignedStaffId !== undefined
    && workspaceRow.authoritativeVersion >= workspace.repair.version
  const showQueuedReady = notificationState === 'queued_after_sync'
  const messagingAssignment = useCustomerMessagingAssignment()

  return (
    <main className="flex h-full min-h-0 flex-col gap-4 overflow-hidden p-4 text-slate-950 dark:text-white">
      {guided && !workspace && <button type="button" className="pos-glass-field min-h-11 self-start px-4 font-semibold" onClick={onLater}>{t('common.back')}</button>}
      {!guided && <header className="flex shrink-0 flex-wrap items-start justify-between gap-4">
        <div>
          <h1 className="text-2xl font-bold tracking-tight">{t('repairs.title')}</h1>
          <p className="mt-1 max-w-3xl text-sm text-slate-600 dark:text-zinc-400">{t('repairs.subtitle')}</p>
        </div>
        <div className="flex flex-wrap gap-2">
          <button type="button" onClick={onRefresh} className="inline-flex min-h-11 items-center gap-2 rounded-xl border border-slate-300 px-4 py-2 text-sm font-semibold dark:border-white/15" aria-label={t('repairs.refresh')}>
            <RefreshCw aria-hidden className="h-4 w-4" />
            {t('repairs.refresh')}
          </button>
          {!finishOnly && <>
          <button type="button" disabled={!canCreateRepair || !hasActiveShift} aria-describedby={!canCreateRepair || !hasActiveShift ? 'repair-create-disabled-reason' : undefined} onClick={onNewRepair} className="inline-flex min-h-11 items-center gap-2 rounded-xl bg-blue-600 px-4 py-2 text-sm font-semibold text-white disabled:opacity-50">
            <Plus aria-hidden className="h-4 w-4" />
            {t('repairs.newRepair')}
          </button>
          <button type="button" disabled={!quickServiceEnabled || !canCreateRepair || !hasActiveShift} onClick={onQuickService} aria-describedby={!quickServiceEnabled || !canCreateRepair || !hasActiveShift ? 'repair-create-disabled-reason' : undefined} className="inline-flex min-h-11 items-center gap-2 rounded-xl bg-(--pos-s-sel-bg) px-4 py-2 text-sm font-semibold text-black disabled:cursor-not-allowed disabled:opacity-50">
            <Zap aria-hidden className="h-4 w-4" />
            {t('repairs.quickService')}
          </button>
          </>}
        </div>
        {!finishOnly && (!canCreateRepair || !hasActiveShift) && <p id="repair-create-disabled-reason" className="w-full text-right text-xs text-slate-600 dark:text-zinc-400">{t('repairs.messages.createUnavailable')}</p>}
        {canCreateRepair && hasActiveShift && !quickServiceEnabled && <p className="w-full text-right text-xs text-slate-600 dark:text-zinc-400">{t('repairs.messages.quickServiceOff')}</p>}
      </header>}

      {(isOffline || showQueuedReady) && (
        <div role="status" aria-live="polite" className="flex shrink-0 gap-3 rounded-xl border border-(--pos-s-warn) bg-(--pos-s-warn-bg) p-3 text-sm text-blue-950 dark:text-blue-100">
          <AlertTriangle aria-hidden className="h-5 w-5 shrink-0" />
          <div>
            {isOffline && <p>{t('repairs.messages.offline')}</p>}
            {showQueuedReady && <p className="font-semibold">{t('repairs.messages.readyQueued')}</p>}
            {showQueuedReady && messagingAssignment !== null && <p>{t('repairs.messages.noNotificationSent')}</p>}
          </div>
        </div>
      )}

      <div className={guided ? 'mx-auto flex min-h-0 w-full max-w-5xl flex-1 flex-col' : 'grid min-h-0 flex-1 gap-4 xl:grid-cols-[minmax(20rem,0.8fr)_minmax(0,1.6fr)]'}>
        {!guided && (
        <aside className={`${cardClass} flex min-h-0 flex-col overflow-hidden`} aria-label={t('repairs.title')}>
          <div className="space-y-3 border-b border-slate-200 p-4 dark:border-white/10">
            <label className="block">
              <span className="mb-1 block text-sm font-semibold">{t('repairs.searchLabel')}</span>
              <span className="relative block">
                <Search aria-hidden className="pointer-events-none absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-slate-500" />
                <input type="search" value={search} onChange={(event) => setSearch(event.target.value)} placeholder={t('repairs.searchPlaceholder')} className="min-h-11 w-full rounded-xl border border-slate-300 bg-transparent py-2 pl-10 pr-3 text-sm dark:border-white/15" />
              </span>
            </label>
            <div className="grid grid-cols-2 gap-2">
              <label className="text-xs font-semibold">{t('repairs.filters.status')}<select value={statusFilter} onChange={(event) => setStatusFilter(event.target.value as typeof statusFilter)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-white px-2 text-sm dark:border-white/15 dark:bg-zinc-900"><option value="all">{t('repairs.filters.all')}</option>{(['received', 'diagnosing', 'waiting_customer_approval', 'approved', 'waiting_parts', 'repairing', 'quality_check', 'ready', 'delivered', 'cancelled', 'unrepairable'] as RepairStatus[]).map((status) => <option key={status} value={status}>{t(`repairs.status.${status}`)}</option>)}</select></label>
              <label className="text-xs font-semibold">{t('repairs.filters.priority')}<select value={priorityFilter} onChange={(event) => setPriorityFilter(event.target.value as typeof priorityFilter)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-white px-2 text-sm dark:border-white/15 dark:bg-zinc-900"><option value="all">{t('repairs.filters.all')}</option>{(['low', 'normal', 'high', 'urgent'] as RepairPriority[]).map((priority) => <option key={priority} value={priority}>{t(`repairs.priority.${priority}`)}</option>)}</select></label>
              <label className="text-xs font-semibold">{t('repairs.filters.due')}<select value={dueFilter} onChange={(event) => setDueFilter(event.target.value as DueFilter)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-white px-2 text-sm dark:border-white/15 dark:bg-zinc-900"><option value="all">{t('repairs.filters.all')}</option><option value="overdue">{t('repairs.filters.overdue')}</option></select></label>
              <label className="text-xs font-semibold">{t('repairs.filters.sync')}<select value={syncFilter} onChange={(event) => setSyncFilter(event.target.value as typeof syncFilter)} className="mt-1 min-h-11 w-full rounded-xl border border-slate-300 bg-white px-2 text-sm dark:border-white/15 dark:bg-zinc-900"><option value="all">{t('repairs.filters.all')}</option>{(['synced', 'queued', 'conflict'] as RepairSyncState[]).map((sync) => <option key={sync} value={sync}>{t(`repairs.sync.${sync === 'queued' ? 'pending' : sync}`)}</option>)}</select></label>
            </div>
          </div>
          <p className="sr-only" aria-live="polite">{t('repairs.a11y.resultsUpdated', { count: filteredRepairs.length })}</p>
          <div className="min-h-0 flex-1 overflow-y-auto p-2">
            {isLoading ? (
              <p className="p-4 text-sm text-slate-600 dark:text-zinc-400">{t('repairs.list.loading')}</p>
            ) : filteredRepairs.length === 0 ? (
              <p className="p-4 text-sm text-slate-600 dark:text-zinc-400">{t('repairs.list.empty')}</p>
            ) : (
              <ul className="space-y-2">
                {filteredRepairs.map((repair) => {
                  const overdue = isRepairOverdue(repair, Date.now())
                  const selected = workspace?.repair.id === repair.id
                  return (
                    <li key={repair.id}>
                      <button type="button" aria-current={selected ? 'true' : undefined} onClick={() => onSelectRepair(repair.id)} className={`min-h-11 w-full rounded-xl border p-3 text-left ${selected ? 'border-transparent bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) [&_span]:text-(--pos-s-sel-fg)' : 'border-transparent '}`}>
                        <span className="flex items-start justify-between gap-2"><span className="font-bold">{shortRepairReference(repair.displayNumber, ...repair.aliases) ?? t('repairs.fields.notRecorded')}</span><RepairStatusPill status={repair.status} syncState={repair.syncState} /></span>
                        <span className="mt-2 flex items-center gap-2 text-sm text-slate-600 dark:text-zinc-400"><Smartphone aria-hidden className="h-4 w-4" />{repair.safeDeviceLabel || t('repairs.fields.notRecorded')}</span>
                        {repair.assignedStaffId !== undefined && (
                          <span className="mt-1 block text-sm">{assigneeLabel(repair.assignedStaffId)}</span>
                        )}
                        {overdue && <span className="mt-2 inline-flex items-center gap-1 text-xs font-bold text-red-600 dark:text-red-300"><AlertTriangle aria-hidden className="h-3.5 w-3.5" />{t('repairs.list.overdue')}</span>}
                      </button>
                    </li>
                  )
                })}
              </ul>
            )}
          </div>
          {pagination && pagination.count > pagination.limit && (
            <nav aria-label={t('repairs.pagination.label')} className="flex items-center justify-between gap-2 border-t border-slate-200 p-3 text-xs dark:border-white/10">
              <button
                type="button"
                disabled={isLoading || pagination.offset === 0}
                onClick={() => onListQueryChangeRef.current?.({
                  status: statusFilter === 'all' ? null : statusFilter,
                  search: repairSearchQuery(search) || null,
                  offset: Math.max(0, pagination.offset - pagination.limit),
                })}
                className="min-h-11 rounded-xl border border-slate-300 px-3 font-semibold disabled:opacity-45 dark:border-white/15"
              >
                {t('repairs.pagination.previous')}
              </button>
              <span>{t('repairs.pagination.summary', {
                start: pagination.offset + 1,
                end: Math.min(pagination.count, pagination.offset + pagination.limit),
                total: pagination.count,
              })}</span>
              <button
                type="button"
                disabled={isLoading || pagination.offset + pagination.limit >= pagination.count}
                onClick={() => onListQueryChangeRef.current?.({
                  status: statusFilter === 'all' ? null : statusFilter,
                  search: repairSearchQuery(search) || null,
                  offset: pagination.offset + pagination.limit,
                })}
                className="min-h-11 rounded-xl border border-slate-300 px-3 font-semibold disabled:opacity-45 dark:border-white/15"
              >
                {t('repairs.pagination.next')}
              </button>
            </nav>
          )}
        </aside>)}

        <div className="grid min-h-0 flex-1 gap-4 grid-rows-[minmax(0,1fr)_auto]">
          {workspace ? (
            <RepairWorkspace
              key={workspace.repair.id}
              guided={guided}
              onLater={onLater}
              assigneeLabel={assigneeLabel(queueAssigneeCurrent
                ? workspaceRow.assignedStaffId
                : workspace.repair.assignedStaffId)}
              workspace={workspace} attachments={attachments} attachmentPolicy={attachmentPolicy} connectivity={connectivity} hasActiveShift={hasActiveShift} currentStaffId={currentStaffId} isMutating={isMutating} onExecuteCommand={onExecuteCommand} onStagePhoto={onStagePhoto} onOpenAttachment={onOpenAttachment} onCatalogSearch={onCatalogSearch} onCatalogBarcodeLookup={onCatalogBarcodeLookup} repairDepositSupported={repairDepositSupported} moneyService={moneyService} onMoneyBusyChange={onMoneyBusyChange} onAuthoritativeRefresh={onAuthoritativeRefresh} onPrintRepair={onPrintRepair} />
          ) : (
            <section className={`${cardClass} flex min-h-52 items-center justify-center p-8 text-center text-sm text-slate-600 dark:text-zinc-400`}>
              {guided ? <button type="button" className="pos-glass-field min-h-11 px-4" onClick={onRefresh}>{isLoading ? t('repairs.list.loading') : t('repairs.refresh')}</button> : t('repairs.list.select')}
            </section>
          )}
          {/* #154: an empty inbox took ~100 px from the workspace on a 1280×800 till. */}
          {conflicts.length > 0 && <RepairConflictInbox conflicts={conflicts} onResolve={onResolveConflict} canResolve={canResolveConflicts} />}
        </div>
      </div>
    </main>
  )
}
