import { useCallback, useEffect, useMemo, useRef, useState } from 'react'
import { RefreshCw } from 'lucide-react'
import { useTranslation } from 'react-i18next'
import type { CustomerMessagingPosWorkspace } from '../../../shared/types/customer-messaging'
import { openExternalUrl } from '../../utils/external-url'
import { useCustomerMessagingAssignment } from '../../services/store-acquisitions'
import {
  CustomerMessagingPreferencePicker,
  type CustomerMessagingPreferenceSelection,
} from './CustomerMessagingPreferencePicker'
import type { CustomerMessagingService } from './service'
import { messagingRefusalText } from './contracts'
import { useCustomerMessagingService } from './useCustomerMessagingService'
import { CustomerMessagingInterests } from './CustomerMessagingInterests'

interface CustomerMessagingPanelProps {
  customerId: string | null
  repairId?: string
  repairVersion?: number
  ready?: boolean
  repairNumber?: string
  customerName?: string
  deviceLabel?: string
  online: boolean
}

const safeProviderLink = /^https:\/\/t\.me\/[A-Za-z0-9_?=&-]{1,900}$/

export function CustomerMessagingPanel(props: CustomerMessagingPanelProps) {
  const { service, actorKey } = useCustomerMessagingService()
  const assignment = useCustomerMessagingAssignment()
  if (assignment === null) return null
  return <MessagingWorkspace key={`${assignment}:${props.customerId}:${props.repairId}:${actorKey}:${props.online}`} {...props} service={service} />
}

