/**
 * ReservationForm Component
 * 
 * Form for creating new reservations with customer details and table assignment.
 * 
 * Requirements:
 * - 4.1: Require customer name, phone number, reservation time, and number of guests
 * - 4.2: Validate that selected table has sufficient capacity for party size
 * 
 * **Feature: pos-tables-reservations-sync, Property 4: Reservation Capacity Validation**
 * **Validates: Requirements 4.2**
 */

import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import React, { memo, useState, useCallback, useEffect, useMemo, useRef } from 'react';
import { useI18n } from '../../contexts/i18n-context';
import type { RestaurantTable } from '../../types/tables';
import { reservationsService, type Reservation } from '../../services/ReservationsService';
import { useSystemClock } from '../../hooks/useSystemClock';
import { parseLocalDateString, toLocalDateString } from '../../utils/date';
import { renderModalPortal } from '../../utils/render-modal-portal';
import { formatTableDisplayNumber } from '../../utils/table-display';
import { formatDate, formatTime } from '../../utils/format';
import {
  resolveReservationStart,
  selectUpcomingTableReservations,
} from '../../utils/reservationFormWarnings';
import { buildReservationDays, buildReservationSlots } from '../../utils/reservationAvailability';
import { X, Calendar, Clock, Users, Phone, User, MessageSquare, AlertCircle, AlertTriangle, Minus, Plus } from 'lucide-react';
import { KitDateField } from '../ui/KitDateField';
import './reservation-form.css';

export interface CreateReservationDto {
  customerName: string;
  customerPhone: string;
  reservationTime: Date;
  partySize: number;
  specialRequests?: string;
  tableId: string;
}

export interface ReservationFormProps {
  tableId: string;
  tableCapacity: number;
  tableNumber: string | number;
  initialReservation?: Reservation | null;
  onSubmit: (data: CreateReservationDto) => Promise<void>;
  onCancel: () => void;
  isOpen: boolean;
}

export interface ReservationFormErrors {
  customerName?: string;
  customerPhone?: string;
  reservationDate?: string;
  reservationTime?: string;
  partySize?: string;
}

/**
 * Validates that party size does not exceed table capacity
 * 
 * **Feature: pos-tables-reservations-sync, Property 4: Reservation Capacity Validation**
 * **Validates: Requirements 4.2**
 * 
 * @param partySize - Number of guests
 * @param tableCapacity - Maximum capacity of the table
 * @returns true if valid, false if party size exceeds capacity
 */
export function validateCapacity(partySize: number, tableCapacity: number): boolean {
  return partySize > 0 && partySize <= tableCapacity;
}

/**
 * Validates phone number format (basic validation)
 * @param phone - Phone number string
 * @returns true if valid format
 */
export function validatePhone(phone: string): boolean {
  // Allow digits, spaces, dashes, plus, and parentheses
  const phoneRegex = /^[\d\s\-\+\(\)]{7,20}$/;
  return phoneRegex.test(phone.trim());
}

/**
 * ReservationForm - Form for creating new reservations
 * 
 * Collects customer information and validates against table capacity.
 */
