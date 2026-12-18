import { type ReactElement, useEffect, useRef, useState, useSyncExternalStore } from 'react'
import { Phone, TriangleAlert } from 'lucide-react'
import { useTranslation } from 'react-i18next'
import { getBridge, offEvent, onEvent } from '../../../lib'
import { useCashierOperationsLocked } from '../../contexts/cashier-gate-context'
import { useShift } from '../../contexts/shift-context'
import { getSecureSessionSync } from '../../lib/secure-session-cache'
import {
  AiReceptionistInbox, receptionistBindingSchema, receptionistMessageIsFromToday, receptionistMessages,
  receptionistNewCount, type InboxState, type ReceptionistBinding, type ReceptionistMessage,
} from '../../services/AiReceptionistInbox'
import {
  currentAiReceptionistAssignment, revokeAiReceptionist, useAiReceptionistAssignment,
} from '../../services/store-acquisitions'
import { getCachedTerminalCredentials } from '../../services/terminal-credentials'
import { navigateToCallerIdCustomerSearch, normalizeCallerIdSearchPhone } from '../../services/caller-id-customer-search'
import { openOrderNotice } from '../../services/OrderSyncNoticeStore'
import { LiquidGlassModal } from '../ui/pos-glass-components'

const inbox = new AiReceptionistInbox({
  assigned: token => currentAiReceptionistAssignment() === token,
  revoke: revokeAiReceptionist,
  now: () => new Date(),
  load: token => getBridge().invoke('ai_receptionist_state', { token }),
  save: (token, snapshot) => getBridge().invoke('ai_receptionist_state', { token, snapshot }),
  request: (token, path, method, credential) => getBridge().invoke('ai_receptionist_request', {
    token, path, method,
    ...(credential ? { staffId: credential.staffId } : {}),
    ...(credential?.sessionId ? { headers: { 'x-staff-session-id': credential.sessionId } } : {}),
  }),
})

const sessionUuid = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/i
const buttonClass = 'pos-solid-btn pos-solid-btn--sm pos-solid-btn--wrap'
const languages = new Set(['el', 'en', 'de', 'fr', 'it', 'sq'])

function useInbox(): InboxState {
  return useSyncExternalStore(inbox.subscribe, inbox.getSnapshot)
}

export function AiReceptionistHeaderEntry(): ReactElement | null {
  const state = useInbox()
  const locked = useCashierOperationsLocked()
  const { t } = useTranslation()
  const session = useAiReceptionistAssignment()
  if (locked || !session || state.binding?.mark?.token !== session || state.mark !== 'active') return null
  return (
    <button type="button" className={`pos-choice shrink-0 self-end ${state.open ? 'is-selected' : ''}`}
      aria-haspopup="dialog" aria-expanded={state.open} onClick={inbox.open}>
      <Phone size={18} aria-hidden="true" />
      {state.snapshot ? t('aiReceptionist.headerCount', { count: receptionistNewCount(state) }) : t('aiReceptionist.title')}
    </button>
  )
}

type RowError = 'offline' | 'signIn' | 'unavailableMessage' | 'handleError' | 'unavailableOrder'
type RowAction = (message: ReceptionistMessage) => Promise<RowError | null>

function languageBase(value: string | null | undefined): string | undefined {
  return value?.trim().toLowerCase().split(/[-_]/)[0]
}

