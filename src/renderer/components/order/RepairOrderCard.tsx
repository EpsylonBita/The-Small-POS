import React from 'react'
import { useTranslation } from 'react-i18next'
import { ChevronRight, Wrench } from 'lucide-react'
import { repairAction, type RepairCardRow } from '../../../../../shared/types/repair-board'
import { useTheme } from '../../contexts/theme-context'
import { formatCurrency } from '../../utils/format'
import './OrderCard.css'

export function RepairOrderCard({ row, selected = false, onSelect }: {
  row: RepairCardRow
  selected?: boolean
  onSelect?: (id: string) => void
}) {
  const { t, i18n } = useTranslation()
  const status = row.step === 'approval' ? 'waiting_customer_approval' : row.status
  const { resolvedTheme } = useTheme()
  const edge = row.status === 'ready' || row.status === 'delivered' ? 'border-l-emerald-500' : 'border-l-blue-500'
  return (
    <button type="button" data-theme={resolvedTheme} data-repair-id={row.id} data-selected={selected} aria-pressed={selected}
      className={`pos-enter order-card-glass w-full text-left touch-feedback border border-transparent border-l-4 ${edge} ${selected ? 'bg-none! bg-(--pos-s-sel-bg)! text-(--pos-s-sel-fg)! [--row-muted:var(--pos-s-sel-fg)]! scale-[0.98]' : ''}`}
      onClick={() => onSelect ? onSelect(row.id) : window.dispatchEvent(new CustomEvent('pos:navigate-view', {
        detail: { view: 'repairs', repairId: row.id },
      }))}>
      <span className="order-card-row">
        <span className="order-card-identity">
          <span className="flex flex-wrap items-center gap-2 font-bold text-base sm:text-xl">
            <Wrench size={20} aria-hidden />{row.reference}
            <span className="order-card-muted text-sm sm:text-base">{t('repairs.guide.repair')}</span>
          </span>
          <span className="text-sm font-semibold">{t(`repairs.status.${status}`)}</span>
        </span>
        {row.device && <span className="order-card-address">{row.device}</span>}
        <span className="order-card-total">
          {row.price && <span className="text-lg font-bold">
            {row.balance !== undefined && <span className="order-card-muted text-sm">{t('repairs.money.balance')} </span>}
            {formatCurrency(row.balance ?? row.price.total, row.price.currency, i18n?.language)}
          </span>}
          <span className="inline-flex items-center gap-1 font-semibold text-sm">
            {t(repairAction(row))}<ChevronRight size={18} className="shrink-0" aria-hidden />
          </span>
        </span>
      </span>
    </button>
  )
}