export const ReservationForm: React.FC<ReservationFormProps> = memo(({
  tableId,
  tableCapacity,
  tableNumber,
  initialReservation = null,
  onSubmit,
  onCancel,
  isOpen
}) => {
  const { t } = useI18n();
  const now = useSystemClock();
  const nowRef = useRef(now);
  nowRef.current = now;
  const isEditing = Boolean(initialReservation);

  // Form state
  const [customerName, setCustomerName] = useState('');
  const [customerPhone, setCustomerPhone] = useState('');
  const [reservationDate, setReservationDate] = useState('');
  const [reservationTime, setReservationTime] = useState('');
  const [partySize, setPartySize] = useState(2);
  const [specialRequests, setSpecialRequests] = useState('');
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [errors, setErrors] = useState<ReservationFormErrors>({});
  
  // Conflict checking state
  const [conflictingReservations, setConflictingReservations] = useState<Reservation[]>([]);
  const [isCheckingConflicts, setIsCheckingConflicts] = useState(false);
  const [showConflictWarning, setShowConflictWarning] = useState(false);
  const [existingReservations, setExistingReservations] = useState<Reservation[]>([]);

  // Load existing reservations for this table on mount (kept raw; the displayed
  // warning derives the relevant upcoming subset below).
  useEffect(() => {
    if (isOpen && tableId) {
      reservationsService.getReservationsForTable(tableId).then((reservations) => {
        setExistingReservations(reservations);
      });
    }
  }, [isOpen, tableId]);

  // Only warn about reservations that are still relevant (today or future),
  // excluding the one being edited - never stale past pending/confirmed rows.
  const upcomingReservations = useMemo(
    () =>
      selectUpcomingTableReservations(existingReservations, {
        now,
        excludeId: initialReservation?.id ?? null,
      }),
    [existingReservations, now, initialReservation?.id],
  );

  useEffect(() => {
    if (!isOpen) {
      return;
    }

    if (initialReservation) {
      setCustomerName(initialReservation.customerName || '');
      setCustomerPhone(initialReservation.customerPhone || '');
      setReservationDate(
        initialReservation.reservationDate ||
          toLocalDateString(new Date(initialReservation.reservationDatetime)),
      );
      setReservationTime(String(initialReservation.reservationTime || '').slice(0, 5));
      setPartySize(Math.max(1, Number(initialReservation.partySize || 1)));
      setSpecialRequests(initialReservation.specialRequests || '');
      setErrors({});
      return;
    }

    setCustomerName('');
    setCustomerPhone('');
    // Today is the usual answer, and its times with the table's availability show at once.
    setReservationDate(toLocalDateString(nowRef.current));
    setReservationTime('');
    setPartySize(Math.max(1, Math.min(2, tableCapacity || 2)));
    setSpecialRequests('');
    setErrors({});
  }, [
    isOpen,
    initialReservation,
    tableCapacity,
  ]);

  // Check for conflicts when date/time changes
  useEffect(() => {
    if (reservationDate && reservationTime && tableId) {
      setIsCheckingConflicts(true);
      reservationsService.checkReservationConflicts(tableId, reservationDate, reservationTime)
        .then((conflicts) => {
          const activeConflicts = conflicts.filter(
            (reservation) => reservation.id !== initialReservation?.id,
          );
          setConflictingReservations(activeConflicts);
          setShowConflictWarning(activeConflicts.length > 0);
        })
        .finally(() => setIsCheckingConflicts(false));
    } else {
      setConflictingReservations([]);
      setShowConflictWarning(false);
    }
  }, [reservationDate, reservationTime, tableId, initialReservation?.id]);

  // The table's own availability for the day strip and the time grid (founder 11/11/2026).
  // Presentation only: the conflict check above and the server stay authoritative.
  const reservationDays = useMemo(
    () => buildReservationDays({ reservations: existingReservations, now, excludeId: initialReservation?.id ?? null }),
    [existingReservations, now, initialReservation?.id],
  );
  const reservationSlots = useMemo(
    () => buildReservationSlots({
      date: reservationDate,
      reservations: existingReservations,
      now,
      excludeId: initialReservation?.id ?? null,
    }),
    [reservationDate, existingReservations, now, initialReservation?.id],
  );

  // Get minimum date (today)
  const todayDate = toLocalDateString(now);
  const minDate = isEditing && reservationDate && reservationDate < todayDate
    ? reservationDate
    : todayDate;

  // Validate form
  const validateForm = useCallback((): boolean => {
    const newErrors: ReservationFormErrors = {};

    // Customer name is required (Requirements 4.1)
    if (!customerName.trim()) {
      newErrors.customerName = t('reservationForm.errors.nameRequired', { 
        defaultValue: 'Customer name is required' 
      });
    }

    // Phone number is required and must be valid (Requirements 4.1)
    if (!customerPhone.trim()) {
      newErrors.customerPhone = t('reservationForm.errors.phoneRequired', { 
        defaultValue: 'Phone number is required' 
      });
    } else if (!validatePhone(customerPhone)) {
      newErrors.customerPhone = t('reservationForm.errors.phoneInvalid', { 
        defaultValue: 'Please enter a valid phone number' 
      });
    }

    // Reservation date is required (Requirements 4.1)
    if (!reservationDate) {
      newErrors.reservationDate = t('reservationForm.errors.dateRequired', { 
        defaultValue: 'Reservation date is required' 
      });
    }

    // Reservation time is required (Requirements 4.1)
    if (!reservationTime) {
      newErrors.reservationTime = t('reservationForm.errors.timeRequired', { 
        defaultValue: 'Reservation time is required' 
      });
    }

    // Party size must be valid and within capacity (Requirements 4.1, 4.2)
    if (partySize < 1) {
      newErrors.partySize = t('reservationForm.errors.partySizeMin', { 
        defaultValue: 'Party size must be at least 1' 
      });
    } else if (!validateCapacity(partySize, tableCapacity)) {
      newErrors.partySize = t('reservationForm.errors.partySizeExceedsCapacity', { 
        defaultValue: 'Party size exceeds table capacity of {{capacity}}',
        capacity: tableCapacity
      });
    }

    setErrors(newErrors);
    return Object.keys(newErrors).length === 0;
  }, [customerName, customerPhone, reservationDate, reservationTime, partySize, tableCapacity, t]);

  // Clear a single field's validation error as soon as the user edits it, so a
  // required-field error does not stay active after a value has been entered.
  const clearFieldError = useCallback((field: keyof ReservationFormErrors) => {
    setErrors((prev) => (prev[field] ? { ...prev, [field]: undefined } : prev));
  }, []);

  // Another day has other times: a time of the grid that is gone or reserved there is dropped,
  // a typed time is kept (the conflict check speaks for it).
  const selectReservationDay = useCallback((date: string) => {
    setReservationDate(date);
    clearFieldError('reservationDate');
    setReservationTime((current) => {
      if (!current || !/^\d{2}:(00|30)$/.test(current)) return current;
      const slot = buildReservationSlots({
        date,
        reservations: existingReservations,
        now: nowRef.current,
        excludeId: initialReservation?.id ?? null,
      }).find((candidate) => candidate.time === current);
      return slot?.state === 'free' ? current : '';
    });
  }, [clearFieldError, existingReservations, initialReservation?.id]);

  // Handle form submission
  const handleSubmit = useCallback(async (e: React.FormEvent) => {
    e.preventDefault();

    if (!validateForm()) {
      return;
    }

    setIsSubmitting(true);

    try {
      // Combine date and time into a Date object
      const reservationDateTime = new Date(`${reservationDate}T${reservationTime}`);

      await onSubmit({
        customerName: customerName.trim(),
        customerPhone: customerPhone.trim(),
        reservationTime: reservationDateTime,
        partySize,
        specialRequests: specialRequests.trim(),
        tableId,
      });
    } catch (error) {
      console.error(isEditing ? 'Failed to update reservation:' : 'Failed to create reservation:', error);
    } finally {
      setIsSubmitting(false);
    }
  }, [validateForm, customerName, customerPhone, reservationDate, reservationTime, partySize, specialRequests, tableId, onSubmit]);

  // Reset form
  const resetForm = useCallback(() => {
    setCustomerName('');
    setCustomerPhone('');
    setReservationDate('');
    setReservationTime('');
    setPartySize(2);
    setSpecialRequests('');
    setErrors({});
  }, []);

  // Handle cancel
  const dialogRef = useRef<HTMLDivElement>(null);

  const handleCancel = useCallback(() => {
    resetForm();
    onCancel();
  }, [resetForm, onCancel]);

  // Escape closes the reservation form, matching the rest of the app-level POS modals.
  // Only the topmost [role="dialog"] responds, so a dialog opened above this form closes
  // first and an underlying modal (e.g. TableActionModal) is never dismissed instead.
  // This routes through handleCancel (reset + onCancel) and never submits/creates.
  useEffect(() => {
    if (!isOpen) {
      return;
    }
    const handleEscape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') {
        return;
      }
      const dialogs = Array.from(document.querySelectorAll('[role="dialog"]'));
      if (dialogs.length > 0 && dialogs[dialogs.length - 1] !== dialogRef.current) {
        return;
      }
      event.preventDefault();
      handleCancel();
    };
    document.addEventListener('keydown', handleEscape);
    return () => document.removeEventListener('keydown', handleEscape);
  }, [isOpen, handleCancel]);

  // Customer, day and time are on screen from the start; the notes reveal once a day and a time
  // are set, and everything shows for edits and validation failures (founder 11/11/2026).
  const reduceMotion = useReducedMotion();
  const dayHighlight = React.useId();
  const daysRef = useRef<HTMLDivElement>(null);

  // Keep an edited or calendar-picked day inside the horizontal fade without
  // moving the rest of the form or replaying the notes reveal.
  useEffect(() => {
    const row = daysRef.current;
    const selected = row?.querySelector<HTMLButtonElement>('[aria-pressed="true"]');
    if (!isOpen || !row || !selected || row.scrollWidth <= row.clientWidth) return;
    const start = selected.offsetLeft;
    const end = start + selected.offsetWidth;
    const inset = 48;
    if (start < row.scrollLeft + inset || end > row.scrollLeft + row.clientWidth - inset) {
      row.scrollTo({
        left: (start + end - row.clientWidth) / 2,
        behavior: reduceMotion ? 'instant' : 'smooth',
      });
    }
  }, [isOpen, reservationDate, reduceMotion]);

  const showAllStages = isEditing || Object.values(errors).some(Boolean);
  const showNotesStage = showAllStages || Boolean(reservationDate && reservationTime);
  const notesStageRef = useRef<HTMLDivElement>(null);
  const previousNotesStage = useRef(showNotesStage);
  useEffect(() => {
    if (!isOpen) {
      previousNotesStage.current = showNotesStage;
      return;
    }
    const revealed = showNotesStage && !previousNotesStage.current;
    previousNotesStage.current = showNotesStage;
    if (showAllStages || !revealed) return;
    const timer = window.setTimeout(() => notesStageRef.current?.scrollIntoView(
      { block: 'nearest', behavior: reduceMotion ? 'instant' : 'smooth' },
    ), reduceMotion ? 0 : 240);
    return () => window.clearTimeout(timer);
  }, [isOpen, showAllStages, showNotesStage, reduceMotion]);
  const revealMotion = {
    initial: reduceMotion || showAllStages ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion || showAllStages ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion || showAllStages ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion || showAllStages ? 0 : 0.24, duration: 0 } },
  };

  if (!isOpen) return null;

  // Check if party size exceeds capacity for warning display
  const capacityWarning = partySize > tableCapacity;

  return renderModalPortal(
    <div className="fixed inset-0 z-1200 flex items-center justify-center p-3 sm:p-6">
      {/* Backdrop */}
      <div
        className="absolute inset-0 pos-glass-scrim"
        onClick={handleCancel}
      />

      {/* Modal -- shared liquid-glass shell so the reservation form matches the TableSelector /
          TableActionModal / Settings glass modals: premium blurred translucent glass, 28px rounded
          corners, soft edge/glow, shared open animation. Portal/z-[1200]/Escape behaviour is unchanged. */}
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby="reservation-form-title"
        data-reservation-form
        className="liquid-glass-modal-shell relative flex w-full max-h-full flex-col pos-service-window"
      >
        {/* Header (shared glass header/title/close tokens; lucide X, labelled close) */}
        <div className="liquid-glass-modal-header pos-glass-header--plain">
          <div className="reservation-heading">
            <span className="reservation-heading-icon" aria-hidden="true"><Calendar /></span>
            <div>
              <h2 id="reservation-form-title" className="liquid-glass-modal-title">
                {isEditing
                  ? t('reservationForm.editTitle', { defaultValue: 'Edit Reservation' })
                  : t('reservationForm.title', { defaultValue: 'New Reservation' })}
              </h2>
              <p className="mt-1 text-sm liquid-glass-modal-text-muted">
                {t('reservationForm.subtitle', {
                  // Same shared display label as the dashboard/TableActionModal
                  // (e.g. "#TP01"). The locale string no longer adds its own "#".
                  tableNumber: formatTableDisplayNumber(tableNumber),
                  capacity: tableCapacity,
                  guests: t('reservationForm.guests', { count: tableCapacity }),
                })}
              </p>
            </div>
          </div>
          <button
            type="button"
            onClick={handleCancel}
            className="liquid-glass-modal-close active:scale-95"
            aria-label={t('common.actions.close', { defaultValue: 'Close' })}
          >
            <X className="w-5 h-5" />
          </button>
        </div>

        {/* Form */}
        <form onSubmit={handleSubmit} className="flex min-h-0 flex-1 flex-col">
          {/* Scrollable body (glass content, hidden scrollbar) keeps header/footer from clipping */}
          <div className="liquid-glass-modal-content scrollbar-hide pos-progressive-form flex-1 min-h-0 overflow-y-auto reservation-body">
            {/* Who: one frosted card (founder redesign, 11/11/2026) */}
            <div className="pos-service-group reservation-contact">
              <h3 className="sr-only">
                {t('appointments.modal.customer', { defaultValue: 'Customer' })}
              </h3>
              {/* Customer Name - Required (Requirements 4.1) */}
              <div>
                <label htmlFor="reservation-customer-name" className="reservation-label">
                  <User className="h-4 w-4" aria-hidden="true" />
                  {t('reservationForm.customerName', { defaultValue: 'Customer Name' })} *
                </label>
                <input
                  id="reservation-customer-name"
                  aria-invalid={Boolean(errors.customerName)}
                  type="text"
                  value={customerName}
                  onChange={(e) => { setCustomerName(e.target.value); clearFieldError('customerName'); }}
                  placeholder={t('reservationForm.customerNamePlaceholder', { defaultValue: 'Enter customer name' })}
                  className={`liquid-glass-modal-input pos-service-field min-w-0 w-full ${errors.customerName ? 'border-red-500!' : ''}`}
                />
                {errors.customerName && (
                  <p className="mt-1 text-sm text-red-500 flex items-center gap-1">
                    <AlertCircle className="w-3 h-3" />
                    {errors.customerName}
                  </p>
                )}
              </div>

              {/* Phone Number - Required (Requirements 4.1) */}
              <div>
                <label htmlFor="reservation-customer-phone" className="reservation-label">
                  <Phone className="h-4 w-4" aria-hidden="true" />
                  {t('reservationForm.phone', { defaultValue: 'Phone Number' })} *
                </label>
                <input
                  id="reservation-customer-phone"
                  aria-invalid={Boolean(errors.customerPhone)}
                  type="tel"
                  value={customerPhone}
                  onChange={(e) => { setCustomerPhone(e.target.value); clearFieldError('customerPhone'); }}
                  placeholder={t('reservationForm.phonePlaceholder', { defaultValue: '+30 XXX XXX XXXX' })}
                  className={`liquid-glass-modal-input pos-service-field min-w-0 w-full ${errors.customerPhone ? 'border-red-500!' : ''}`}
                />
                {errors.customerPhone && (
                  <p className="mt-1 text-sm text-red-500 flex items-center gap-1">
                    <AlertCircle className="w-3 h-3" />
                    {errors.customerPhone}
                  </p>
                )}
              </div>

            </div>

            {/* When and how many: one frosted card, on screen from the start with the table's own
                availability (founder 11/11/2026: the window showed no date, availability or time
                until a name and a phone were typed). */}
            <div data-reservation-stage="2">
              <div className="pos-glass-form-card space-y-4">
                {/* Day: today and the next days at a tap, any other day in the field. */}
                <div>
                  <div className="reservation-line">
                    <label htmlFor="reservation-date" className="reservation-label">
                      <Calendar className="h-4 w-4" aria-hidden="true" />
                      {t('reservationForm.date', { defaultValue: 'Date' })} *
                    </label>
                    <KitDateField
                      id="reservation-date"
                      type="date" required
                      value={reservationDate}
                      onChange={(e) => selectReservationDay(e.target.value)}
                      min={minDate}
                      className={`liquid-glass-modal-input pos-service-field reservation-picker ${errors.reservationDate ? 'border-red-500!' : ''}`}
                    />
                  </div>
                  <motion.div
                    layoutScroll
                    ref={daysRef}
                    role="group"
                    aria-label={t('reservationForm.dayStrip', { defaultValue: 'Next days' })}
                    data-reservation-days
                    className="pos-scroll-row"
                  >
                    {reservationDays.map((day, index) => {
                      const date = parseLocalDateString(day.date);
                      const selected = reservationDate === day.date;
                      const dayState = day.slots === 0 ? 'over' : day.free === 0 ? 'full' : day.reserved > 0 ? 'some' : 'free';
                      return (
                        <button
                          key={day.date}
                          type="button"
                          aria-pressed={selected}
                          data-reservation-day={day.date}
                          data-day-state={dayState}
                          onClick={() => selectReservationDay(day.date)}
                          className={`reservation-day ${selected
                            ? 'border-(--pos-s-sel-bg) bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                            : 'pos-glass-field'}`}
                        >
                          {selected && (
                            <motion.span
                              aria-hidden="true"
                              className="reservation-day-highlight"
                              layoutId={reduceMotion ? undefined : dayHighlight}
                              transition={{ duration: reduceMotion ? 0 : 0.22, ease: [0.2, 0.8, 0.2, 1] }}
                            />
                          )}
                          <span>
                            {index === 0
                              ? t('reservationForm.today', { defaultValue: 'Today' })
                              : index === 1
                                ? t('reservationForm.tomorrow', { defaultValue: 'Tomorrow' })
                                : formatDate(date, { weekday: 'short' })}
                          </span>
                          <span className="reservation-day-date">
                            {formatDate(date, { day: 'numeric', month: 'short' })}
                          </span>
                          {/* Colour only on the state word; the selected day keeps the selection colours. */}
                          <span
                            className={`reservation-availability ${selected
                              ? ''
                              : dayState === 'full'
                                ? 'text-rose-600 dark:text-rose-400'
                                : dayState === 'some'
                                  ? 'text-amber-700 dark:text-amber-300'
                                  : dayState === 'free'
                                    ? 'text-emerald-700 dark:text-emerald-400'
                                    : 'liquid-glass-modal-text-muted'}`}
                          >
                            {dayState === 'over'
                              ? '-'
                              : dayState === 'full'
                                ? t('reservationForm.dayFull', { defaultValue: 'Full' })
                                : dayState === 'some'
                                  ? t('reservationForm.dayReserved', { count: day.reserved, defaultValue: '{{count}} reserved' })
                                  : t('reservationForm.dayFree', { defaultValue: 'Free' })}
                          </span>
                        </button>
                      );
                    })}
                  </motion.div>
                  {errors.reservationDate && (
                    <p className="mt-1 text-sm text-red-500 flex items-center gap-1">
                      <AlertCircle className="w-3 h-3" />
                      {errors.reservationDate}
                    </p>
                  )}
                </div>

                {/* Time: the day's times with what the table already has; any other time in the field. */}
                <div>
                  <div className="reservation-line">
                    <label htmlFor="reservation-time" className="reservation-label">
                      <Clock className="h-4 w-4" aria-hidden="true" />
                      {t('reservationForm.time', { defaultValue: 'Time' })} *
                    </label>
                    {reservationDate && reservationSlots.length > 0 && (
                      <div className="reservation-key">
                        <span className="flex items-center gap-1.5">
                          <span aria-hidden="true" className="h-2 w-2 rounded-full bg-emerald-600 dark:bg-emerald-400" />
                          {t('reservationForm.slotFree', { defaultValue: 'Free' })}
                        </span>
                        <span className="flex items-center gap-1.5">
                          <span aria-hidden="true" className="h-2 w-2 rounded-full bg-red-500" />
                          {t('reservationForm.slotTaken', { defaultValue: 'Reserved' })}
                        </span>
                      </div>
                    )}
                    <KitDateField
                      id="reservation-time"
                      type="time" required
                      value={reservationTime}
                      onChange={(e) => { setReservationTime(e.target.value); clearFieldError('reservationTime'); }}
                      className={`liquid-glass-modal-input pos-service-field reservation-picker ${errors.reservationTime ? 'border-red-500!' : ''}`}
                    />
                  </div>
                  {!reservationDate ? (
                    <p className="py-3 text-center text-sm liquid-glass-modal-text-muted">
                      {t('reservationForm.pickDay', { defaultValue: 'Pick a day to see the times' })}
                    </p>
                  ) : reservationSlots.length === 0 ? (
                    <p className="py-3 text-center text-sm liquid-glass-modal-text-muted">
                      {t('reservationForm.noTimesLeft', { defaultValue: 'No times are left for this day. Pick another day or type a time.' })}
                    </p>
                  ) : (
                    <motion.div
                      key={reservationDate}
                      data-reservation-slots
                      initial={reduceMotion ? false : { opacity: 0, y: 6 }}
                      animate={{ opacity: 1, y: 0 }}
                      transition={{ duration: reduceMotion ? 0 : 0.18, ease: [0.2, 0.8, 0.2, 1] }}
                      className="reservation-slots"
                    >
                      {reservationSlots.map((slot) => {
                        const selected = reservationTime === slot.time;
                        const taken = slot.state === 'taken';
                        return (
                          <button
                            key={slot.time}
                            type="button"
                            aria-pressed={selected}
                            disabled={taken && !selected}
                            data-slot-state={slot.state}
                            aria-label={taken
                              ? `${slot.time} ${t('reservationForm.slotTaken', { defaultValue: 'Reserved' })}`
                              : undefined}
                            onClick={() => { setReservationTime(slot.time); clearFieldError('reservationTime'); }}
                            className={`reservation-slot min-h-touch ${selected
                              ? 'border-(--pos-s-sel-bg) bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg)'
                              : taken
                                ? 'border-transparent bg-transparent text-red-700 dark:text-red-300 line-through cursor-not-allowed opacity-70'
                                : 'pos-glass-field'}`}
                          >
                            {slot.time}
                            {taken && <span aria-hidden="true" className="absolute right-1.5 top-1.5 h-1.5 w-1.5 rounded-full bg-red-500" />}
                          </button>
                        );
                      })}
                    </motion.div>
                  )}
                  {errors.reservationTime && (
                    <p className="mt-1 text-sm text-red-500 flex items-center gap-1">
                      <AlertCircle className="w-3 h-3" />
                      {errors.reservationTime}
                    </p>
                  )}
                </div>
              </div>
            </div>
            <AnimatePresence initial={false}>
              {showNotesStage && (
                <motion.div key="reservation-notes" ref={notesStageRef} data-reservation-stage="3" {...revealMotion}>
                  <div className="space-y-4">
                    {/* Special Requests - Optional */}
                    <div className="pos-service-group">
                      <label htmlFor="reservation-notes" className="reservation-label">
                        <MessageSquare className="h-4 w-4" aria-hidden="true" />
                        {t('reservationForm.specialRequests', { defaultValue: 'Special Requests' })}
                      </label>
                      <textarea
                        id="reservation-notes"
                        value={specialRequests}
                        onChange={(e) => setSpecialRequests(e.target.value)}
                        placeholder={t('reservationForm.specialRequestsPlaceholder', {
                          defaultValue: 'Any special requests or notes...'
                        })}
                        rows={3}
                        className="liquid-glass-modal-input pos-service-field min-w-0 w-full resize-none"
                      />
                    </div>

                    {/* Existing Reservations Warning (upcoming only, localized date/time). Amber info
              panel; ASCII-safe list markers via list-disc (no literal bullet glyph). */}
                    {upcomingReservations.length > 0 && (
                      <div className="rounded-2xl border border-(--pos-s-warn) bg-(--pos-s-warn-bg) p-3">
                        <div className="flex items-start gap-2">
                          <AlertTriangle className="w-5 h-5 text-amber-500 shrink-0 mt-0.5" />
                          <div>
                            <p className="text-sm font-medium text-amber-800 dark:text-amber-300">
                              {t('reservationForm.existingReservations', { defaultValue: 'This table has existing reservations:' })}
                            </p>
                            <ul className="mt-1 list-disc space-y-1 pl-5 text-xs text-amber-700 dark:text-amber-200">
                              {upcomingReservations.slice(0, 3).map((res) => {
                                const start = resolveReservationStart(res);
                                return (
                                  <li key={res.id}>
                                    {t('reservationForm.existingReservationItem', {
                                      date: start ? formatDate(start) : res.reservationDate,
                                      time: start
                                        ? formatTime(start, { hour: '2-digit', minute: '2-digit' })
                                        : res.reservationTime,
                                      customer: res.customerName,
                                      guests: t('reservationForm.guestCount', { count: res.partySize }),
                                    })}
                                  </li>
                                );
                              })}
                              {upcomingReservations.length > 3 && (
                                <li>{t('reservationForm.andMore', { count: upcomingReservations.length - 3 })}</li>
                              )}
                            </ul>
                          </div>
                        </div>
                      </div>
                    )}

                    {/* Conflict Warning (semantic red; ASCII-safe list markers) */}
                    {showConflictWarning && conflictingReservations.length > 0 && (
                      <div className="rounded-2xl border border-(--pos-s-bad) bg-(--pos-s-bad-bg) p-3">
                        <div className="flex items-start gap-2">
                          <AlertCircle className="w-5 h-5 text-red-500 shrink-0 mt-0.5" />
                          <div>
                            <p className="text-sm font-medium text-red-700 dark:text-red-400">
                              {t('reservationForm.conflictWarning', { defaultValue: 'Time conflict detected!' })}
                            </p>
                            <p className="mt-1 text-xs text-red-600 dark:text-red-300">
                              {t('reservationForm.conflictDescription', {
                                defaultValue: 'There is already a reservation at this time:'
                              })}
                            </p>
                            <ul className="mt-1 list-disc pl-5 text-xs text-red-600 dark:text-red-300">
                              {conflictingReservations.map((res) => {
                                const start = resolveReservationStart(res);
                                return (
                                  <li key={res.id}>
                                    {t('reservationForm.conflictItem', {
                                      time: start
                                        ? formatTime(start, { hour: '2-digit', minute: '2-digit' })
                                        : res.reservationTime,
                                      customer: res.customerName,
                                      guests: t('reservationForm.guestCount', { count: res.partySize }),
                                    })}
                                  </li>
                                );
                              })}
                            </ul>
                            <p className="mt-2 text-xs text-red-600 dark:text-red-300">
                              {t('reservationForm.conflictAction', {
                                defaultValue: 'Please choose a different time or cancel the existing reservation first.'
                              })}
                            </p>
                          </div>
                        </div>
                      </div>
                    )}

                  </div>

                </motion.div>
              )}
            </AnimatePresence>
          </div>

          {/* Action Buttons and party size stay available as the time grid grows. */}
          <div className="pos-service-footer pos-progressive-form reservation-footer shrink-0">
            {/* Party Size - Required (Requirements 4.1, 4.2) */}
            <div className="reservation-party">
              <label htmlFor="reservation-guests" className="reservation-label">
                <Users className="h-4 w-4" aria-hidden="true" />
                {t('reservationForm.partySize', { defaultValue: 'Number of Guests' })} *
              </label>
              <div className="pos-service-stepper">
                <button
                  type="button"
                  onClick={() => {
                    setPartySize(Math.max(1, partySize - 1));
                    clearFieldError('partySize');
                  }}
                  className="inline-flex h-11 w-11 items-center justify-center transition active:scale-95"
                  aria-label={t('reservationForm.decreaseGuests', { defaultValue: 'Decrease guests' })}
                >
                  <Minus className="h-4 w-4" />
                </button>
                <input
                  id="reservation-guests"
                  aria-invalid={Boolean(errors.partySize || capacityWarning)}
                  type="number"
                  value={partySize}
                  onChange={(e) => { setPartySize(Math.max(1, parseInt(e.target.value) || 1)); clearFieldError('partySize'); }}
                  min={1}
                  aria-label={t('reservationForm.partySize', { defaultValue: 'Number of Guests' })}
                  className={`reservation-party-input ${errors.partySize || capacityWarning ? 'border-red-500!' : ''}`}
                />
                <button
                  type="button"
                  onClick={() => {
                    setPartySize(partySize + 1);
                    clearFieldError('partySize');
                  }}
                  className="inline-flex h-11 w-11 items-center justify-center transition active:scale-95"
                  aria-label={t('reservationForm.increaseGuests', { defaultValue: 'Increase guests' })}
                >
                  <Plus className="h-4 w-4" />
                </button>
              </div>
              <span className="sr-only">
                {t('reservationForm.guests', { count: partySize })}
              </span>
              {(errors.partySize || capacityWarning) && (
                <p className="reservation-party-warning" role="alert">
                  <AlertCircle className="w-3 h-3" />
                  {errors.partySize || t('reservationForm.errors.partySizeExceedsCapacity', {
                    defaultValue: 'Party size exceeds table capacity of {{capacity}}',
                    capacity: tableCapacity
                  })}
                </p>
              )}
            </div>
            <button
              type="button"
              onClick={handleCancel}
              className="pos-service-action"
            >
              {t('reservationForm.cancel', { defaultValue: 'Cancel' })}
            </button>
            <button
              type="submit"
              disabled={isSubmitting || capacityWarning || showConflictWarning}
              className="pos-service-action pos-service-primary"
            >
              {isSubmitting
                ? isEditing
                  ? t('reservationForm.saving', { defaultValue: 'Saving...' })
                  : t('reservationForm.creating', { defaultValue: 'Creating...' })
                : isCheckingConflicts
                  ? t('reservationForm.checking', { defaultValue: 'Checking...' })
                  : isEditing
                    ? t('reservationForm.save', { defaultValue: 'Save Changes' })
                    : t('reservationForm.create', { defaultValue: 'Create Reservation' })
              }
            </button>
          </div>
        </form>
      </div>
    </div>
  );
});

ReservationForm.displayName = 'ReservationForm';

export default ReservationForm;