function MessageRow({
  message, timestamp, defaultLanguage, find, openOrder, handle,
}: {
  message: ReceptionistMessage
  timestamp: string
  defaultLanguage?: string
  find: (phone: string) => void
  openOrder: RowAction
  handle: RowAction
}): ReactElement {
  const { t } = useTranslation()
  const [busy, setBusy] = useState<'order' | 'handle' | null>(null)
  const [error, setError] = useState<RowError | null>(null)
  const working = useRef(false)
  const phone = message.callback_number?.trim()
  const urgent = message.urgency === 'urgent'
  const handled = message.status === 'handled'
  const language = languageBase(message.language)
  const foreignLanguage = language && language !== defaultLanguage ? language : null

  const run = async (action: 'order' | 'handle'): Promise<void> => {
    if (working.current) return
    working.current = true
    setBusy(action)
    setError(null)
    try {
      setError(await (action === 'order' ? openOrder(message) : handle(message)))
    } catch {
      setError(action === 'order' ? 'unavailableOrder' : 'handleError')
    } finally {
      working.current = false
      setBusy(null)
    }
  }

  return (
    <li className="space-y-1 border-b border-(--pos-s-border) py-3 last:border-0">
      <div className="font-semibold">{message.caller_name?.trim() || t('aiReceptionist.unknownCaller')}</div>
      {/* A word appears only when it says something: no «general» kind, no «routine» urgency. */}
      <div className="text-(--pos-s-muted)">
        <time dateTime={message.created_at}>{timestamp}</time>
        {message.kind !== 'general' && <> · {t(`aiReceptionist.kind.${message.kind}`)}</>}
      </div>
      {(urgent || handled || foreignLanguage) && (
        <div className="flex flex-wrap items-center gap-2">
          {urgent && <TriangleAlert size={16} aria-hidden="true" />}
          {urgent && <span className="text-(--pos-s-warn)">{t('aiReceptionist.urgent')}</span>}
          {handled && <span className="text-(--pos-s-ok)">{t('aiReceptionist.handled')}</span>}
          {foreignLanguage && (
            <span className="text-(--pos-s-muted)">
              {languages.has(foreignLanguage) ? t(`aiReceptionist.language.${foreignLanguage}`) : foreignLanguage}
            </span>
          )}
        </div>
      )}
      <div className="wrap-anywhere">{phone || t('aiReceptionist.noNumber')}</div>
      <div className="whitespace-pre-wrap wrap-anywhere">{message.reason?.trim() || t('aiReceptionist.noReason')}</div>
      {error && <p role="status" className="text-(--pos-s-bad)">{t(`aiReceptionist.${error}`)}</p>}
      <div className="flex flex-wrap gap-2 pt-2">
        {phone && normalizeCallerIdSearchPhone(phone) && (
          <button type="button" className={buttonClass} disabled={!!busy} onClick={() => find(phone)}>
            {t('aiReceptionist.findCustomer')}
          </button>
        )}
        {message.related_order_id && (
          <button type="button" className={buttonClass} disabled={!!busy} onClick={() => void run('order')}>
            {t(busy === 'order' ? 'aiReceptionist.openingOrder' : 'aiReceptionist.openOrder')}
          </button>
        )}
        {!handled && (
          <button type="button" className={buttonClass} disabled={!!busy} onClick={() => void run('handle')}>
            {t(busy === 'handle' ? 'aiReceptionist.handling'
              : error && error !== 'unavailableOrder' ? 'aiReceptionist.retryHandle' : 'aiReceptionist.markHandled')}
          </button>
        )}
      </div>
    </li>
  )
}

