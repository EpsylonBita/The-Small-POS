import React, { useEffect, useRef, useState } from 'react'
import { ArrowRight, Ban, Eraser, Eye, Pencil } from 'lucide-react'
import { useTranslation } from 'react-i18next'
import { repairLane, type RepairCardRow } from '../../../../../shared/types/repair-board'
import { ActionDrop, SelectionDrops, getButtonStyles } from '../../components/BulkActionsBar'
import { LiquidGlassModal } from '../../components/ui/pos-glass-components'
import type { RepairCommand, RepairWorkspaceSnapshot } from './contracts'
import { evaluateRepairMutationPolicy, type RepairConnectivity } from './policy'
import { createSecureRepairId } from './secure-id'
import { repairStore } from './store'
import { dashboardRepairSession } from './useDashboardRepairs'

type Panel = 'view' | 'correct' | 'cancel'

export function RepairOrderActions({ row, scopeToken, connectivity, activeShift, onClear, onChanged }: {
  row: RepairCardRow
  scopeToken: string
  connectivity: RepairConnectivity
  activeShift: boolean
  onClear: () => void
  onChanged: () => void
}) {
  const { t } = useTranslation()
  const [panel, setPanel] = useState<Panel | null>(null)
  const [workspace, setWorkspace] = useState<RepairWorkspaceSnapshot | null>(null)
  const [text, setText] = useState('')
  const [confirmed, setConfirmed] = useState(false)
  const [failed, setFailed] = useState(false)
  const [busy, setBusy] = useState(false)
  const saving = useRef(false)
  const session = dashboardRepairSession()
  const active = repairLane(row.status) === 'orders'

  useEffect(() => {
    let current = true
    const store = repairStore.getState()
    store.selectRepair(row.id)
    void store.loadWorkspace(row.id).then(loaded => {
      if (!current || !session || dashboardRepairSession() !== session) return
      const value = repairStore.getState().workspace
      if (!loaded || !value?.capabilities.read || value.scopeToken !== scopeToken || value.repair.id !== row.id) {
        setFailed(true)
        return
      }
      setWorkspace(value)
    }).catch(() => { if (current) setFailed(true) })
    return () => {
      current = false
      const state = repairStore.getState()
      if (state.selectedRepairId === row.id && state.epoch === store.epoch) state.selectRepair(null)
    }
  }, [row.id, scopeToken, session])

  const open = (next: Panel | null) => {
    if (saving.current) return
    setText('')
    setConfirmed(false)
    if (workspace) setFailed(false)
    setPanel(next)
  }
  const continueRepair = () => window.dispatchEvent(new CustomEvent('pos:navigate-view', {
    detail: { view: 'repairs', repairId: row.id },
  }))

  const repair = workspace?.repair
  const correction: RepairCommand = {
    command: 'add_note',
    payload: { note: t('repairs.intake.correction') + '\n' + text.trim(), visibility: 'internal' },
  }
  const cancel: RepairCommand = {
    command: 'transition_status',
    payload: { target_status: 'cancelled', reason: text.trim(), remain_consumed: false },
  }
  const allowed = (command: RepairCommand, capability?: boolean) => !!workspace && active &&
    !workspace.needsRefetch && workspace.syncState === 'synced' &&
    workspace.repair.version === row.version && workspace.repair.status === row.status &&
    evaluateRepairMutationPolicy({ command, connectivity, hasCapability: capability, hasActiveShift: activeShift }).allowed
  const canCorrect = (repair?.status === 'received' || repair?.status === 'diagnosing') &&
    allowed(correction, workspace?.capabilities.update)
  const canCancel = workspace?.allowedTransitions.includes('cancelled') &&
    !workspace.lines.some(line => line.partState === 'consumed') && allowed(cancel, workspace.capabilities.cancel)
  const canSubmit = text.trim().length > 0 && (panel === 'correct' ? canCorrect : panel === 'cancel' && canCancel && confirmed)
  const submit = async () => {
    if (saving.current || !canSubmit || !repair) return
    const state = repairStore.getState()
    const operationId = createSecureRepairId()
    if (!operationId || !session || dashboardRepairSession() !== session || state.scopeToken !== scopeToken ||
      state.selectedRepairId !== row.id || state.workspace !== workspace) {
      setFailed(true)
      return
    }
    saving.current = true
    setBusy(true)
    setFailed(false)
    try {
      const result = await state.executeCommand({
        command: panel === 'cancel' ? cancel : correction,
        expectedVersion: repair.version, repairId: row.id, operationId, occurredAt: new Date().toISOString(),
      })
      if (session !== dashboardRepairSession()) return
      if (result?.kind !== 'applied' || result.repairId !== row.id) {
        setFailed(true)
        return
      }
      onChanged()
      onClear()
    } catch {
      setFailed(true)
    } finally {
      setBusy(false)
      saving.current = false
    }
  }

  const heading = panel === 'cancel' ? t('repairs.intake.cancelTicket')
    : panel === 'correct' ? t('repairs.intake.correction') : t('repairs.guide.repair')
  return <>
    <div style={{ container: 'order-actions / inline-size' }}>
      <SelectionDrops count={1}>
        <ActionDrop className={getButtonStyles('info')} onClick={() => open('view')}>
          <Eye aria-hidden />{t('bulkActions.view')}
        </ActionDrop>
        {active && <ActionDrop className={getButtonStyles('success')} onClick={continueRepair}>
          <ArrowRight aria-hidden />{t('common.continue')}
        </ActionDrop>}
        {canCorrect && <ActionDrop className={getButtonStyles('warning')} onClick={() => open('correct')}>
          <Pencil aria-hidden />{t('repairs.intake.correct')}
        </ActionDrop>}
        {canCancel && <ActionDrop className={getButtonStyles('danger')} onClick={() => open('cancel')}>
          <Ban aria-hidden />{t('bulkActions.cancel')}
        </ActionDrop>}
        <ActionDrop className={getButtonStyles('neutral')} onClick={onClear}>
          <Eraser aria-hidden />{t('bulkActions.clear')}
        </ActionDrop>
      </SelectionDrops>
    </div>
    <LiquidGlassModal isOpen={panel !== null} onClose={() => open(null)} closeDisabled={busy}
      title={[heading, row.reference].filter(Boolean).join(' ')} size="sm">
      <div className="space-y-4 liquid-glass-modal-text">
        {!workspace && !failed && <p role="status">{t('common.loading')}</p>}
        {failed && <p role="alert">{t(workspace ? 'repairs.messages.commandFailed' : 'repairs.messages.loadFailed')}</p>}
        {workspace && repair && <>
          <div className="pos-glass-form-card space-y-1 p-3! wrap-anywhere">
            <p className="font-semibold">{workspace.customer?.displayName || t('repairs.fields.anonymous')}</p>
            <p>{[workspace.device?.deviceType, workspace.device?.label || workspace.device?.model || row.device,
              workspace.device?.color, workspace.device?.serialMasked, workspace.device?.imeiMasked].filter(Boolean).join(' · ')}</p>
            <p>{repair.title}</p>
            <p className="font-semibold">{t('repairs.status.' + repair.status)}</p>
          </div>
          {panel === 'view' && <dl className="space-y-2">
            {[
              [t('repairs.fields.intakeNotes'), repair.intakeNotes],
              [t('repairs.fields.diagnosis'), repair.diagnosis],
              [t('repairs.filters.priority'), t('repairs.priority.' + repair.priority)],
              [t('repairs.fields.dueAt'), repair.dueAt && new Date(repair.dueAt).toLocaleString()],
            ].map(([label, value]) => value && <div key={label}>
              <dt className="text-xs font-semibold liquid-glass-modal-text-muted">{label}</dt>
              <dd className="whitespace-pre-wrap wrap-anywhere">{value}</dd>
            </div>)}
          </dl>}
        </>}
        {panel === 'view' ? <button type="button" className="liquid-glass-modal-button pos-modal-primary min-h-12 w-full font-semibold" onClick={continueRepair}>
          {t(active ? 'common.continue' : 'repairs.guide.steps.closed')}
        </button> : <fieldset disabled={busy} className="space-y-3">
          {panel === 'correct' && <p className="text-sm liquid-glass-modal-text-muted">{t('repairs.intake.correctionInfo')}</p>}
          <label className="block font-semibold">
            {panel === 'cancel' ? t('repairs.intake.cancelReason') : t('repairs.intake.correct')}
            <textarea autoFocus rows={3} maxLength={panel === 'cancel' ? 1000 : 4800} value={text}
              onChange={event => { setText(event.target.value); setConfirmed(false) }}
              className="pos-glass-field mt-2 w-full p-3" />
          </label>
          {panel === 'cancel' && <>
            <label className="flex min-h-11 items-center gap-2 font-semibold">
              <input type="checkbox" checked={confirmed} onChange={event => setConfirmed(event.target.checked)} />
              {t('repairs.intake.confirmCancel')}
            </label>
          </>}
          <button type="button" disabled={!canSubmit || busy} onClick={() => void submit()}
            className={getButtonStyles(panel === 'cancel' ? 'danger' : 'success') + ' w-full disabled:opacity-50'}>
            {panel === 'cancel' ? t('repairs.intake.cancelTicket') : t('repairs.actions.addNote')}
          </button>
        </fieldset>}
      </div>
    </LiquidGlassModal>
  </>
}
