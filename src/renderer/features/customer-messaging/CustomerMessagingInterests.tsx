import { useCallback, useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Bell, ChevronDown, Search } from 'lucide-react'
import type {
  CustomerMessagingInterestEventType,
  CustomerMessagingInterestCatalogResponse,
  CustomerMessagingInterestListEntry,
  CustomerMessagingPosWorkspace,
} from '../../../shared/types/customer-messaging'
import { storeLacksModule, useStoreLacks } from '../../services/store-acquisitions'
import type { CustomerMessagingService } from './service'

interface Props {
  workspace: CustomerMessagingPosWorkspace
  service: CustomerMessagingService
  disabled: boolean
  setSaving: (value: boolean) => void
  staffRefused: (error: unknown) => boolean
}

type Target = { id: string; name: string }
type Confirmation = Target & ({ action: 'register'; eventType: CustomerMessagingInterestEventType } | { action: 'revoke' })
type InterestRow = Pick<CustomerMessagingInterestListEntry, 'id' | 'sourceName' | 'status' | 'sourceEntityId' | 'eventType'>
  & Partial<Pick<CustomerMessagingInterestListEntry, 'reference' | 'requestedAt'>>
const lacksProducts = () => storeLacksModule('product_catalog')
const lacksServices = () => storeLacksModule('service_catalog')
const button = 'pos-solid-btn pos-solid-btn--sm pos-solid-btn--wrap'
const label = 'customerMessaging.interests.'

/** History stays independent of current catalogue purchases. No request until opened. */
export function CustomerMessagingInterests(props: Props) {
  const { t } = useTranslation()
  const [open, setOpen] = useState(false)
  return (
    <section className="space-y-2">
      <button type="button" aria-expanded={open} className={`${button} w-full gap-2`}
        disabled={props.disabled} onClick={() => setOpen(!open)}>
        <Bell aria-hidden className="size-4" />{t(label + 'title')}
        <ChevronDown aria-hidden className={`size-4 ${open ? 'rotate-180' : ''}`} />
      </button>
      {open && <Requests {...props} />}
    </section>
  )
}

