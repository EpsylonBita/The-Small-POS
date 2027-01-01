import { useEffect, useRef, useState, type ReactNode } from 'react'
import { useTranslation } from 'react-i18next'
import { ArrowLeft, ArrowRight, Check, Pencil, Printer, Wrench } from 'lucide-react'
import { repairGuideStep, repairGuideRestricted, repairGuidePhase } from '../../../../../shared/types/repair-guide'
import { repairEstimateState } from '../../../../../shared/types/repair-estimate-state'
import { normalizeUuid } from '../../utils/staffAttribution'
import type { RepairCommand, RepairStatus } from './contracts'
import { evaluateRepairMutationPolicy } from './policy'
import {
  RepairWorkspaceActions, repairCommandFailureKey, type RepairWorkspaceActionsProps,
} from './RepairWorkspaceActions'

interface RepairGuideProps extends Omit<RepairWorkspaceActionsProps, 'tab' | 'guideMode'> {
  assigneeLabel: string
  renderPanel: (tab: 'payments' | 'timeline') => ReactNode
  formatMoney: (value: number, currency: string, language: string, precision?: number) => string
  onPrintRepair?: (kind: 'repair_intake' | 'repair_label') => Promise<void>
}

const phases = ['intake', 'cost', 'decision', 'repair', 'handover'] as const
const control = 'inline-flex items-center justify-center gap-2 rounded-xl px-5 font-semibold disabled:opacity-45'
const primary = `${control} min-h-12 bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)`
const secondary = `${control} min-h-11 border border-(--pos-s-border) text-sm`

function transition(target: RepairStatus, reason: string | null = null): RepairCommand {
  return { command: 'transition_status', payload: { target_status: target, reason, remain_consumed: false } }
}

