import React from 'react'
import { useTranslation } from 'react-i18next'
import { Bike, Camera, Car, History, Laptop, Monitor, Motorbike, Package, Plus, Smartphone, Tv, Watch, Wrench } from 'lucide-react'
import { repairIntakeFieldControl, repairIdentifierSuffix, type RepairIntakeCategory } from '../../../../../shared/types/repair-catalog'
import type { RepairDeviceSnapshot } from './contracts'

export const categoryIcons = {
  mobile: Smartphone, monitor: Monitor, tv: Tv, moto: Motorbike, car: Car, bike: Bike,
  laptop: Laptop, watch: Watch, camera: Camera, other: Wrench, box: Package,
}

export function deviceLabel(device: RepairDeviceSnapshot) {
  const identity = device.label || [device.manufacturer, device.model].filter(Boolean).join(' ') || device.deviceType
  return [identity, device.serialMasked, device.imeiMasked].filter(Boolean).join(' · ')
}

const match = (value: string) => value.trim().toLowerCase().normalize('NFD').replace(/\p{M}/gu, '')

// Free-text search ignores accents. Object identity must match the configured
// type exactly (apart from whitespace and casing), as on the mobile till.
export function matchesIntakeType(device: RepairDeviceSnapshot, category: RepairIntakeCategory) {
  return category.id === 'manual' || device.deviceType.trim().toLowerCase() === category.name.trim().toLowerCase()
}

export function CategoryPicker({ categories, onSelect }: {
  categories: RepairIntakeCategory[]
  onSelect: (category: RepairIntakeCategory) => void
}) {
  const { t } = useTranslation()
  if (!categories.length) return <p role="status">{t('repairs.intake.noCategories')}</p>
  return (
    <div className={categories.length > 2 ? 'grid grid-cols-2 gap-3 sm:grid-cols-3' : 'grid grid-cols-2 gap-3'}>
      {categories.map(item => {
        const Icon = categoryIcons[item.icon]
        return <button key={item.id} type="button" onClick={() => onSelect(item)}
          className="pos-glass-tap-card flex min-h-28 flex-col items-center justify-center gap-3 p-3 font-semibold wrap-anywhere">
          <Icon aria-hidden className="dark:text-(--pos-s-yellow)" size={28} />
          {item.name}
        </button>
      })}
    </div>
  )
}

export function ModelPicker({ category, devices, query, onQuery, onSelect }: {
  category: RepairIntakeCategory
  devices: RepairDeviceSnapshot[]
  query: string
  onQuery: (text: string) => void
  onSelect: (model: string, device: RepairDeviceSnapshot | null) => void
}) {
  const { t } = useTranslation()
  const Icon = categoryIcons[category.icon]
  const needle = match(query)
  const history = devices.filter(item => matchesIntakeType(item, category) &&
    match([deviceLabel(item), item.model, item.manufacturer].join(' ')).includes(needle))
  const models = category.models.filter(model => match(model).includes(needle))
  const buttonClass = 'pos-glass-tap-card flex min-h-12 w-full items-center gap-3 px-4 py-2 text-left font-semibold wrap-anywhere'
  return (
    <>
      <label className="block text-sm font-semibold liquid-glass-modal-text-muted">
        {category.name} · {t('repairs.intake.model')}
        <input autoFocus type="search" maxLength={120} value={query} placeholder={t('repairs.intake.findModel')}
          onChange={event => onQuery(event.target.value)} className="mt-1 min-h-12 w-full pos-glass-field px-3" />
      </label>
      <div className="max-h-[44vh] space-y-2 overflow-y-auto p-1">
        {history.length > 0 && <div className="space-y-2" role="group" aria-label={t('repairs.intake.deviceResults')}>
          <p className="text-sm liquid-glass-modal-text-muted">{t('repairs.intake.history')}</p>
          {history.map(item => (
            <button key={item.id} type="button" className={buttonClass} onClick={() => onSelect(item.model || item.label || '', item)}>
              <History aria-hidden size={20} className="shrink-0" />{deviceLabel(item)}
            </button>
          ))}
        </div>}
        {models.map(model => (
          <button key={model} type="button" className={buttonClass} onClick={() => onSelect(model, null)}>
            <Icon aria-hidden size={20} className="shrink-0 dark:text-(--pos-s-yellow)" />{model}
          </button>
        ))}
        {needle && !models.some(item => match(item) === needle) && (
          <button type="button" className={buttonClass} onClick={() => onSelect(query.trim(), null)}>
            <Plus aria-hidden size={20} className="shrink-0" />
            <span>{query.trim()}<small className="block font-normal liquid-glass-modal-text-muted">{t('repairs.intake.ticketOnly')}</small></span>
          </button>
        )}
      </div>
    </>
  )
}

export function IntakeFields({ category, values, onChange, device }: {
  category: RepairIntakeCategory
  values: Record<string, string>
  onChange: (values: Record<string, string>) => void
  device: RepairDeviceSnapshot | null
}) {
  const { t } = useTranslation()
  return <>{category.fields.map(field => {
    const { suffix, masked, inputMode, maxLength } = repairIntakeFieldControl(field, {
      serial_masked: device?.serialMasked, imei_masked: device?.imeiMasked,
    })
    const existing = field.kind === 'color' && device ? device.color ?? '—' : masked
    return (
      <label key={field.label} className="text-sm font-semibold liquid-glass-modal-text-muted">
        {field.label}{suffix && !masked && ' · ' + t('repairs.intake.lastFour')}
        <input type="text" inputMode={inputMode}
          maxLength={maxLength} value={existing ?? values[field.label] ?? ''} readOnly={existing !== undefined}
          onChange={event => {
            const value = event.target.value
            const clean = suffix ? repairIdentifierSuffix(field, value) : value
            onChange({ ...values, [field.label]: clean })
          }}
          className="mt-1 min-h-11 w-full pos-glass-field px-3" />
      </label>
    )
  })}</>
}
