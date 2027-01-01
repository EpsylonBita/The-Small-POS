import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import React, { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { ArrowLeft, Clock3, Pencil, Search, UserPlus, UserRound } from 'lucide-react'
import { repairIntakeChoices, repairIntakeNotes, type RepairIntakeCategory } from '../../../../../shared/types/repair-catalog'
import { CategoryPicker, ModelPicker, IntakeFields, categoryIcons, deviceLabel, matchesIntakeType } from './RepairIntakeCatalog'

import type { CustomerMessagingPosWorkspace } from '../../../shared/types/customer-messaging'
import { AddCustomerModal } from '../../components/modals/AddCustomerModal'
import { LiquidGlassModal } from '../../components/ui/pos-glass-components'
import {
  CustomerMessagingPreferencePicker,
  type CustomerMessagingPreferenceSelection,
} from '../customer-messaging/CustomerMessagingPreferencePicker'
import { useCustomerMessagingService } from '../customer-messaging/useCustomerMessagingService'
import { messagingRefusalText } from '../customer-messaging/contracts'
import { currentCustomerMessagingAssignment, useCustomerMessagingAssignment } from '../../services/store-acquisitions'
import type {
  RepairCommand,
  RepairCustomerSnapshot,
  RepairDeviceSnapshot,
  RepairPriority,
  RepairSettingsProjection,
} from './contracts'
import type { RepairIntent } from './navigation'
import { getPausedIntake, savePausedIntake } from './intake-drafts'
export { clearPausedIntakes } from './intake-drafts'
import { validateRepairIntakePolicy, type RepairConnectivity } from './policy'
import { canCreateSecureRepairId, createSecureRepairId } from './secure-id'
import { KitDateField } from '../../components/ui/KitDateField'

export interface RepairDeviceDraft {
  customerId: string
  deviceId: string
  label: string | null
  deviceType: string
  manufacturer: string | null
  model: string | null
  variant: string | null
  storageCapacity: string | null
  color: string | null
}

export interface RepairIntakeSubmission {
  repairId: string
  command: Extract<RepairCommand, { command: 'create_intake' }>
}

export interface RepairIntakeDialogProps {
  draftScope?: string
  onLater?: () => void
  isOpen: boolean
  intent: RepairIntent
  settings: RepairSettingsProjection | null
  connectivity: RepairConnectivity
  isSubmitting: boolean
  onClose: () => void
  onSearchCustomers: (search: string) => Promise<RepairCustomerSnapshot[]>
  onLoadDevices: (customerId: string) => Promise<RepairDeviceSnapshot[]>
  onCreateDevice: (draft: RepairDeviceDraft) => Promise<RepairDeviceSnapshot[]>
  onSubmit: (submission: RepairIntakeSubmission) => Promise<void>
}

type IntakePage = 'customer' | 'category' | 'device' | 'issue'
export interface IntakeDraft {
  scope: string
  page: IntakePage
  anonymous: boolean
  customerQuery: string
  customer: RepairCustomerSnapshot | null
  device: RepairDeviceSnapshot | null
  devices: RepairDeviceSnapshot[]
  categoryId: string | null
  fieldValues: Record<string, string>
  modelQuery: string
  model: string
  title: string
  notes: string
  priority: RepairPriority
  dueAt: string
}

function nullable(value: string): string | null {
  const trimmed = value.trim()
  return trimmed ? trimmed : null
}

// Repair simulation #150 (03/12/2026): without a chosen date the repair is due
// after the store's default SLA, as on Android (RepairIntakeScreen).
export function defaultRepairDueAt(slaHours: number | null | undefined, now: Date = new Date()): string | null {
  if (typeof slaHours !== 'number' || !Number.isFinite(slaHours) || slaHours <= 0) return null
  return new Date(now.getTime() + slaHours * 60 * 60 * 1_000).toISOString()
}

function policyMessage(code: string, t: ReturnType<typeof useTranslation>['t']): string {
  if (code === 'REPAIR_SETTINGS_REQUIRED' || code === 'REPAIR_QUICK_SERVICE_DISABLED') {
    return t('repairs.messages.settingsUnavailable')
  }
  if (code === 'REPAIR_STANDARD_DEVICE_REQUIRED' || code === 'REPAIR_STANDARD_CUSTOMER_REQUIRED') {
    return t('repairs.intake.customerRequired')
  }
  if (code === 'REPAIR_QUICK_SERVICE_CUSTOMER_REQUIRED') {
    return t('repairs.intake.quickCustomerRequired')
  }
  return t('repairs.messages.invalidIntake')
}

export function RepairIntakeDialog({
  draftScope,
  onLater,
  isOpen,
  intent,
  settings,
  connectivity,
  isSubmitting,
  onClose,
  onSearchCustomers,
  onLoadDevices,
  onCreateDevice,
  onSubmit,
}: RepairIntakeDialogProps) {
  const { t } = useTranslation()
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  const isQuick = intent === 'quick_service'
  const intakeUnavailable = !settings || (isQuick && !settings.quickServiceEnabled)
  const [page, setPage] = useState<IntakePage>(isQuick ? 'issue' : 'customer')
  const [resumed, setResumed] = useState(false)
  const [isAnonymous, setIsAnonymous] = useState(isQuick)
  const [customerQuery, setCustomerQuery] = useState('')
  const [customers, setCustomers] = useState<RepairCustomerSnapshot[]>([])
  const [selectedCustomer, setSelectedCustomer] = useState<RepairCustomerSnapshot | null>(null)
  const [devices, setDevices] = useState<RepairDeviceSnapshot[]>([])
  const [selectedDevice, setSelectedDevice] = useState<RepairDeviceSnapshot | null>(null)
  const [priority, setPriority] = useState<RepairPriority>(settings?.defaultPriority ?? 'normal')
  const [title, setTitle] = useState('')
  const [notes, setNotes] = useState('')
  const [dueAt, setDueAt] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [isLookingUp, setIsLookingUp] = useState(false)
  const [categoryId, setCategoryId] = useState<string | null>(null)
  const [fieldValues, setFieldValues] = useState<Record<string, string>>({})
  const [modelQuery, setModelQuery] = useState('')
  const categories = repairIntakeChoices(settings?.intakeCategories, t('repairs.fields.device'))
  const category = categories.find(item => item.id === categoryId)
  const CategoryIcon = categoryIcons[category?.icon ?? 'other']
  const saving = useRef(false)
  // #146: a customer who walks in for the first time is written here.
  const [searchedEmpty, setSearchedEmpty] = useState(false)
  const [isAddingCustomer, setIsAddingCustomer] = useState(false)
  const [model, setModel] = useState('')
  const messagingAssignment = useCustomerMessagingAssignment()
  const { service: customerMessagingService } = useCustomerMessagingService()
  const [preferenceWorkspace, setPreferenceWorkspace] = useState<CustomerMessagingPosWorkspace | null>(null)
  const [preferenceBusy, setPreferenceBusy] = useState(false)
  const [preferenceError, setPreferenceError] = useState<string | null>(null)
  const lookupRequest = useRef(0)
  const preferenceRequest = useRef(0)
  const preferenceOperation = useRef<number | null>(null)
  const selectedCustomerId = useRef<string | null>(null)
  const hasSecureUuid = canCreateSecureRepairId()

  const resetIntake = (draft?: IntakeDraft) => {
    const customer = draft?.customer ?? null
    setResumed(Boolean(draft))
    setPage(draft?.page ?? (isQuick ? 'issue' : 'customer'))
    setIsAnonymous(draft?.anonymous ?? isQuick)
    setCustomerQuery(draft?.customerQuery ?? '')
    setCustomers(customer ? [customer] : [])
    setSelectedCustomer(customer)
    selectedCustomerId.current = customer?.id ?? null
    lookupRequest.current += 1
    setIsLookingUp(false)
    setDevices(draft?.devices ?? [])
    setSelectedDevice(draft?.device ?? null)
    setPriority(draft?.priority ?? settings?.defaultPriority ?? 'normal')
    setTitle(draft?.title ?? '')
    setNotes(draft?.notes ?? '')
    setDueAt(draft?.dueAt ?? '')
    setError(null)
    setCategoryId(draft?.categoryId ?? null)
    setFieldValues(draft?.fieldValues ?? {})
    setModelQuery(draft?.modelQuery ?? '')
    setModel(draft?.model ?? '')
    setSearchedEmpty(false)
    setIsAddingCustomer(false)
    preferenceRequest.current += 1
    preferenceOperation.current = null
    setPreferenceWorkspace(null)
    setPreferenceBusy(false)
    setPreferenceError(null)
  }

  useEffect(() => {
    if (!isOpen) return
    const draft = getPausedIntake(intent)
    resetIntake(draft?.scope === draftScope ? draft : undefined)
    return () => { lookupRequest.current += 1 }
  // eslint-disable-next-line react-hooks/exhaustive-deps -- initialize only on a new intake, never erase edits on a background settings refresh
  }, [isOpen, intent, draftScope])

  const discardDraft = () => {
    if (draftScope) savePausedIntake(intent)
  }

  const pauseIntake = () => {
    if (!draftScope || !onLater || isSubmitting || isLookingUp) return
    savePausedIntake(intent, {
      scope: draftScope, page, anonymous: isAnonymous, customerQuery,
      customer: selectedCustomer, device: selectedDevice, devices, categoryId,
      fieldValues, modelQuery, model, title, notes, priority, dueAt,
    })
    onLater()
  }

  useEffect(() => {
    const customerId = selectedCustomer?.id ?? null
    const requestId = ++preferenceRequest.current
    setPreferenceWorkspace(null)
    setPreferenceError(null)
    preferenceOperation.current = null
    if (intakeUnavailable || messagingAssignment === null || !isOpen || !customerId || connectivity !== 'online') {
      setPreferenceBusy(false)
      return
    }

    setPreferenceBusy(true)
    void customerMessagingService.history(customerId).then((nextWorkspace) => {
      if (preferenceRequest.current === requestId && selectedCustomerId.current === customerId
        && nextWorkspace.customerId === customerId && messagingAssignment === currentCustomerMessagingAssignment()) {
        setPreferenceWorkspace(nextWorkspace)
      }
    }).catch(() => {
      // An inactive or unavailable optional plugin must not affect repair intake.
    }).finally(() => {
      if (preferenceRequest.current === requestId) setPreferenceBusy(false)
    })
    return () => { preferenceRequest.current += 1 }
  }, [connectivity, intakeUnavailable, isOpen, messagingAssignment, selectedCustomer?.id, customerMessagingService])

  const searchCustomers = async () => {
    const query = customerQuery.trim()
    if (!query || connectivity !== 'online') return
    const requestId = ++lookupRequest.current
    setIsLookingUp(true)
    setError(null)
    try {
      const nextCustomers = await onSearchCustomers(query)
      if (lookupRequest.current === requestId) {
        setCustomers(nextCustomers)
        setSearchedEmpty(nextCustomers.length === 0)
      }
    } catch {
      if (lookupRequest.current === requestId) setError(t('repairs.messages.customerSearchFailed'))
    } finally {
      if (lookupRequest.current === requestId) setIsLookingUp(false)
    }
  }

  const chooseCategory = (item: RepairIntakeCategory) => {
    if (item.id !== categoryId) {
      setFieldValues({})
      setSelectedDevice(null)
      setModel('')
      setModelQuery('')
    }
    setCategoryId(item.id)
    goTo('device')
  }

  useEffect(() => {
    if (!isOpen || !settings) return
    if (page === 'category' && categories.length === 1) {
      setCategoryId(categories[0].id)
      setPage('device')
      return
    }
    // A renamed category retains its UUID, but a previously linked item may
    // still belong to the old type. Keep the customer and ask for the model.
    if (!categoryId || (category && (!selectedDevice || matchesIntakeType(selectedDevice, category)))) return
    setCategoryId(category?.id ?? null)
    setSelectedDevice(null)
    setFieldValues({})
    setModel('')
    setModelQuery('')
    if (page !== 'customer') setPage(category ? 'device' : 'category')
  }, [category, categoryId, categories, isOpen, page, selectedDevice, settings])

  const chooseCustomer = async (customer: RepairCustomerSnapshot, created = false) => {
    if (connectivity !== 'online') return
    const requestId = ++lookupRequest.current
    setIsLookingUp(true)
    setError(null)
    try {
      const nextDevices = await onLoadDevices(customer.id)
      if (lookupRequest.current !== requestId) return
      if (selectedCustomerId.current !== customer.id) {
        setSelectedDevice(null)
        setFieldValues({})
        setModel('')
        setModelQuery('')
        setCategoryId(null)
      }
      selectedCustomerId.current = customer.id
      setSelectedCustomer(customer)
      setDevices(nextDevices)
      if (created) {
        setCustomerQuery(customer.displayName)
        setCustomers([customer])
        setSearchedEmpty(false)
      }
      if (isQuick && !categoryId) goTo('issue')
      else if (categories.length === 1) chooseCategory(categories[0])
      else goTo('category')
    } catch {
      if (lookupRequest.current === requestId) {
        setError(t(created ? 'repairs.intake.customerSavedOffline' : 'repairs.messages.deviceLoadFailed'))
      }
    } finally {
      if (lookupRequest.current === requestId) setIsLookingUp(false)
    }
  }

  // Only select a newly added customer once the server recognises the ID.
  const selectCreatedCustomer = async (created: { id?: unknown; name?: unknown } | null | undefined) => {
    setIsAddingCustomer(false)
    const createdId = typeof created?.id === 'string' ? created.id : null
    const createdName = typeof created?.name === 'string' ? created.name.trim() : ''
    if (!createdId || !createdName || connectivity !== 'online') {
      setError(t('repairs.intake.customerSavedOffline'))
      return
    }
    await chooseCustomer({ id: createdId, displayName: createdName }, true)
  }

  // The model belongs to this customer's item only. This never edits the Admin catalog.
  const createDevice = async (item: RepairIntakeCategory, customerId: string) => {
    const requestId = ++lookupRequest.current
    const deviceId = createSecureRepairId()
    if (!deviceId || connectivity !== 'online') return null
    setIsLookingUp(true)
    const color = item.fields.find(field => field.kind === 'color')
    try {
      const nextDevices = await onCreateDevice({
        customerId, deviceId, label: model, deviceType: item.name,
        manufacturer: null, model, variant: null, storageCapacity: null,
        color: color ? nullable(fieldValues[color.label] ?? '') : null,
      })
      if (lookupRequest.current !== requestId || selectedCustomerId.current !== customerId) return null
      const created = nextDevices.find(device => device.id === deviceId)
      if (!created) return null
      setDevices(nextDevices)
      setSelectedDevice(created)
      return created
    } catch {
      return null
    } finally {
      if (lookupRequest.current === requestId) setIsLookingUp(false)
    }
  }

  const chooseAnonymousMode = () => {
    setPage('issue')
    lookupRequest.current += 1
    selectedCustomerId.current = null
    setIsLookingUp(false)
    setIsAnonymous(true)
    setSelectedCustomer(null)
    setSelectedDevice(null)
    setDevices([])
    setCategoryId(null)
    setFieldValues({})
    setModel('')
    setModelQuery('')
  }

  const choosePreference = async (selection: CustomerMessagingPreferenceSelection) => {
    const customerId = selectedCustomer?.id ?? null
    if (
      !customerId
      || connectivity !== 'online'
      || messagingAssignment === null
      || messagingAssignment !== currentCustomerMessagingAssignment()
      || preferenceWorkspace?.customerId !== customerId
      || !preferenceWorkspace.permissions.link
      || preferenceWorkspace.operationalLocked
      || preferenceOperation.current !== null
    ) return

    const requestId = ++preferenceRequest.current
    preferenceOperation.current = requestId
    setPreferenceBusy(true)
    setPreferenceError(null)
    try {
      await customerMessagingService.preference({ customerId, ...selection })
      if (preferenceRequest.current !== requestId || selectedCustomerId.current !== customerId
        || messagingAssignment !== currentCustomerMessagingAssignment()) return
      const nextWorkspace = await customerMessagingService.history(customerId)
      if (preferenceRequest.current === requestId && selectedCustomerId.current === customerId
        && nextWorkspace.customerId === customerId && messagingAssignment === currentCustomerMessagingAssignment()) {
        setPreferenceWorkspace(nextWorkspace)
      }
    } catch (error) {
      if (preferenceRequest.current === requestId && selectedCustomerId.current === customerId) {
        if (messagingRefusalText(error)) setPreferenceWorkspace(null)
        setPreferenceError('customerMessaging.preferenceFailed')
      }
    } finally {
      if (preferenceOperation.current === requestId) preferenceOperation.current = null
      if (preferenceRequest.current === requestId) setPreferenceBusy(false)
    }
  }

  const submit = async (event: React.FormEvent) => {
    event.preventDefault()
    if (isSubmitting || isLookingUp || saving.current) return
    if (page === 'customer') return searchCustomers()
    if (page !== 'issue') return
    if (!isQuick && !title.trim()) return
    if (!settings || (isQuick && !settings.quickServiceEnabled)) {
      setError(t('repairs.messages.settingsUnavailable'))
      return
    }
    if (!category && (!isQuick || categoryId)) {
      setError(t('repairs.intake.noCategories'))
      return
    }
    const fullNotes = category ? repairIntakeNotes(category, fieldValues, notes) : notes.trim()
    if (fullNotes.length > 5000) {
      setError(t('repairs.intake.notesTooLong'))
      return
    }
    if (category && !selectedDevice && (!model.trim() || !selectedCustomer || connectivity !== 'online')) {
      setError(t('repairs.messages.deviceCreateFailed'))
      return
    }
    let device = selectedDevice
    if (category && !device && selectedCustomer) {
      saving.current = true
      device = await createDevice(category, selectedCustomer.id)
      saving.current = false
      if (!device) {
        setError(t('repairs.messages.deviceCreateFailed'))
        return
      }
    }
    const intake = {
      intakeMode: isQuick ? 'quick_service' as const : 'standard' as const,
      isAnonymous: isQuick && isAnonymous,
      customerId: isQuick && isAnonymous ? null : selectedCustomer?.id ?? null,
      customerDeviceId: isQuick && isAnonymous ? null : device?.id ?? null,
    }
    const policy = validateRepairIntakePolicy(
      intake,
      settings ? { quickServiceEnabled: settings.quickServiceEnabled } : null,
    )
    if (!policy.ok) {
      setError(policyMessage(policy.code, t))
      return
    }

    setError(null)
    const repairId = createSecureRepairId()
    if (!repairId) {
      setError(t('repairs.messages.secureIdUnavailable'))
      return
    }
    saving.current = true
    try {
      await onSubmit({
        repairId,
        command: {
          command: 'create_intake',
          payload: {
            intake_mode: intake.intakeMode,
            is_anonymous: intake.isAnonymous,
            customer_id: intake.customerId,
            customer_device_id: intake.customerDeviceId,
            priority,
            currency: settings.currency,
            title: nullable(title),
            intake_notes: nullable(fullNotes),
            due_at: dueAt ? new Date(dueAt).toISOString() : defaultRepairDueAt(settings.defaultSlaHours),
          },
        },
      })
      discardDraft()
    } catch (error) {
      setError(t(String(error).includes('MODULE_REQUIRED')
        ? 'roomWorkflow.moduleRequired' : 'repairs.messages.commandFailed'))
    } finally {
      saving.current = false
    }
  }

  const backPage: IntakePage = page === 'issue' && !category ? 'customer'
    : page === 'issue' ? 'device'
    : page !== 'category' && categories.length !== 1 ? 'category' : 'customer'
  const modalTitle = page === 'customer' ? t('repairs.intake.customerSearch')
    : page === 'category' ? t('repairs.intake.category')
    : page === 'device' ? t('repairs.intake.chooseModel')
    : isQuick ? t('repairs.quickService') : t('repairs.intake.details')
  const busy = isSubmitting || saving.current
  const goTo = (to: IntakePage) => {
    setError(null)
    setPage(to)
  }
  if (intakeUnavailable) {
    return (
      <LiquidGlassModal isOpen={isOpen} onClose={onClose} title={t('repairs.title')} size="sm" closeDisabled={busy}>
        <p role="status" className="pos-glass-form-card p-3! text-sm">
          {t(settings ? 'repairs.messages.quickServiceOff' : 'repairs.messages.settingsUnavailable')}
        </p>
        <button type="button" disabled className="liquid-glass-modal-button mt-3 min-h-11 px-4 opacity-50">{t('repairs.actions.create')}</button>
      </LiquidGlassModal>
    )
  }
  return (
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={() => {
        if (busy) return
        if (selectedCustomer && draftScope && onLater && !isLookingUp) pauseIntake()
        else { discardDraft(); onClose() }
      }}
      title={modalTitle}
      size={page === 'issue' || (page === 'category' && categories.length > 2) ? 'md' : 'sm'}
      className="max-h-[94vh]! [&_.liquid-glass-modal-header]:border-b-0"
      closeDisabled={busy}
    >
      <form className="space-y-3 p-1 liquid-glass-modal-text" onSubmit={submit}>
        {resumed && <div className="flex flex-wrap items-center justify-between gap-2 text-sm">
          <span>{t('repairs.guide.draft')}</span>
          <button type="button" disabled={isLookingUp || isSubmitting} className="pos-glass-field min-h-11 px-4" onClick={() => { discardDraft(); resetIntake() }}>{t('repairs.guide.startOver')}</button>
        </div>}
        <AnimatePresence initial={false}>{isQuick && (
          <motion.div key="glass-reveal-1" {...revealMotion}><fieldset disabled={busy} className="pos-glass-form-card p-3!">
            <legend className="px-1 text-sm font-semibold">{t('repairs.intake.mode')}</legend>
            <div className="mt-2 flex flex-wrap gap-4">
              <label className="flex min-h-11 items-center gap-2">
                <input type="radio" name="quick-customer-mode" checked={isAnonymous} onChange={chooseAnonymousMode} />
                {t('repairs.intake.anonymous')}
              </label>
              <label className="flex min-h-11 items-center gap-2">
                <input type="radio" name="quick-customer-mode" checked={!isAnonymous} onChange={() => { setIsAnonymous(false); goTo('customer') }} />
                {t('repairs.intake.linked')}
              </label>
            </div>
            <AnimatePresence initial={false}>{isAnonymous && <motion.div key="glass-reveal-2" {...revealMotion}><p className="mt-2 text-sm liquid-glass-modal-text-muted">{t('repairs.intake.anonymousHelp')}</p></motion.div>}</AnimatePresence>
          </fieldset></motion.div>
        )}</AnimatePresence>

        <AnimatePresence initial={false}>{!hasSecureUuid && (
          <motion.div key="glass-reveal-4" {...revealMotion}><p role="alert" className="pos-glass-form-card p-3! text-sm">
            {t('repairs.messages.secureIdUnavailable')}
          </p></motion.div>
        )}</AnimatePresence>

        {!isAnonymous && <fieldset disabled={busy} className="space-y-3">
          {connectivity !== 'online' && <p role="status" className="pos-glass-form-card p-3! text-sm">
            {t('repairs.messages.selectorOnline')}
          </p>}
          {page !== 'customer' && selectedCustomer && <div className="flex flex-wrap gap-2">
            <button type="button" aria-pressed="true" disabled={connectivity !== 'online'} onClick={() => goTo('customer')}
              className="pos-glass-tap-card inline-flex min-h-11 flex-1 items-center gap-2 px-3 text-left font-semibold wrap-anywhere aria-pressed:bg-(--pos-s-sel-bg) aria-pressed:text-(--pos-s-sel-fg)">
              <UserRound size={18} className="shrink-0" aria-hidden />{selectedCustomer.displayName}
              <Pencil className="ml-auto shrink-0" size={16} aria-hidden />
            </button>
            {page === 'issue' && category && <button type="button" disabled={connectivity !== 'online'} onClick={() => goTo('device')}
              className="pos-glass-tap-card inline-flex min-h-11 flex-1 items-center gap-2 px-3 text-left font-semibold wrap-anywhere">
              <CategoryIcon size={18} className="shrink-0" aria-hidden />
              <span>{selectedDevice ? deviceLabel(selectedDevice) : model}<small className="block font-normal">{category.name}</small></span>
              <Pencil className="ml-auto shrink-0" size={16} aria-hidden />
            </button>}
            {page === 'issue' && isQuick && !categoryId && <button type="button" disabled={connectivity !== 'online'}
              onClick={() => goTo('category')} className="pos-glass-tap-card min-h-11 flex-1 px-3 font-semibold">
              {t('repairs.intake.newDevice')}
            </button>}
          </div>}
          {page === 'customer' && <>
              <div className="flex items-center gap-2">
                <input
                  autoFocus
                  aria-label={t('repairs.intake.customerSearch')}
                  type="search"
                  placeholder={t('repairs.intake.findCustomer')}
                  maxLength={100}
                  value={customerQuery}
                  onKeyDown={event => {
                    if (event.key === 'Enter') { event.preventDefault(); void searchCustomers() }
                  }}
                  onChange={event => {
                    const query = event.target.value
                    lookupRequest.current += 1
                    setIsLookingUp(false)
                    setCustomers([])
                    setCustomerQuery(query)
                    setSearchedEmpty(false)
                  }}
                  disabled={connectivity !== 'online'}
                  className="min-h-12 min-w-0 flex-1 pos-glass-field px-3"
                />
                <button type="button" aria-label={t('repairs.intake.searchCustomers')} onClick={() => void searchCustomers()}
                  disabled={connectivity !== 'online' || isLookingUp || !customerQuery.trim()}
                  className="pos-glass-field inline-flex size-12 items-center justify-center disabled:opacity-50">
                  <Search aria-hidden size={20} />
                </button>
              </div>
              <button type="button" onClick={() => setIsAddingCustomer(true)}
                disabled={connectivity !== 'online' || isLookingUp}
                className="liquid-glass-modal-button pos-modal-primary inline-flex min-h-12 w-full items-center justify-center gap-2 px-4 font-semibold disabled:opacity-50">
                <UserPlus aria-hidden size={18} />{t('repairs.intake.newCustomer')}
              </button>
              {searchedEmpty && <p role="status" className="text-sm liquid-glass-modal-text-muted">{t('repairs.intake.noCustomerFound')}</p>}
              {isLookingUp && <p role="status" className="text-sm liquid-glass-modal-text-muted">{t('common.loading')}</p>}
              {customers.length > 0 && <ul aria-label={t('repairs.intake.customerResults')} className="max-h-[42vh] space-y-2 overflow-y-auto p-1">
                {customers.map(customer => <li key={customer.id}>
                  <button type="button" disabled={connectivity !== 'online'} aria-pressed={selectedCustomer?.id === customer.id}
                    onClick={() => void chooseCustomer(customer)}
                    className="pos-glass-tap-card flex min-h-12 w-full items-center gap-2 p-3 text-left font-semibold aria-pressed:bg-(--pos-s-sel-bg) aria-pressed:text-(--pos-s-sel-fg)">
                    <UserRound aria-hidden size={18} />{customer.displayName}
                  </button>
                </li>)}
              </ul>}
          </>}
          {page === 'category' && <CategoryPicker categories={categories} onSelect={chooseCategory} />}
          {page === 'device' && category && <ModelPicker category={category} devices={devices} query={modelQuery} onQuery={setModelQuery}
            onSelect={(name, device) => {
              if (device?.id !== selectedDevice?.id || name !== model) setFieldValues({})
              setSelectedDevice(device)
              setModel(name)
              goTo('issue')
            }} />}
        </fieldset>}

        {messagingAssignment !== null && <AnimatePresence initial={false}>{selectedCustomer && connectivity === 'online' && (preferenceWorkspace?.customerId === selectedCustomer.id || preferenceError) && (
          <motion.div key="glass-reveal-11" {...revealMotion}><section className="pos-glass-form-card space-y-2" aria-label={t('customerMessaging.preferenceTitle')}>
            <AnimatePresence initial={false}>{preferenceError && (
              <motion.div key="glass-reveal-12" {...revealMotion}><p role={preferenceError === 'customerMessaging.preferenceFailed' ? 'alert' : 'status'}
                className="pos-glass-form-card p-3! text-sm">
                {t(preferenceError)}
              </p></motion.div>
            )}</AnimatePresence>
            {preferenceWorkspace && (
              <CustomerMessagingPreferencePicker workspace={preferenceWorkspace} busy={preferenceBusy}
                onSelect={(selection) => void choosePreference(selection)} />
            )}
          </section></motion.div>
        )}</AnimatePresence>}

        {page === 'issue' && <fieldset disabled={busy} className="pos-enter grid gap-3 sm:grid-cols-2">
          {category && <IntakeFields category={category} device={selectedDevice} values={fieldValues} onChange={setFieldValues} />}
          <label className="text-sm font-semibold liquid-glass-modal-text-muted sm:col-span-2">
            {isQuick ? t('repairs.intake.title') : t('repairs.intake.fault')}
            <input required={!isQuick} value={title} maxLength={200} onChange={event => setTitle(event.target.value)} className="mt-1 min-h-11 w-full pos-glass-field px-3" />
          </label>
          {!!category?.issues.length && <div className="flex flex-wrap gap-2 sm:col-span-2">
            {category.issues.map(issue => <button type="button" key={issue} aria-pressed={issue === title}
              onClick={() => setTitle(issue)} className="pos-glass-tap-card min-h-11 px-3 text-sm font-semibold wrap-anywhere aria-pressed:bg-(--pos-s-sel-bg) aria-pressed:text-(--pos-s-sel-fg)">
              {issue}
            </button>)}
          </div>}
          <label className="text-sm font-semibold liquid-glass-modal-text-muted">{t('repairs.filters.priority')}<select value={priority} onChange={(event) => setPriority(event.target.value as RepairPriority)} className="mt-1 min-h-11 w-full pos-glass-field px-3">{(['low', 'normal', 'high', 'urgent'] as RepairPriority[]).map((item) => <option key={item} value={item}>{t(`repairs.priority.${item}`)}</option>)}</select></label>
          <label className="text-sm font-semibold liquid-glass-modal-text-muted">{t('repairs.fields.dueAt')}<KitDateField type="datetime-local" value={dueAt} onChange={(event) => setDueAt(event.target.value)} className="mt-1 min-h-11 w-full pos-glass-field px-3" />
            {!dueAt && settings?.defaultSlaHours ? <span className="mt-1 block text-xs font-normal">{t('repairs.intake.dueDefault', { hours: settings.defaultSlaHours })}</span> : null}
          </label>
          <label className="text-sm font-semibold liquid-glass-modal-text-muted sm:col-span-2">{t('repairs.fields.intakeNotes')}<textarea value={notes} onChange={(event) => setNotes(event.target.value)} rows={2} maxLength={5000} className="mt-1 min-h-11 w-full pos-glass-field p-3" /></label>
        </fieldset>}

        <AnimatePresence initial={false}>{error && <motion.div key="glass-reveal-13" {...revealMotion}><p role="alert" className="rounded-xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-3 text-sm text-red-800 dark:text-red-200">{error}</p></motion.div>}</AnimatePresence>

        <div className="flex flex-wrap items-center justify-end gap-3 pt-2">
          <AnimatePresence initial={false}>{isSubmitting && <motion.div key="glass-reveal-14" {...revealMotion}><p id="repair-intake-submit-reason" role="status" className="w-full text-right text-xs liquid-glass-modal-text-muted">{t('repairs.messages.submitInProgress')}</p></motion.div>}</AnimatePresence>
          {!isAnonymous && page !== 'customer' && <button type="button" disabled={isLookingUp || isSubmitting || connectivity !== 'online'} onClick={() => goTo(backPage)} className="liquid-glass-modal-button mr-auto inline-flex min-h-11 items-center gap-2 px-4 font-semibold disabled:opacity-50"><ArrowLeft aria-hidden size={16} />{t('common.back')}</button>}
          {draftScope && onLater && (page !== 'customer' || selectedCustomer) && <button type="button" disabled={isLookingUp || isSubmitting} onClick={pauseIntake} className="liquid-glass-modal-button inline-flex min-h-11 items-center gap-2 px-4 font-semibold disabled:opacity-50"><Clock3 aria-hidden size={16}/>{t('repairs.guide.later')}</button>}
          {(page === 'device' || page === 'category') && isQuick && <button type="button" disabled={isLookingUp || isSubmitting} onClick={() => { setSelectedDevice(null); setCategoryId(null); setFieldValues({}); setModel(''); goTo('issue') }} className="liquid-glass-modal-button min-h-11 px-4 font-semibold">{t('repairs.guide.noDevice')}</button>}
          {page === 'issue' && <button type="submit" disabled={busy || isLookingUp || !hasSecureUuid || (!isQuick && (!category || !title.trim())) || (!!categoryId && !category) || (category && !selectedDevice && connectivity !== 'online')} className="liquid-glass-modal-button pos-modal-primary min-h-12 px-4 font-semibold disabled:opacity-50">{t('repairs.actions.create')}</button>}
        </div>
      </form>
      <AddCustomerModal
        isOpen={isAddingCustomer}
        onClose={() => setIsAddingCustomer(false)}
        onCustomerAdded={(created) => void selectCreatedCustomer(created)}
        initialPhone={/^[+\d][\d\s-]{5,}$/.test(customerQuery.trim()) ? customerQuery.trim() : undefined}
        mode="new"
        requireDeliveryAddress={false}
      />
    </LiquidGlassModal>
  )
}
