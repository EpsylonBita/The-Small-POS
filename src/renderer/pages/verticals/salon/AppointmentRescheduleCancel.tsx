import React, { useEffect, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { CalendarClock, X } from 'lucide-react';
import { renderModalPortal } from '../../../utils/render-modal-portal';
import { posApiGet, posApiPatch } from '../../../utils/api-helpers';
import type { Appointment } from '../../../services/AppointmentsService';
import { appointmentWallTimes, branchWallClock } from './salon-sale';
import { appointmentUnavailableMessage } from './appointment-form-options';
import { useOptionalShift } from '../../../contexts/shift-context';
import { actingStaffId } from '../../../contexts/shift-actor';
import { scheduleConfirmerId, scheduleWarningText, scheduleWarningsOfBody, type ScheduleWarningView } from '../../../utils/scheduleWarningText';

/**
 * Reschedule and cancel at the reception (salon simulation #71, 28/11/2026). The Windows till had
 * neither; Android has both (AppointmentDetailScreen). Same status rule: scheduled or confirmed.
 * Reschedule keeps the person and the service and moves the time; the slot grid is the server's
 * availability with the appointment's own window excluded, and the server checks again on save.
 */
export const appointmentCanReschedule = (appointment: Pick<Appointment, 'status' | 'staffId' | 'serviceId'>) =>
  ['scheduled', 'confirmed'].includes(appointment.status) && Boolean(appointment.staffId && appointment.serviceId);
export const appointmentCanCancel = (appointment: Pick<Appointment, 'status'>) =>
  ['scheduled', 'confirmed'].includes(appointment.status);

const surface = (isDark: boolean) => isDark
  ? 'text-zinc-100 border border-white/10'
  : 'text-gray-900 border border-black/10';
const secondaryButton = (isDark: boolean) => `min-h-11 rounded-xl px-4 font-semibold ${isDark ? 'bg-zinc-800 text-zinc-100' : 'bg-gray-100 text-gray-900'}`;
const primaryButton = 'min-h-11 rounded-xl px-4 font-semibold bg-[#facc15] text-zinc-950 disabled:opacity-50';

/** Only a booking the server has (canonical UUID) can be moved; one made seconds ago here still has its local id. Same rule as the sale. */
const isServerBooking = (id: string) => /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i.test(id);

const addDays = (date: string, days: number) => {
  const d = new Date(`${date}T12:00:00Z`);
  d.setUTCDate(d.getUTCDate() + days);
  return d.toISOString().slice(0, 10);
};

interface RescheduleProps {
  appointment: Appointment;
  timeZone: string | null;
  isDark: boolean;
  onClose: () => void;
  /** Called after the server moved the booking. */
  onDone: () => void;
  onToast: (kind: 'success' | 'error', message: string) => void;
}

export function AppointmentRescheduleModal({ appointment, timeZone, isDark, onClose, onDone, onToast }: RescheduleProps) {
  const { t } = useTranslation();
  const today = timeZone ? branchWallClock(new Date(), timeZone).slice(0, 10) : new Date().toISOString().slice(0, 10);
  const currentDay = timeZone ? branchWallClock(appointment.startTime, timeZone).slice(0, 10) : appointment.startTime.slice(0, 10);
  const [day, setDay] = useState(currentDay < today ? today : currentDay);
  const [slots, setSlots] = useState<string[] | null>(null);
  const [slotsFailed, setSlotsFailed] = useState(false);
  const [time, setTime] = useState('');
  const [saving, setSaving] = useState(false);
  // Salon #84: free of other bookings but outside the schedule (by HH:mm of the chosen day), and the warnings the
  // staff member is asked to confirm (the chosen slot's, or the server's when it refused an unconfirmed move).
  const [scheduleSlots, setScheduleSlots] = useState<Record<string, ScheduleWarningView>>({});
  const [warnings, setWarnings] = useState<ScheduleWarningView[] | null>(null);
  const shift = useOptionalShift();
  // The server records who confirmed; with nobody on shift at this till there is no «Yes» (salon #84).
  const scheduleConfirmer = scheduleConfirmerId(actingStaffId(shift?.staff, shift?.activeShift));
  const days = useMemo(() => Array.from({ length: 14 }, (_, i) => addDays(today, i)), [today]);
  const current = timeZone ? branchWallClock(appointment.startTime, timeZone) : '';
  const pendingSync = !isServerBooking(appointment.id);
  const duration = appointment.duration > 0 ? appointment.duration
    : Math.max(5, Math.round((Date.parse(appointment.endTime) - Date.parse(appointment.startTime)) / 60000) || 30);

  useEffect(() => {
    let disposed = false;
    setSlots(null); setSlotsFailed(false); setTime(''); setScheduleSlots({}); setWarnings(null);
    if (pendingSync) return;
    if (!timeZone || !appointment.staffId || !appointment.serviceId) { setSlotsFailed(true); return; }
    const { start, end } = appointmentWallTimes(day, '00:00', 1440);
    const query = new URLSearchParams({ start_time: start, end_time: end, staff_id: appointment.staffId,
      service_id: appointment.serviceId, slot_duration_minutes: String(duration), exclude_appointment_id: appointment.id });
    void posApiGet<{ success?: boolean; availableSlots?: string[]; scheduleSlots?: Array<{ start: string; warning: ScheduleWarningView }> }>(`/api/pos/staff-schedule/check?${query}`)
      .then(result => {
        if (disposed) return;
        if (!result.success || result.data?.success === false || !Array.isArray(result.data?.availableSlots)) throw new Error('unavailable');
        setSlots(result.data.availableSlots.map(instant => branchWallClock(instant, timeZone)).filter(wall => wall !== current));
        setScheduleSlots(Object.fromEntries((result.data.scheduleSlots ?? [])
          .map(slot => [branchWallClock(slot.start, timeZone), slot.warning] as const)
          .filter(([wall]) => wall !== current)
          .map(([wall, warning]) => [wall.slice(11, 16), warning])));
      })
      .catch(() => { if (!disposed) setSlotsFailed(true); });
    return () => { disposed = true; };
  }, [day, timeZone, appointment.id, appointment.staffId, appointment.serviceId, duration, current, pendingSync]);

  const save = async (confirmSchedule = false) => {
    if (!time || saving || pendingSync) return;
    if (confirmSchedule && !scheduleConfirmer) return;
    setSaving(true);
    try {
      const { start, end } = appointmentWallTimes(day, time, duration);
      const result = await posApiPatch(`/api/pos/appointments/${appointment.id}`, {
        start_time: start, end_time: end,
        // Salon #84: the staff member on shift confirmed the warning shown for this time.
        ...(confirmSchedule ? { schedule_override: { confirmed: true, confirmed_by_staff_id: scheduleConfirmer } } : {}),
      });
      const asked = result.success ? null : scheduleWarningsOfBody(result.code, result.errorBody);
      if (asked) {
        // The schedule changed since the list was read (or the time was free then): ask now. Unreadable details
        // still ask (the panel's title and question), never a silent dead end.
        setWarnings(asked.length ? asked : (warnings ?? []));
        return;
      }
      if (!result.success) {
        // The server's machine code, never its English text.
        const reason = result.code === 'APPOINTMENT_OVERLAP' ? 'appointment_conflict'
          : result.code === 'STAFF_UNAVAILABLE' ? 'unavailable' : null;
        onToast('error', reason ? appointmentUnavailableMessage(reason, (key, fallback) => t(key, fallback ?? key))
          : t('appointments.workflow.rescheduleFailed', 'The booking was not moved. Try again.'));
        return;
      }
      onToast('success', t('appointments.workflow.rescheduled', 'The booking was moved'));
      onDone();
    } finally {
      setSaving(false);
    }
  };

  return renderModalPortal(
    <div className="fixed inset-0 pos-glass-scrim z-[1000] flex items-center justify-center p-4" role="dialog" aria-modal="true"
      aria-label={t('appointments.workflow.rescheduleTitle', 'Move booking')} data-testid="appointment-reschedule">
      <div className={`pos-dialog-glass w-full max-w-2xl rounded-3xl p-6 ${surface(isDark)}`}>
        <div className="mb-4 flex items-start justify-between gap-4">
          <div>
            <h2 className="flex items-center gap-2 text-xl font-bold"><CalendarClock className="h-5 w-5" />{t('appointments.workflow.rescheduleTitle', 'Move booking')}</h2>
            <p className={`mt-1 text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
              {[appointment.customerName, appointment.serviceName, appointment.staffName].filter(Boolean).join(' · ')}
              {current ? ` · ${current.slice(8, 10)}/${current.slice(5, 7)} ${current.slice(11, 16)}` : ''}
            </p>
          </div>
          <button type="button" onClick={onClose} aria-label={t('common.close', 'Close')} className="liquid-glass-modal-close"><X className="h-5 w-5" aria-hidden="true" /></button>
        </div>
        <p className="mb-2 text-sm font-semibold">{t('appointments.workflow.rescheduleDay', 'Day')}</p>
        <div className="mb-4 flex gap-2 overflow-x-auto pb-1">
          {days.map(d => (
            <button key={d} type="button" onClick={() => setDay(d)}
              className={`min-h-11 shrink-0 rounded-xl px-3 text-sm font-semibold ${d === day ? 'bg-[#facc15] text-zinc-950' : secondaryButton(isDark)}`}>
              {`${d.slice(8, 10)}/${d.slice(5, 7)}`}
            </button>
          ))}
        </div>
        <p className="mb-2 text-sm font-semibold">{t('appointments.workflow.rescheduleTime', 'New time')}</p>
        <div className="grid max-h-64 grid-cols-4 gap-2 overflow-y-auto sm:grid-cols-6" data-testid="appointment-reschedule-slots">
          {pendingSync && <p className="col-span-full text-sm">{t('appointments.workflow.reschedulePendingSync', 'This booking is still being saved. Wait a few seconds and try again.')}</p>}
          {!pendingSync && slots === null && !slotsFailed && <p className="col-span-full text-sm">{t('common.loading', 'Loading...')}</p>}
          {slotsFailed && <p className="col-span-full text-sm">{t('appointments.workflow.availabilityUnavailable', 'Availability could not be checked. Check the connection and try again.')}</p>}
          {slots?.length === 0 && <p className="col-span-full text-sm">{t('appointments.workflow.noSlots', 'No available times for this staff member and service. Check the synced schedule or choose another day.')}</p>}
          {slots?.map(wall => {
            const hhmm = wall.slice(11, 16);
            return (
              <button key={wall} type="button" onClick={() => { setTime(hhmm); setWarnings(null); }}
                className={`min-h-11 rounded-xl text-sm font-semibold ${time === hhmm ? 'bg-[#facc15] text-zinc-950' : secondaryButton(isDark)}`}>
                {hhmm}
              </button>
            );
          })}
        </div>
        {Object.keys(scheduleSlots).length > 0 && (
          <>
            <p className="mb-2 mt-4 text-sm font-semibold text-amber-700 dark:text-amber-300">{t('appointments.scheduleWarning.slotsTitle')}</p>
            <div className="grid max-h-40 grid-cols-4 gap-2 overflow-y-auto sm:grid-cols-6" data-testid="appointment-reschedule-schedule-slots">
              {Object.entries(scheduleSlots).sort(([a], [b]) => a.localeCompare(b)).map(([hhmm, warning]) => (
                <button key={hhmm} type="button" onClick={() => { setTime(hhmm); setWarnings([warning]); }}
                  className={`min-h-11 rounded-xl border border-amber-500 text-sm font-semibold ${time === hhmm ? 'bg-[#facc15] text-zinc-950' : `${secondaryButton(isDark)} text-amber-700 dark:text-amber-300`}`}>
                  {hhmm}
                </button>
              ))}
            </div>
          </>
        )}
        {warnings && (
          <div role="alert" data-testid="appointment-schedule-warning" className="mt-4 rounded-xl border border-amber-500 bg-amber-50 p-3 text-sm text-amber-900 dark:bg-amber-950 dark:text-amber-200">
            <p className="font-semibold">{t('appointments.scheduleWarning.title')}</p>
            {warnings.map((warning, index) => (
              <p key={`${warning.kind}-${index}`} className="mt-1">{scheduleWarningText((key, options) => String(t(key, options as never)), warning)}</p>
            ))}
            <p className="mt-1" data-testid={scheduleConfirmer ? undefined : 'appointment-schedule-needs-staff'}>
              {scheduleConfirmer ? t('appointments.scheduleWarning.question') : t('appointments.scheduleWarning.needsStaff')}
            </p>
          </div>
        )}
        <div className="mt-6 flex justify-end gap-3">
          <button type="button" onClick={onClose} className={secondaryButton(isDark)}>{t('common.cancel', 'Cancel')}</button>
          <button type="button" onClick={() => void save(Boolean(warnings))} disabled={!time || saving || pendingSync || Boolean(warnings && !scheduleConfirmer)} className={primaryButton}>
            {warnings ? t('appointments.scheduleWarning.confirm') : t('appointments.workflow.rescheduleSave', 'Save the new time')}
          </button>
        </div>
      </div>
    </div>,
  );
}

interface CancelProps {
  appointment: Appointment;
  isDark: boolean;
  onClose: () => void;
  onConfirm: (reason: string) => Promise<void> | void;
}

export function AppointmentCancelModal({ appointment, isDark, onClose, onConfirm }: CancelProps) {
  const { t } = useTranslation();
  const [reason, setReason] = useState('');
  const [busy, setBusy] = useState(false);
  return renderModalPortal(
    <div className="fixed inset-0 pos-glass-scrim z-[1000] flex items-center justify-center p-4" role="alertdialog" aria-modal="true"
      aria-label={t('appointments.workflow.cancelTitle', 'Cancel this booking?')} data-testid="appointment-cancel">
      <div className={`pos-dialog-glass w-full max-w-md rounded-3xl p-6 ${surface(isDark)}`}>
        <h2 className="text-xl font-bold">{t('appointments.workflow.cancelTitle', 'Cancel this booking?')}</h2>
        <p className={`mt-1 text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
          {[appointment.customerName, appointment.serviceName, appointment.staffName].filter(Boolean).join(' · ')}
        </p>
        <p className="mt-3 text-sm">{t('appointments.workflow.cancelBody', 'The time becomes free for other customers.')}</p>
        <label className="mt-4 block text-sm font-semibold" htmlFor="appointment-cancel-reason">{t('appointments.workflow.cancelReason', 'Reason (optional)')}</label>
        <input id="appointment-cancel-reason" value={reason} onChange={event => setReason(event.target.value)}
          className={`mt-1 min-h-11 w-full rounded-xl px-3 ${isDark ? 'bg-zinc-900 text-zinc-100' : 'bg-gray-50 text-gray-900'} border ${isDark ? 'border-white/10' : 'border-black/10'}`} />
        <div className="mt-6 flex justify-end gap-3">
          <button type="button" onClick={onClose} className={secondaryButton(isDark)}>{t('appointments.workflow.keepBooking', 'Keep it')}</button>
          <button type="button" disabled={busy} className="min-h-11 rounded-xl px-4 font-semibold bg-rose-500 text-white disabled:opacity-50"
            onClick={async () => { setBusy(true); try { await onConfirm(reason.trim()); } finally { setBusy(false); } }}>
            {t('appointments.workflow.cancelConfirm', 'Yes, cancel it')}
          </button>
        </div>
      </div>
    </div>,
  );
}