function Requests({ workspace, service, disabled, setSaving, staffRefused }: Props) {
  const { t, i18n } = useTranslation()
  const purchasedProducts = !useStoreLacks(lacksProducts)
  const purchasedServices = !useStoreLacks(lacksServices)
  const [history, setHistory] = useState<InterestRow[] | null>(null)
  const [kind, setKind] = useState<CustomerMessagingInterestEventType | null>(null)
  const [query, setQuery] = useState('')
  const [catalog, setCatalog] = useState<CustomerMessagingInterestCatalogResponse | null>(null)
  const [confirmation, setConfirmation] = useState<Confirmation | null>(null)
  const [notice, setNotice] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [failed, setFailed] = useState(false)
  const inFlight = useRef(false)
  const { customerId } = workspace
  const canEdit = workspace.permissions.link && !workspace.operationalLocked && history !== null
  const canSearch = canEdit && (kind === 'product.available' ? purchasedProducts : kind === 'service.available' && purchasedServices)

  const run = useCallback(async (request: () => Promise<void>) => {
    if (inFlight.current) return
    inFlight.current = true
    setBusy(true)
    setFailed(false)
    setNotice(null)
    try {
      await request()
    } catch (error) {
      if (!staffRefused(error)) setFailed(true)
    } finally {
      inFlight.current = false
      setBusy(false)
    }
  }, [staffRefused])

  const load = useCallback(async () => {
    setHistory(null)
    setHistory(await service.interests(customerId))
  }, [customerId, service])

  useEffect(() => {
    void run(load)
  }, [run, load])

  useEffect(() => {
    if (kind && !canSearch) {
      setKind(null)
      setCatalog(null)
      setConfirmation(null)
    }
  }, [kind, canSearch])

  const search = (eventType: CustomerMessagingInterestEventType, text: string, page: number) => {
    if (disabled || inFlight.current || !canEdit || (eventType === 'product.available' ? lacksProducts() : lacksServices())) return
    setKind(eventType)
    setQuery(text)
    setCatalog(null)
    setConfirmation(null)
    void run(async () => setCatalog(await service.catalog(eventType, text.trim(), page)))
  }

  const confirm = () => {
    if (!confirmation || !canEdit || disabled || busy) return
    const selected = confirmation
    if (selected.action === 'register' && (!canSearch || kind !== selected.eventType)) return
    setSaving(true)
    void run(async () => {
      if (selected.action === 'register') {
        const result = await service.registerInterest({
          customerId, eventType: selected.eventType, sourceEntityId: selected.id, explicitRequest: true,
        })
        if (result.status === 'active') {
          setHistory(rows => {
            if (!rows) return rows
            const prior = rows.find(row => row.id === result.interestId)
            const next: InterestRow = {
              ...prior, id: result.interestId, sourceName: selected.name, status: result.status,
              sourceEntityId: selected.id, eventType: selected.eventType,
            }
            return [next, ...rows.filter(row => row !== prior)].slice(0, 100)
          })
        }
        setNotice(result.status === 'active' ? 'recorded' : 'alreadyAvailable')
      } else {
        const result = await service.revokeInterest(customerId, selected.id)
        setHistory(rows => rows?.map(row => row.id === result.interestId
          ? { ...row, status: result.status } : row) ?? null)
        setNotice('revoked')
      }
      setConfirmation(null)
      setKind(null)
      setCatalog(null)
    }).finally(() => setSaving(false))
  }

  const locked = busy || disabled
  const category = (eventType: CustomerMessagingInterestEventType, name: string) => (
    <button type="button" aria-pressed={kind === eventType} disabled={locked}
      className={`min-h-11 rounded-xl border px-3 font-medium active:scale-95 ${kind === eventType ? 'border-[#facc15] bg-[#facc15] text-zinc-950' : 'border-(--pos-s-border)'}`}
      onClick={() => search(eventType, '', 1)}>{t(label + name)}</button>
  )
  const canConfirm = canEdit && confirmation && (confirmation.action === 'revoke' || canSearch)
  return (
    <div className="space-y-3 rounded-xl border border-(--pos-s-border) p-3">
      {busy && <p role="status">{t('common.actions.loading')}</p>}
      {failed && <p role="alert">{t(label + 'failed')}</p>}
      {notice && <p role="status">{t(label + notice)}</p>}
      {canConfirm && confirmation ? (
        <div role="group" className="space-y-3">
          <p className="font-medium wrap-anywhere">{t(label + (confirmation.action === 'register' ? 'confirm' : 'confirmRevoke'), { name: confirmation.name })}</p>
          {confirmation.action === 'register' && <p className="text-sm text-(--pos-s-muted)">{t(label + 'disclaimer')}</p>}
          <div className="flex flex-wrap gap-2">
            <button type="button" disabled={locked} className={button} onClick={() => setConfirmation(null)}>{t('common.actions.cancel')}</button>
            <button type="button" disabled={locked} className={`${button} pos-solid-btn--primary`} onClick={confirm}>{t('common.actions.confirm')}</button>
          </div>
        </div>
      ) : <>
        {canEdit && (purchasedProducts || purchasedServices) && (
          <div className="flex flex-wrap gap-2">
            {purchasedProducts && category('product.available', 'product')}
            {purchasedServices && category('service.available', 'service')}
          </div>
        )}
        {canSearch && kind && (
          <div className="space-y-2">
            <div className="flex items-center gap-2">
              <input type="search" maxLength={100} disabled={locked}
                className="pos-glass-field min-h-11 min-w-0 flex-1 px-3"
                value={query} aria-label={t(label + 'search')} placeholder={t(label + 'search')}
                onChange={event => { setQuery(event.target.value); setCatalog(null) }}
                onKeyDown={event => {
                  if (event.key === 'Enter') {
                    event.preventDefault()
                    event.stopPropagation()
                    search(kind, query, 1)
                  }
                }} />
              <button type="button" className={button} aria-label={t('common.actions.search')}
                disabled={locked} onClick={() => search(kind, query, 1)}><Search aria-hidden className="size-5" /></button>
            </div>
            {catalog?.items.length === 0 && <p>{t(label + 'noResults')}</p>}
            {catalog?.items.map(item => (
              <button key={item.id} type="button" disabled={locked} className={`${button} w-full`}
                onClick={() => setConfirmation({ id: item.id, name: item.name, action: 'register', eventType: kind })}>
                {item.name}{item.sku && ` · ${item.sku}`}
              </button>
            ))}
            {catalog && <div className="flex flex-wrap gap-2">
              {catalog.pagination.page > 1 && <button type="button" disabled={locked} className={button}
                onClick={() => search(kind, query, catalog.pagination.page - 1)}>{t('common.actions.back')}</button>}
              {catalog.pagination.hasNextPage && <button type="button" disabled={locked} className={button}
                onClick={() => search(kind, query, catalog.pagination.page + 1)}>{t('common.actions.next')}</button>}
            </div>}
          </div>
        )}
        <button type="button" disabled={locked} className={button} onClick={() => void run(load)}>
          {t('customerMessaging.refresh')}
        </button>
        {history?.length === 0 && <p>{t(label + 'empty')}</p>}
        {history?.map(entry => {
          const product = entry.eventType === 'product.available'
          const name = entry.sourceName === `${product ? 'Product' : 'Service'} ${entry.sourceEntityId.slice(0, 8)}`
            ? t(product ? 'modals.orderDetails.item' : 'orderFlow.serviceOrder') : entry.sourceName
          return (
            <div key={entry.id} className="space-y-1 border-t border-(--pos-s-border) pt-2">
              <p className="font-medium wrap-anywhere">
                {name}{entry.reference && entry.reference !== entry.sourceEntityId && ` · ${entry.reference}`}
              </p>
              <p className="text-sm text-(--pos-s-muted)">
                {t(label + 'status.' + entry.status)}
                {entry.requestedAt && ` · ${new Date(entry.requestedAt).toLocaleDateString(i18n?.language)}`}
              </p>
              {canEdit && (entry.status === 'active' || entry.status === 'queued') &&
                <button type="button" disabled={locked} className={button}
                  onClick={() => setConfirmation({ id: entry.id, name, action: 'revoke' })}>
                  {t(label + 'revoke')}
                </button>}
            </div>
          )
        })}
      </>}
    </div>
  )
}