function useReceptionistTransport(session: string | null, active: boolean): void {
  useEffect(() => {
    if (!session) return
    const currentSession = (): boolean => session === currentAiReceptionistAssignment()
    let disposed = false
    let generation = 0
    const read = async (): Promise<void> => {
      if (!currentSession()) return
      const current = ++generation
      try {
        const reply: unknown = await getBridge().invoke('ai_receptionist_state')
        if (disposed || current !== generation || !currentSession()) return
        const result = receptionistBindingSchema.nullable().safeParse(reply)
        const binding = result.success ? result.data : null
        const identity = getCachedTerminalCredentials()
        if (!binding?.mark?.active || binding.mark.token !== session || binding.organizationId !== identity.organizationId ||
            binding.branchId !== identity.branchId || binding.terminalId !== identity.terminalId) {
          inbox.observe(null)
          revokeAiReceptionist()
          return
        }
        inbox.observe(binding)
      } catch { /* The previous observation still applies. */ }
    }
    const pairingChanged = (): void => {
      ++generation
      inbox.observe(null)
      if (currentSession()) revokeAiReceptionist()
    }
    const configChanged = (next?: {
      organization_id?: string | null
      branch_id?: string | null
      terminal_id?: string | null
    }): void => {
      const current = inbox.getSnapshot().binding ?? getCachedTerminalCredentials()
      if (next && (
        (next.organization_id !== undefined && next.organization_id !== current.organizationId) ||
        (next.branch_id !== undefined && next.branch_id !== current.branchId) ||
        (next.terminal_id !== undefined && next.terminal_id !== current.terminalId)
      )) return pairingChanged()
      void read()
    }
    const recheck = (): void => {
      inbox.checkDay()
      void read()
    }
    const network = (value: { isOnline?: boolean }): void => {
      if (typeof value?.isOnline === 'boolean') inbox.setOffline(!value.isOnline || !navigator.onLine)
    }
    const online = (): void => {
      inbox.setOffline(false)
      recheck()
    }
    const offline = (): void => inbox.setOffline(true)
    onEvent('ai-receptionist-updated', read)
    onEvent('terminal-credentials-updated', pairingChanged)
    onEvent('terminal-config-updated', configChanged)
    onEvent('terminal-settings-updated', read)
    onEvent('network:status', network)
    window.addEventListener('focus', recheck)
    window.addEventListener('online', online)
    window.addEventListener('offline', offline)
    document.addEventListener('visibilitychange', recheck)
    inbox.setOffline(!navigator.onLine)
    void read()
    return () => {
      disposed = true
      inbox.observe(null)
      offEvent('ai-receptionist-updated', read)
      offEvent('terminal-credentials-updated', pairingChanged)
      offEvent('terminal-config-updated', configChanged)
      offEvent('terminal-settings-updated', read)
      offEvent('network:status', network)
      window.removeEventListener('focus', recheck)
      window.removeEventListener('online', online)
      window.removeEventListener('offline', offline)
      document.removeEventListener('visibilitychange', recheck)
    }
  }, [session])
  useEffect(() => {
    if (!session || !active) return
    const timer = window.setInterval(inbox.checkDay, 30_000)
    return () => window.clearInterval(timer)
  }, [session, active])
}

function staffSession(
  staff: ReturnType<typeof useShift>['staff'],
  binding: ReceptionistBinding,
): { staffId: string; sessionId: string | null } | null {
  if (!staff || staff.organizationId !== binding.organizationId ||
    staff.branchId !== binding.branchId || staff.terminalId !== binding.terminalId) return null
  const actor = (staff.databaseStaffId || staff.staffId).trim().toLowerCase()
  if (!sessionUuid.test(actor)) return null
  const session = getSecureSessionSync()
  const sessionActor = (session?.databaseStaffId || session?.staffId)?.trim().toLowerCase()
  const sessionId = session?.sessionId
  const sameActor = session !== null && sessionActor === actor && session.organizationId === binding.organizationId &&
    session.branchId === binding.branchId && session.terminalId === binding.terminalId
  return {
    staffId: actor,
    sessionId: sameActor && sessionId && sessionId.toLowerCase() !== actor && sessionUuid.test(sessionId)
      ? sessionId : null,
  }
}

