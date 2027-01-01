import { lazy, Suspense, useEffect, useState } from 'react'
import { ChevronDown, MessageSquare } from 'lucide-react'
import { useTranslation } from 'react-i18next'
import { useCustomerMessagingAssignment } from '../../services/store-acquisitions'
import { getBridge, onEvent, offEvent } from '../../../lib'

const Panel = lazy(async () => ({ default: (await import('./CustomerMessagingPanel')).CustomerMessagingPanel }))

export function CustomerMessagingAction({ customerId }: { customerId: string }) {
  const assignment = useCustomerMessagingAssignment()
  if (assignment === null) return null
  return <AssignedAction key={`${customerId}:${assignment}`} customerId={customerId} />
}

function AssignedAction({ customerId }: { customerId: string }) {
  const { t } = useTranslation()
  const [open, setOpen] = useState(false)
  return (
    <div className="mt-3 space-y-3">
      <button type="button" aria-expanded={open} onClick={() => setOpen(value => !value)}
        className="pos-solid-btn pos-solid-btn--sm w-full gap-2">
        <MessageSquare className="size-4" aria-hidden />
        {t('customerMessaging.action')}
        <ChevronDown className={`size-4 ${open ? 'rotate-180' : ''}`} aria-hidden />
      </button>
      {open && <Suspense fallback={<p role="status">{t('common.actions.loading')}</p>}>
        <ConnectedPanel customerId={customerId} />
      </Suspense>}
    </div>
  )
}

function ConnectedPanel({ customerId }: { customerId: string }) {
  const { t } = useTranslation()
  const [browserOnline, setBrowserOnline] = useState(navigator.onLine)
  const [nativeOnline, setNativeOnline] = useState<boolean | null>(null)
  useEffect(() => {
    let received = false
    const update = () => setBrowserOnline(navigator.onLine)
    const apply = (status: { isOnline?: boolean }) => {
      received = true
      setNativeOnline(status?.isOnline !== false)
    }
    window.addEventListener('online', update)
    window.addEventListener('offline', update)
    onEvent('network:status', apply)
    void getBridge().sync.getNetworkStatus().then(status => {
      if (!received) apply(status)
    }).catch(() => { if (!received) setNativeOnline(true) })
    return () => {
      received = true
      window.removeEventListener('online', update)
      window.removeEventListener('offline', update)
      offEvent('network:status', apply)
    }
  }, [])
  if (nativeOnline === null) return <p role="status">{t('common.actions.loading')}</p>
  return <Panel customerId={customerId} online={browserOnline && nativeOnline} />
}
