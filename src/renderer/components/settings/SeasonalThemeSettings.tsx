import React from 'react'
import { useTranslation } from 'react-i18next'
import { TreePine } from 'lucide-react'
import { useSeasonalTheme } from '../../services/seasonalTheme'
import { POSGlassSwitch } from '../ui/pos-glass-components'
import { SettingsGroup, SettingsRow } from './SettingsKit'

export function SeasonalThemeSettings() {
  const { t } = useTranslation()
  const { christmasEnabled, setChristmasEnabled, storageUnavailable } = useSeasonalTheme()
  const label = React.useId()

  return (
    <SettingsGroup title={t('seasonalThemes.title', 'Seasonal themes')} data-testid="settings-seasonal-themes">
      <SettingsRow
        title={
          <span id={label} className="inline-flex items-center gap-2">
            <TreePine className="h-5 w-5 shrink-0" aria-hidden="true" />
            {t('seasonalThemes.christmas.title', 'Christmas')}
          </span>
        }
        help={t('seasonalThemes.christmas.help', 'Tap the red ornament above the right toolbar to turn on decorations and a festive sound for incoming orders.')}
        control={<POSGlassSwitch aria-labelledby={label} checked={christmasEnabled} onChange={setChristmasEnabled} />}
      />
      {storageUnavailable && (
        <p role="status" className="px-5 pb-4 text-sm liquid-glass-modal-text-muted">
          {t('seasonalThemes.storageError', 'Could not save this choice. It applies to this session only.')}
        </p>
      )}
    </SettingsGroup>
  )
}