export function AiReceptionistInboxHost({ enabled }: { enabled: boolean }): ReactElement | null {
  const state = useInbox()
  const locked = useCashierOperationsLocked()
  const { staff, activeShift } = useShift()
  const { t, i18n } = useTranslation()
  const binding = state.binding
  const token = binding?.mark?.token
  const assignment = useAiReceptionistAssignment()
  const session = enabled ? assignment : null
  const visible = session !== null && session === token && !locked && state.mark === 'active'
  const actor = JSON.stringify([staff?.staffId, staff?.databaseStaffId, staff?.organizationId,
    staff?.branchId, staff?.terminalId, activeShift?.id])
  const previousActor = useRef(actor)
  const presented = visible && state.open && previousActor.current === actor
  const panel = useRef<string | null>(null)
  const panelKey = presented && token ? `${token}:${state.epoch}:${state.opening}:${actor}` : null
  panel.current = panelKey
  const [notice, setNotice] = useState<{ token: string; count: number } | null>(null)

  useReceptionistTransport(session, state.mark === 'active')
  useEffect(() => {
    if (!visible || previousActor.current !== actor) inbox.close()
    previousActor.current = actor
  }, [visible, actor])
  useEffect(() => {
    if (!visible || !token) {
      setNotice(null)
    } else if (state.noticeIds.length) {
      const count = inbox.takeNotice()
      if (count) setNotice({ token, count })
    }
  }, [visible, token, state.noticeIds])
  useEffect(() => {
    if (!notice) return
    const timer = window.setTimeout(() => setNotice(null), 6000)
    return () => window.clearTimeout(timer)
  }, [notice])

  const canAct = (): boolean => !!token && panelKey !== null && panel.current === panelKey &&
    inbox.isActive(token, state.epoch) && inbox.getSnapshot().open
  const close = (): void => {
    panel.current = null
    inbox.close()
  }
  const find = (phone: string): void => {
    if (!canAct()) return
    close()
    navigateToCallerIdCustomerSearch(phone)
  }
  const openOrder: RowAction = async message => {
    if (!message.related_order_id || !canAct()) return null
    const order = await getBridge().orders.getById(message.related_order_id).catch(() => null) as
      { id?: string; branchId?: string; branch_id?: string } | null
    if (!canAct()) return null
    if (!order?.id || (order.branchId ?? order.branch_id) !== binding?.branchId) return 'unavailableOrder'
    close()
    openOrderNotice(order.id)
    return null
  }
  const handle: RowAction = async message => {
    if (!token || !binding || !canAct()) return null
    const result = await inbox.markHandled(token, state.epoch, message.id, staffSession(staff, binding))
    return result === 'handled' || result === 'discarded' ? null : result
  }

  if (!visible) return null
  const timeZone = binding?.timeZone ?? undefined
  const format = presented ? new Intl.DateTimeFormat(i18n.language, {
    timeZone, hour: '2-digit', minute: '2-digit', hourCycle: 'h23',
  }) : null
  const formatDay = presented ? new Intl.DateTimeFormat(i18n.language, {
    // The day and the short month name read the same in every language («23 Νοε»).
    timeZone, day: 'numeric', month: 'short',
  }) : null
  // An open message stays in the list for up to seven days: a row from an
  // earlier day names that day, so its hour is not read as today's.
  const rowTime = (message: ReceptionistMessage): string => {
    const taken = new Date(message.created_at)
    const time = format?.format(taken) ?? ''
    return receptionistMessageIsFromToday(message, state.day, binding?.timeZone)
      ? time : `${formatDay?.format(taken) ?? ''} · ${time}`
  }
  const messages = presented ? receptionistMessages(state) : []

  return (
    <>
      {notice && notice.token === token && (
        <div className="pointer-events-none fixed top-4 left-1/2 z-40 -translate-x-1/2 rounded-xl
          border border-(--pos-s-border) bg-(--pos-s-surface) px-4 py-3 text-(--pos-s-fg) shadow-md" role="status">
          {t('aiReceptionist.notice', { count: notice.count })}
        </div>
      )}
      {presented && (
        <LiquidGlassModal isOpen onClose={close} title={t('aiReceptionist.title')} size="lg">
          {state.stale && (!state.loading || state.snapshot) && (
            <div className="flex flex-wrap items-center gap-2">
              <p className="text-(--pos-s-warn)" role="status">{t(state.snapshot ? 'aiReceptionist.stale' : 'aiReceptionist.loadError')}</p>
              {!state.offline && !state.loading && (
                <button type="button" className={buttonClass} onClick={() => void inbox.refresh()}>{t('aiReceptionist.retry')}</button>
              )}
            </div>
          )}
          {state.loading && !state.snapshot && <p role="status">{t('aiReceptionist.loading')}</p>}
          {!state.stale && !messages.length && <p>{t('aiReceptionist.empty')}</p>}
          <ul>
            {messages.map(message => (
              <MessageRow key={message.id} message={message} timestamp={rowTime(message)}
                defaultLanguage={languageBase(binding?.language)} find={find} openOrder={openOrder} handle={handle} />
            ))}
          </ul>
        </LiquidGlassModal>
      )}
    </>
  )
}