export function RepairGuide({ assigneeLabel, renderPanel, formatMoney, onPrintRepair, ...actions }: RepairGuideProps) {
  const { t, i18n } = useTranslation()
  const { workspace, connectivity, hasActiveShift, currentStaffId, isBusy, onExecuteCommand } = actions
  const { repair, capabilities } = workspace
  const [error, setError] = useState<string | null>(null)
  const [qualityNote, setQualityNote] = useState('')
  const [savedNote, setSavedNote] = useState('')
  const [revisionOf, setRevisionOf] = useState<string | null>(null)
  const [editingDiagnosis, setEditingDiagnosis] = useState(false)
  const busy = useRef(false)
  const viewport = useRef<HTMLDivElement>(null)
  const quote = repairEstimateState(workspace.estimates, workspace.approvals, Math.max(0,
    ...workspace.timeline.filter(event => event.eventType === 'branch_transferred').map(event => event.aggregateVersion)))
  const next = repairGuideStep(workspace)
  const revising = next === 'approval' && revisionOf !== null && revisionOf === quote.latest?.id
  const costing = next === 'lines' || next === 'estimate' || revising
  const step = costing && editingDiagnosis ? 'diagnosis' : revising ? 'estimate' : next
  const lines = workspace.lines.filter(line => line.partState !== 'reversed')
  const pendingParts = lines.filter(line => line.lineType === 'part' && line.partState === 'planned')
  const activeQuote = step === 'approval' ? quote.latest : quote.accepted
  const money = (amount: number, currency = repair.currency) => formatMoney(amount, currency, i18n.language)
  const staff = normalizeUuid(currentStaffId)
  const assign: RepairCommand = { command: 'assign_repair', payload: { assigned_staff_id: staff ?? null } }
  const can = (command: RepairCommand, permission = capabilities.update) =>
    evaluateRepairMutationPolicy({ command, hasCapability: permission, connectivity, hasActiveShift }).allowed
  const canMove = (target: RepairStatus) => workspace.allowedTransitions.includes(target) && can(transition(target))
  const take = !repair.assignedStaffId && staff && can(assign, capabilities.assign)

  useEffect(() => {
    if (viewport.current) viewport.current.scrollTop = 0
    setError(null)
    if (step !== 'quality_check') {
      setQualityNote('')
      setSavedNote('')
    }
  }, [step])

  // Each command goes through the same scoped executor as the full workspace.
  // A failed command (including a version conflict) stops a multi-action step.
  const perform = async (...commands: RepairCommand[]) => {
    if (isBusy || busy.current) return
    busy.current = true
    setError(null)
    try {
      for (const command of commands) {
        await onExecuteCommand(command)
        if (command.command === 'add_note') setSavedNote(command.payload.note)
      }
    } catch (failure) {
      setError(repairCommandFailureKey(failure))
    } finally {
      busy.current = false
    }
  }
  const move = (target: RepairStatus, label: string, alternate = false) => canMove(target) && (
    <button type="button" className={alternate ? secondary : primary} disabled={isBusy}
      onClick={() => void perform(transition(target))}>
      {t(label)}{!alternate && <ArrowRight aria-hidden size={18} />}
    </button>
  )
  const pricing = step === 'lines' || step === 'estimate'
  const phase = repairGuidePhase[step] - 1
  return (
    <div ref={viewport} className="min-h-0 flex-1 overflow-y-auto" data-testid="repair-guide" data-step={step}>
      <div className={`mx-auto max-w-4xl px-4 sm:px-8 ${pricing ? 'space-y-3 py-4' : 'space-y-5 py-5'}`}>
        {step !== 'closed' && <ol className="flex gap-2 text-sm font-semibold" aria-label={t('repairs.guide.progress')}>
          {phases.map((name, index) => (
            <li key={name} aria-current={index === phase ? 'step' : undefined}
              className="min-w-0 flex-1 space-y-2 text-slate-500 aria-[current=step]:text-slate-950 dark:text-zinc-400 dark:aria-[current=step]:text-white">
              <span className={`block h-1.5 rounded-full ${index <= phase ? 'bg-(--pos-s-sel-bg)' : 'bg-(--pos-s-border)'}`} />
              <span className="flex items-center gap-1">{index < phase ? <Check size={16} aria-hidden /> : index + 1}
                <span className="hidden sm:inline">{t(`repairs.guide.${name}`)}</span>
              </span>
            </li>
          ))}
        </ol>}
        <div className="space-y-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
          <h2 key={step} aria-live="polite" className="pos-enter text-2xl font-bold">{t(`repairs.guide.steps.${step}`)}</h2>
          {pricing && <button type="button" className={secondary} disabled={isBusy} onClick={() => setEditingDiagnosis(true)}>
            <Pencil aria-hidden size={15} />{t('repairs.tabs.diagnosis')}
          </button>}
          </div>
          {repair.title && <p className="break-words text-base font-semibold">{repair.title}</p>}
          {repairGuideRestricted(step, capabilities) && <p role="status" className="text-sm">{t('repairs.guide.restricted')}</p>}
          {(step === 'received' || step === 'diagnosis') && repair.intakeNotes &&
            <p className="whitespace-pre-wrap break-words text-sm">{repair.intakeNotes}</p>}
          {step === 'received' && <p className="text-sm">{assigneeLabel}
            {repair.dueAt && <> · {t('repairs.fields.dueAt')} {new Date(repair.dueAt).toLocaleString(i18n.language, { dateStyle: 'short', timeStyle: 'short' })}</>}
          </p>}
        </div>
        {step === 'received' && <>
          {canMove('diagnosing') && <button type="button" className={primary} disabled={isBusy}
            onClick={() => void perform(...(take ? [assign] : []), transition('diagnosing'))}>
            {t(take ? 'repairs.guide.take' : 'repairs.guide.diagnose')}<ArrowRight aria-hidden size={18} />
          </button>}
          {onPrintRepair && <div className="flex flex-wrap items-center gap-3">
            {(['repair_intake', 'repair_label'] as const).map(kind => (
              <button type="button" key={kind} className={secondary} disabled={connectivity !== 'online' || !hasActiveShift || isBusy}
                onClick={() => void onPrintRepair(kind)}>
                <Printer aria-hidden size={16} />{t(kind === 'repair_intake' ? 'repairs.actions.printIntake' : 'repairs.actions.printLabel')}
              </button>
            ))}
          </div>}
        </>}
        {step === 'diagnosis' && <>
          <RepairWorkspaceActions {...actions} tab="diagnosis" onExecuteCommand={async command => {
            await onExecuteCommand(command)
            setEditingDiagnosis(false)
          }} />
          {editingDiagnosis && <button type="button" className={secondary} onClick={() => setEditingDiagnosis(false)}>
            <ArrowLeft aria-hidden size={16} />{t('common.back')}
          </button>}
        </>}
        {pricing && <>
          <RepairWorkspaceActions {...actions} tab="partsLabour" guideMode="pricing" />
          {lines.length > 0 && <>
            <ul className="divide-y divide-(--pos-s-border) rounded-xl bg-(--pos-s-surface-2) px-4">
              {lines.map(line => <li key={line.id} className="flex justify-between gap-3 py-2 text-sm">
                <span>{line.quantity} × {line.nameSnapshot}</span>
                <span className="shrink-0 tabular-nums">{money(line.quantity * line.unitPriceSnapshot)}</span>
              </li>)}
              <li className="flex items-center justify-between gap-3 py-2 font-semibold">
                {t('repairs.guide.lineSum')}
                <span className="text-xl tabular-nums">{money(lines.reduce((sum, line) => sum + line.quantity * line.unitPriceSnapshot, 0))}</span>
              </li>
            </ul>
            <RepairWorkspaceActions {...actions} tab="estimateApproval" guideMode="pricing" />
          </>}
          {revising && <button type="button" className={secondary} disabled={isBusy} onClick={() => setRevisionOf(null)}>
            <ArrowLeft aria-hidden size={16} />{t('repairs.guide.steps.approval')}
          </button>}
        </>}
        {activeQuote && !pricing && step !== 'diagnosis' && step !== 'received' && (
          <div className="space-y-2 rounded-xl bg-(--pos-s-surface-2) p-4">
            <div className="flex items-center justify-between gap-3 font-semibold">
              <span>{t('repairs.guide.quote', { version: activeQuote.version })}</span>
              <span className="text-2xl tabular-nums">{money(activeQuote.totalAmount, activeQuote.currency)}</span>
            </div>
            {step === 'approval' && <>
              {workspace.estimateLines.filter(line => line.estimateId === activeQuote.id).map(line => (
                <div key={line.id} className="flex justify-between gap-2 text-sm">
                  <span>{line.quantity} × {line.description}</span>
                  <span className="shrink-0 tabular-nums">{money(line.totalAmount, activeQuote.currency)}</span>
                </div>
              ))}
              {activeQuote.note && <p className="whitespace-pre-wrap break-words text-sm">{activeQuote.note}</p>}
              {activeQuote.validUntil && <p className="text-sm">{t('repairs.actions.validUntil')} {new Date(activeQuote.validUntil).toLocaleString(i18n.language)}</p>}
            </>}
          </div>
        )}
        {step === 'approval' && <>
          <RepairWorkspaceActions {...actions} tab="estimateApproval" guideMode="decision" />
          {quote.latest && capabilities.update && <button type="button" disabled={isBusy} className={secondary}
            onClick={() => setRevisionOf(quote.latest?.id ?? null)}>
            <Pencil aria-hidden size={16} />{t('repairs.guide.revise')}
          </button>}
        </>}
        {(step === 'approved' || step === 'waiting_parts') && <div className="flex flex-wrap items-center gap-3">
          {move('repairing', step === 'approved' ? 'repairs.guide.start' : 'repairs.guide.resume')}
          {move('waiting_parts', 'repairs.status.waiting_parts', true)}
        </div>}
        {step === 'consume' && <>
          {pendingParts.map(line => {
            const command: RepairCommand = line.retailProductId
              ? { command: 'consume_repair_part', payload: { line_id: line.id } }
              : { command: 'consume_nonstock_part', payload: { line_id: line.id } }
            return <div key={line.id} className="flex flex-wrap items-center justify-between gap-3">
              <span>{line.quantity} × {line.nameSnapshot}</span>
              <button type="button" className={primary} disabled={isBusy || !can(command, capabilities.consumeParts)}
                onClick={() => void perform(command)}>
                <Wrench aria-hidden size={16} />{t('repairs.actions.consumePart')}
              </button>
            </div>
          })}
          {connectivity !== 'online' && <p role="status">{t('repairs.messages.onlineActionRequired')}</p>}
          {move('waiting_parts', 'repairs.status.waiting_parts', true)}
        </>}
        {step === 'repairing' && <div className="flex flex-wrap items-center gap-3">
          {move('quality_check', 'repairs.guide.check')}
          {move('waiting_parts', 'repairs.status.waiting_parts', true)}
        </div>}
        {step === 'quality_check' && <>
          <label className="block space-y-2 font-semibold">
            <span>{t('repairs.guide.result')}</span>
            <textarea className="pos-glass-field block w-full p-3 font-normal" rows={3} maxLength={5000} value={qualityNote}
              disabled={isBusy} onChange={event => setQualityNote(event.target.value)} />
          </label>
          <div className="flex flex-wrap items-center gap-3">
            {canMove('ready') && <button type="button" className={primary} disabled={isBusy} onClick={() => {
              const note = qualityNote.trim()
              const commands: RepairCommand[] = []
              if (note && note !== savedNote) commands.push({ command: 'add_note', payload: { note, visibility: 'internal' } })
              void perform(...commands, transition('ready'))
            }}>
              <Check aria-hidden size={18} />{t('repairs.guide.ready')}
            </button>}
            {canMove('repairing') && <button type="button" className={secondary} disabled={isBusy || !qualityNote.trim()}
              onClick={() => void perform(transition('repairing', qualityNote.trim()))}>
              <ArrowLeft aria-hidden size={16} />{t('repairs.guide.rework')}
            </button>}
          </div>
        </>}
        {step === 'payments' && renderPanel('payments')}
        {step === 'closed' && renderPanel('timeline')}
        {error && <p role="alert" className="rounded-xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-3 text-sm">{t(error)}</p>}
      </div>
    </div>
  )
}
