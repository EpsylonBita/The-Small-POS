// Shared formatting utilities for the POS renderer
// Keep this light and framework-agnostic

import i18n from '../../lib/i18n'
import { getStoreCurrency } from './store-currency'

const resolveLocale = (locale?: string): string => {
  const fallback = typeof navigator !== 'undefined' ? navigator.language : 'en-US'
  const candidate = (locale || i18n.language || fallback || 'en-US').replace('_', '-')
  if (candidate.includes('-')) {
    return candidate
  }
  if (candidate === 'el') return 'el-GR'
  if (candidate === 'en') return 'en-US'
  return candidate
}

// A grid usually displays one currency and locale. Keep just the last
// formatter, never a price or a store-specific default.
let lastMoneyFormat: { locale: string; currency: string | null; formatter: Intl.NumberFormat } | undefined

export function formatCurrency(amount: number, currency: string | null = getStoreCurrency(), locale?: string): string {
  const resolvedLocale = resolveLocale(locale)
  const raw = Number.isFinite(amount) ? amount : 0
  const safe = Object.is(raw, -0) ? 0 : raw
  try {
    if (lastMoneyFormat?.locale !== resolvedLocale || lastMoneyFormat.currency !== currency) {
      const formatter = new Intl.NumberFormat(resolvedLocale, {
        ...(currency ? { style: 'currency', currency } : {}),
        minimumFractionDigits: 2,
        maximumFractionDigits: 2,
      })
      lastMoneyFormat = { locale: resolvedLocale, currency, formatter }
    }
    return lastMoneyFormat.formatter.format(safe)
  } catch {
    if (!currency) return String(safe)
    // Fallback in case of unsupported locale/currency
    const prefix = currency === 'EUR' ? '\u20AC' : `${currency} `
    return `${prefix}${safe.toFixed(2)}`
  }
}

export function formatNumber(value: number, options: Intl.NumberFormatOptions = {}, locale?: string): string {
  const resolvedLocale = resolveLocale(locale)
  const safe = Number.isFinite(value) ? value : 0
  try {
    return new Intl.NumberFormat(resolvedLocale, options).format(safe)
  } catch {
    return `${safe}`
  }
}

export function formatDate(value: Date | string | number, options: Intl.DateTimeFormatOptions = {}, locale?: string): string {
  const resolvedLocale = resolveLocale(locale)
  const date = value instanceof Date ? value : new Date(value)
  if (Number.isNaN(date.getTime())) return '-'
  try {
    return date.toLocaleDateString(resolvedLocale, options)
  } catch {
    return '-'
  }
}

export function formatTime(value: Date | string | number, options: Intl.DateTimeFormatOptions = {}, locale?: string): string {
  const resolvedLocale = resolveLocale(locale)
  const date = value instanceof Date ? value : new Date(value)
  if (Number.isNaN(date.getTime())) return '-'
  try {
    return date.toLocaleTimeString(resolvedLocale, { hour12: resolvedLocale.startsWith('en') ? undefined : false, ...options })
  } catch {
    return '-'
  }
}

export function formatDateTime(value: Date | string | number, options: Intl.DateTimeFormatOptions = {}, locale?: string): string {
  const resolvedLocale = resolveLocale(locale)
  const date = value instanceof Date ? value : new Date(value)
  if (Number.isNaN(date.getTime())) return '-'
  try {
    return date.toLocaleString(resolvedLocale, { hour12: resolvedLocale.startsWith('en') ? undefined : false, ...options })
  } catch {
    return '-'
  }
}
