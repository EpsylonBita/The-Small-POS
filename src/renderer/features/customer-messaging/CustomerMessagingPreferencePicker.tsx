import { useTranslation } from 'react-i18next'

import type { CustomerMessagingPosWorkspace } from '../../../shared/types/customer-messaging'

export interface CustomerMessagingPreferenceSelection {
  decision: 'allow' | 'deny' | 'no_preference'
  channel: 'sms' | 'whatsapp' | null
  connectionId: string | null
}

interface CustomerMessagingPreferencePickerProps {
  workspace: CustomerMessagingPosWorkspace
  busy: boolean
  onSelect: (selection: CustomerMessagingPreferenceSelection) => void
}

export function CustomerMessagingPreferencePicker({
  workspace,
  busy,
  onSelect,
}: CustomerMessagingPreferencePickerProps) {
  const { t } = useTranslation()
  if (!workspace.permissions.link || workspace.operationalLocked) return null

  const action = (selected: boolean) => `min-h-11 rounded-xl border px-4 active:scale-95 disabled:opacity-50 ${selected ? 'border-[#facc15] bg-[#facc15] text-zinc-950' : 'border-(--pos-s-border)'}`
  return (
    <fieldset className="space-y-2 rounded-xl border border-slate-200 p-3 dark:border-white/10">
      <legend className="px-1 text-sm font-semibold">{t('customerMessaging.preferenceTitle')}</legend>
      <p className="text-sm text-slate-600 dark:text-zinc-400">{t('customerMessaging.preferenceDescription')}</p>
      <div className="flex flex-wrap gap-2">
        <button type="button" className={action(workspace.preference.decision === 'no_preference')} disabled={busy}
          aria-pressed={workspace.preference.decision === 'no_preference'}
          onClick={() => onSelect({ decision: 'no_preference', channel: null, connectionId: null })}>
          {t('customerMessaging.preferenceNoPreference')}
        </button>
        <button type="button" className={action(workspace.preference.decision === 'deny')} disabled={busy}
          aria-pressed={workspace.preference.decision === 'deny'}
          onClick={() => onSelect({ decision: 'deny', channel: null, connectionId: null })}>
          {t('customerMessaging.preferenceDeny')}
        </button>
        {workspace.preferenceTargets.map(target => (
          <button key={`${target.channel}-${target.connectionId ?? 'direct'}`} type="button"
            aria-pressed={workspace.preference.channel === target.channel}
            className={action(workspace.preference.channel === target.channel)} disabled={busy}
            onClick={() => onSelect({
              decision: 'allow',
              channel: target.channel,
              connectionId: target.connectionId,
            })}>
            {t(target.channel === 'sms'
              ? 'customerMessaging.preferenceSms'
              : 'customerMessaging.preferenceWhatsApp')}
          </button>
        ))}
      </div>
    </fieldset>
  )
}