function MessagingWorkspace(props: CustomerMessagingPanelProps & { service: CustomerMessagingService }) {
  const { t, i18n } = useTranslation()
  const service = props.service
  const dates = useMemo(() => new Intl.DateTimeFormat(i18n?.language, {
    dateStyle: 'medium', timeStyle: 'short',
  }), [i18n?.language])
  const [workspace, setWorkspace] = useState<CustomerMessagingPosWorkspace | null>(null)
  const [busy, setBusy] = useState(false)
  const [notice, setNotice] = useState<string | null>(null)
  const [loading, setLoading] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)
  const [replayStatus, setReplayStatus] = useState<string | null>(null)
  const retryOperationKeys = useRef<Record<string, string>>({})
  const loadRequest = useRef(0)
  const operationInFlight = useRef(false)
  const activeCustomerId = useRef(props.customerId)
  activeCustomerId.current = props.customerId

  const activeWorkspace = workspace?.customerId === props.customerId ? workspace : null

  const beginOperation = () => {
    if (operationInFlight.current) return false
    operationInFlight.current = true
    setBusy(true)
    return true
  }

  const endOperation = () => {
    operationInFlight.current = false
    setBusy(false)
  }

  const staffRefused = useCallback((error: unknown) => {
    const text = messagingRefusalText(error)
    if (!text) return false
    loadRequest.current += 1
    setLoading(false)
    setWorkspace(null)
    setNotice(null)
    setLoadError(text)
    return true
  }, [])

  const load = useCallback(async (before?: string) => {
    const customerId = props.customerId
    const requestId = ++loadRequest.current
    if (!customerId || !props.online) {
      setWorkspace(null)
      return
    }
    setLoading(true)
    setLoadError(null)
    try {
      const nextWorkspace = before ? await service.history(customerId, before) : await service.history(customerId)
      if (
        loadRequest.current === requestId
        && activeCustomerId.current === customerId
        && nextWorkspace.customerId === customerId
      ) {
        setWorkspace(previous => before && previous ? {
          ...nextWorkspace, messages: [...previous.messages, ...nextWorkspace.messages],
        } : nextWorkspace)
      }
    } catch (error) {
      if (loadRequest.current === requestId && activeCustomerId.current === customerId) {
        setWorkspace(null)
        setLoadError(messagingRefusalText(error) ?? 'customerMessaging.unavailable')
      }
    } finally {
      if (loadRequest.current === requestId) setLoading(false)
    }
  }, [props.customerId, props.online, service])

  useEffect(() => {
    activeCustomerId.current = props.customerId
    retryOperationKeys.current = {}
    setWorkspace(current => current?.customerId === props.customerId ? current : null)
    void load()
    return () => {
      activeCustomerId.current = null
      loadRequest.current += 1
    }
  }, [load, props.customerId])

  const send = async () => {
    const customerId = props.customerId
    if (!props.ready || !props.repairId || !props.repairVersion || activeWorkspace?.preference.decision !== 'allow') return
    if (!customerId || !activeWorkspace?.permissions.send || activeWorkspace.operationalLocked || !props.online || !beginOperation()) return
    try {
      const result = await service.send({
        customerId,
        repairId: props.repairId,
        repairVersion: props.repairVersion,
        idempotencyKey: `repair-ready:${props.repairId}:v${props.repairVersion}`,
      })
      if (activeCustomerId.current === customerId) {
        setNotice(result.idempotentReplay ? 'customerMessaging.replay'
          : result.status === 'queued' ? 'customerMessaging.queued' : `customerMessaging.status.${result.status}`)
        setReplayStatus(result.status)
        await load()
      }
    } catch (error) {
      if (activeCustomerId.current === customerId && !staffRefused(error)) setNotice('customerMessaging.sendFailed')
    } finally { endOperation() }
  }

  const retry = async (messageId: string) => {
    const customerId = props.customerId
    if (!customerId || !activeWorkspace?.permissions.retry || activeWorkspace.operationalLocked || !props.online || !beginOperation()) return
    try {
      const operationKey = retryOperationKeys.current[messageId] ?? globalThis.crypto.randomUUID()
      retryOperationKeys.current[messageId] = operationKey
      const result = await service.retry({ messageId, idempotencyKey: operationKey })
      delete retryOperationKeys.current[messageId]
      if (activeCustomerId.current === customerId) {
        setNotice(result.idempotentReplay ? 'customerMessaging.replay' : 'customerMessaging.queued')
        setReplayStatus(result.status)
        await load()
      }
    } catch (error) {
      if (activeCustomerId.current === customerId && !staffRefused(error)) setNotice('customerMessaging.retryFailed')
    } finally { endOperation() }
  }

  const link = async (connectionId: string) => {
    const customerId = props.customerId
    if (!customerId || !activeWorkspace?.permissions.link || activeWorkspace.operationalLocked || !props.online || !beginOperation()) return
    try {
      const result = await service.link({ customerId, connectionId, expiresInSeconds: 600 })
      if (activeCustomerId.current !== customerId) return
      if (!safeProviderLink.test(result.deepLink) || !await openExternalUrl(result.deepLink)) throw new Error('LINK_REJECTED')
      if (activeCustomerId.current === customerId) setNotice('customerMessaging.linkOpened')
    } catch (error) {
      if (activeCustomerId.current === customerId && !staffRefused(error)) setNotice('customerMessaging.linkFailed')
    } finally { endOperation() }
  }

  const preference = async (input: CustomerMessagingPreferenceSelection) => {
    const customerId = props.customerId
    if (!customerId || !activeWorkspace?.permissions.link || activeWorkspace.operationalLocked || !props.online || !beginOperation()) return
    try {
      await service.preference({ customerId, ...input })
      if (activeCustomerId.current === customerId) {
        setNotice('customerMessaging.preferenceSaved')
        await load()
      }
    } catch (error) {
      if (activeCustomerId.current === customerId && !staffRefused(error)) setNotice('customerMessaging.preferenceFailed')
    } finally { endOperation() }
  }

  if (!props.customerId) return <p className="text-sm text-slate-600 dark:text-zinc-400">{t('customerMessaging.customerRequired')}</p>
  if (!props.online) return <p role="status" className="text-sm text-(--pos-s-muted)">{t('customerMessaging.onlineOnly')}</p>

  return (
    <section className="space-y-3" aria-label={t('customerMessaging.title')}>
      <header className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="font-semibold">{t('customerMessaging.title')}</h3>
        <button type="button" disabled={busy || loading}
          className="pos-solid-btn pos-solid-btn--sm gap-2"
          onClick={() => { setNotice(null); void load() }}>
          <RefreshCw aria-hidden className="size-4" />{t('customerMessaging.refresh')}
        </button>
      </header>
      {loading && <p role="status">{t('common.actions.loading')}</p>}
      {loadError && <p role="alert">{t(loadError)}</p>}
      {notice && <p role="status" className="text-sm text-(--pos-s-muted)">{t(notice, {
        status: replayStatus ? t(`customerMessaging.status.${replayStatus}`) : '',
      })}</p>}
      {activeWorkspace?.operationalLocked && <p className="rounded-xl border border-(--pos-s-border) p-3 text-sm">{t('customerMessaging.readOnly')}</p>}
      {activeWorkspace?.preference.decision !== 'allow' && activeWorkspace && (
        <p className="text-sm">{t(activeWorkspace.preference.decision === 'deny' ? 'customerMessaging.optedOut' : 'customerMessaging.noPreference')}</p>
      )}
      {activeWorkspace?.preference.decision === 'allow' && activeWorkspace.preference.channel && (
        <p>{t('customerMessaging.currentChannel', { channel: activeWorkspace.preference.channel.toUpperCase() })}</p>
      )}
      {activeWorkspace && <CustomerMessagingPreferencePicker workspace={activeWorkspace} busy={busy || loading}
        onSelect={(selection) => void preference(selection)} />}
      {(activeWorkspace?.linkTargets ?? []).map(target => {
        if (target.linkingStatus !== 'available') {
          return <button key={target.connectionId} type="button" className="min-h-11 rounded-xl border px-4 opacity-60" disabled>{t('customerMessaging.linkingUnavailable', { provider: target.channel, defaultValue: `${target.channel.toUpperCase()} customer linking is unavailable.` })}</button>
        }
        return activeWorkspace?.permissions.link && !activeWorkspace.operationalLocked
          ? <button key={target.connectionId} type="button" className="pos-solid-btn pos-solid-btn--sm" disabled={busy || loading} onClick={() => void link(target.connectionId)}>{t('customerMessaging.link', { provider: target.channel })}</button>
          : null
      })}
      {props.ready && props.repairId && props.repairVersion && activeWorkspace?.permissions.send && !activeWorkspace.operationalLocked && activeWorkspace.preference.decision === 'allow' &&
        <button type="button" className="pos-solid-btn pos-solid-btn--primary min-h-11" disabled={busy || loading} onClick={() => void send()}>{t('customerMessaging.sendReady')}</button>}
      {!props.repairId && activeWorkspace?.permissions.read &&
        <CustomerMessagingInterests workspace={activeWorkspace} service={service} disabled={busy || loading}
          setSaving={setBusy} staffRefused={staffRefused} />}
      <ul className="space-y-2">
        {activeWorkspace?.channels.map(channel => <li key={`${channel.channel}-${channel.displayLabel}`} className="flex min-h-11 items-center justify-between rounded-xl border border-slate-200 px-3 dark:border-white/10"><span>{channel.channel.toUpperCase()}</span><span>{channel.displayLabel}</span></li>)}
        {activeWorkspace?.messages.map(message => (
          <li key={message.id} className="rounded-xl border border-slate-200 p-3 dark:border-white/10">
            <h4 className="font-semibold">{t(`customerMessaging.events.${message.eventType.replace('.', '_')}`)}</h4>
            <time className="text-sm text-(--pos-s-muted)" dateTime={message.createdAt}>
              {dates.format(new Date(message.createdAt))}
            </time>
            <div className="flex min-h-11 flex-wrap items-center justify-between gap-2"><span>{t(`customerMessaging.status.${message.status}`)}</span><span>{message.channel.toUpperCase()} · {message.displayLabel}</span></div>
            <p className="text-sm text-slate-600 dark:text-zinc-400">{t('customerMessaging.attemptCount', { count: message.attemptCount })}</p>
            <ol className="space-y-1">
              {message.attempts.map(attempt => (
                <li key={`${message.id}-${attempt.number}`} className="min-h-11 rounded-lg border border-slate-200 p-2 text-sm dark:border-white/10">
                  <span>{t('customerMessaging.attempt', { number: attempt.number })}</span>
                  <span className="ml-2 text-slate-600 dark:text-zinc-400">
                    {t(`customerMessaging.status.${attempt.status}`)} ·{' '}
                    <time dateTime={attempt.createdAt}>{dates.format(new Date(attempt.createdAt))}</time>
                  </span>
                </li>
              ))}
            </ol>
            {message.retryEligible && activeWorkspace.permissions.retry && !activeWorkspace.operationalLocked && <button type="button" className="pos-solid-btn pos-solid-btn--sm" disabled={busy || loading} onClick={() => void retry(message.id)}>{t('customerMessaging.retry')}</button>}
          </li>
        ))}
      </ul>
      {!loading && activeWorkspace?.messages.length === 0 && <p className="text-sm text-(--pos-s-muted)">{t('customerMessaging.empty')}</p>}
      {activeWorkspace?.pagination.hasMore && activeWorkspace.pagination.nextCursor && (
        <button type="button" className="pos-solid-btn pos-solid-btn--sm w-full" disabled={busy || loading}
          onClick={() => void load(activeWorkspace.pagination.nextCursor ?? undefined)}>{t('customerMessaging.loadMore')}</button>
      )}
    </section>
  )
}
