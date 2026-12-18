import React from 'react';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import i18next from 'i18next';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';

/**
 * Salon simulation #84 (founder 29/11/2026: «Προειδοποίηση»). A booking moved into a break, a day off, a leave,
 * after the shift or outside opening hours is no longer refused: the server warns in codes, the till words the
 * warning in the store's language, and the booking goes through only when the reception confirms
 * (`schedule_override`, with the staff member on shift). An overlap with another booking stays a refusal.
 */
const mocks = vi.hoisted(() => ({
  get: vi.fn(), patch: vi.fn(), t: ((key: string) => key) as (key: string, options?: unknown) => string,
  /** Who is on shift at this till; null = nobody (admin unlock or a local-only PIN). */
  shiftStaffId: '9a9a9a9a-1111-4222-8333-444455556666' as string | null,
  markedShift: false,
  shiftRowPresent: false,
}));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string, options?: unknown) => mocks.t(key, options) }) }));
vi.mock('../../../../utils/api-helpers', () => ({ posApiGet: mocks.get, posApiPatch: mocks.patch }));
vi.mock('../../../../contexts/shift-context', () => ({
  useOptionalShift: () => ({
    staff: mocks.shiftStaffId ? { staffId: mocks.shiftStaffId, signedInAt: '2026-01-02T10:00:01.000Z' } : null,
    activeShift: mocks.shiftRowPresent || mocks.shiftStaffId ? {
      staff_id: '9a9a9a9a-1111-4222-8333-444455556666',
      check_in_time: '2026-01-02T10:00:00.000Z',
      notes: mocks.markedShift ? '[OPENED_BY_SUPPORT]' : null,
    } : null,
  }),
}));
import { AppointmentRescheduleModal } from '../AppointmentRescheduleCancel';
import { SCHEDULE_WARNING_KINDS, scheduleWarningText, scheduleWarningsOfBody } from '../../../../utils/scheduleWarningText';

const LANGUAGES = ['en', 'el', 'de', 'fr', 'it', 'sq'] as const;
const locale = (language: string) =>
  JSON.parse(readFileSync(path.join(process.cwd(), 'src', 'locales', `${language}.json`), 'utf8'));
const translator = async (language: string) => {
  const i18n = i18next.createInstance();
  await i18n.init({ lng: language, resources: { [language]: { translation: locale(language) } }, interpolation: { escapeValue: false } });
  return i18n.t.bind(i18n) as unknown as (key: string, options?: unknown) => string;
};

/** The server's own list (admin-dashboard/src/lib/appointments/schedule-warnings.ts), never a hand copy. */
const serverKinds = () => {
  const source = readFileSync(path.join(process.cwd(), '..', 'admin-dashboard', 'src', 'lib', 'appointments', 'schedule-warnings.ts'), 'utf8');
  const list = /export const SCHEDULE_WARNING_KINDS = \[([^\]]+)\]/.exec(source)?.[1] ?? '';
  return [...list.matchAll(/'([a-z_]+)'/g)].map(match => match[1]);
};

const booking = {
  id: '0b0b0b0b-1111-4222-8333-444455556666', organizationId: 'org', branchId: 'branch', status: 'scheduled', staffId: 'athina', serviceId: 'blowdry',
  customerName: 'Άννα', serviceName: 'Χτένισμα', staffName: 'Αθηνά', startTime: '2027-03-02T09:00:00', endTime: '2027-03-02T09:30:00', duration: 30,
} as never;
const onBreak = { kind: 'on_break', staffName: 'Αθηνά Κομμώτρια', date: '2027-03-02', start: '13:00', end: '13:30', from: '13:00', to: '14:00' };
// Athens is UTC+2 on 2 March 2027: 08:00Z = 10:00 (free), 11:00Z = 13:00 (her break).
const slotsAnswer = { success: true, data: { success: true, availableSlots: ['2027-03-02T08:00:00.000Z'],
  scheduleSlots: [{ start: '2027-03-02T11:00:00.000Z', warning: onBreak }] } };

const renderMove = (onToast = vi.fn(), onDone = vi.fn()) => {
  render(<AppointmentRescheduleModal appointment={booking} timeZone="Europe/Athens" isDark={false} onClose={vi.fn()} onDone={onDone} onToast={onToast} />);
  return { onToast, onDone };
};

beforeAll(async () => { mocks.t = await translator('el'); });
afterEach(() => {
  cleanup(); vi.clearAllMocks();
  mocks.markedShift = false;
  mocks.shiftRowPresent = false;
  mocks.shiftStaffId = '9a9a9a9a-1111-4222-8333-444455556666';
});

describe('schedule warning words on the Windows till (salon #84)', () => {
  it('knows every kind the server sends', () => {
    expect(serverKinds()).toHaveLength(6);
    expect([...SCHEDULE_WARNING_KINDS]).toEqual(serverKinds());
  });

  it.each(LANGUAGES)('words every kind, the title, question and buttons in %s', async (language) => {
    const words = locale(language).appointments.scheduleWarning;
    for (const key of ['title', 'question', 'confirm', 'change', 'slotsTitle', 'needsStaff']) expect(typeof words[key]).toBe('string');
    const t = await translator(language);
    for (const kind of serverKinds()) {
      const text = scheduleWarningText(t, { kind, staffName: 'Αθηνά Κομμώτρια', date: '2026-12-01', from: '13:00', to: '14:00' });
      expect(text).not.toMatch(/scheduleWarning|\{\{/);
      if (!['outside_opening_hours', 'store_closed'].includes(kind)) expect(text).toContain('Αθηνά Κομμώτρια');
      if (['no_shift', 'shift_cancelled', 'store_closed'].includes(kind)) expect(text).toContain('01/12');
      if (['on_break', 'outside_shift', 'outside_opening_hours'].includes(kind)) expect(text).toMatch(/13:00.*14:00/);
    }
  });

  it('same Greek words as the admin, with the leave note as the store wrote it', () => {
    expect(scheduleWarningText(mocks.t, onBreak)).toBe('Αθηνά Κομμώτρια: διάλειμμα 13:00–14:00');
    expect(scheduleWarningText(mocks.t, { kind: 'shift_cancelled', staffName: 'Κατερίνα Νυχιών', date: '2026-12-04', note: 'Άδεια (προσωπική)' }))
      .toBe('Κατερίνα Νυχιών: η βάρδια της 04/12 είναι ακυρωμένη (Άδεια (προσωπική))');
  });

  it('reads the warnings of a refusal the native bridge passed on (details), and nothing of another refusal', () => {
    expect(scheduleWarningsOfBody('SCHEDULE_CONFIRMATION_REQUIRED', { warnings: [onBreak] })).toEqual([onBreak]);
    expect(scheduleWarningsOfBody('SCHEDULE_CONFIRMATION_REQUIRED', { details: { warnings: [onBreak] } })).toEqual([onBreak]);
    expect(scheduleWarningsOfBody('SCHEDULE_CONFIRMATION_REQUIRED', undefined)).toEqual([]);
    expect(scheduleWarningsOfBody('APPOINTMENT_OVERLAP', { warnings: [onBreak] })).toBeNull();
  });
});

describe('moving a booking into the schedule gap (salon #84)', () => {
  it.each([
    ['marked shift requires a named staff confirmer', true, false],
    ['marked shift lets the person confirm after Staff PIN sign-in', true, true],
    ['unmarked shift still provides the confirmer when staff is absent', false, false],
  ] as const)('%s', async (_case, marked, checkedIn) => {
    const staffId = '9a9a9a9a-1111-4222-8333-444455556666';
    mocks.markedShift = marked;
    mocks.shiftRowPresent = true;
    mocks.shiftStaffId = checkedIn ? staffId : null;
    mocks.get.mockResolvedValue(slotsAnswer);
    mocks.patch.mockResolvedValue({ success: true, data: { success: true } });
    const { onDone } = renderMove();
    const outside = await screen.findByTestId('appointment-reschedule-schedule-slots');
    fireEvent.click(within(outside).getByRole('button', { name: '13:00' }));
    const confirm = screen.getByRole('button', { name: mocks.t('appointments.scheduleWarning.confirm') }) as HTMLButtonElement;
    expect(confirm.disabled).toBe(marked && !checkedIn);
    fireEvent.click(confirm);
    if (marked && !checkedIn) {
      expect(screen.getByTestId('appointment-schedule-needs-staff')).toBeTruthy();
      expect(mocks.patch).not.toHaveBeenCalled();
    } else {
      await waitFor(() => expect(onDone).toHaveBeenCalled());
      expect(mocks.patch.mock.calls[0][1]).toMatchObject({ schedule_override: { confirmed_by_staff_id: staffId } });
    }
  });
  it('offers the break time apart, names the reason, and saves it only as a confirmed move', async () => {
    mocks.get.mockResolvedValue(slotsAnswer);
    mocks.patch.mockResolvedValue({ success: true, data: { success: true } });
    const { onDone } = renderMove();
    const outside = await screen.findByTestId('appointment-reschedule-schedule-slots');
    expect(screen.getByText('Εκτός προγράμματος (θέλει επιβεβαίωση)')).toBeTruthy();
    fireEvent.click(within(outside).getByRole('button', { name: '13:00' }));
    const alert = screen.getByTestId('appointment-schedule-warning');
    expect(alert.textContent).toContain('Αθηνά Κομμώτρια: διάλειμμα 13:00–14:00');
    expect(alert.textContent).toContain('Να καταχωρηθεί παρ’ όλα αυτά;');
    fireEvent.click(screen.getByRole('button', { name: 'Ναι, καταχώρηση' }));
    await waitFor(() => expect(onDone).toHaveBeenCalled());
    expect(mocks.patch).toHaveBeenCalledWith(`/api/pos/appointments/${(booking as { id: string }).id}`, expect.objectContaining({
      schedule_override: { confirmed: true, confirmed_by_staff_id: '9a9a9a9a-1111-4222-8333-444455556666' },
    }));
  });

  it('a free time is saved as before, without any confirmation', async () => {
    mocks.get.mockResolvedValue(slotsAnswer);
    mocks.patch.mockResolvedValue({ success: true, data: { success: true } });
    const { onDone } = renderMove();
    await screen.findByTestId('appointment-reschedule-schedule-slots');
    fireEvent.click(screen.getByRole('button', { name: '10:00' }));
    expect(screen.queryByTestId('appointment-schedule-warning')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: mocks.t('appointments.workflow.rescheduleSave', 'Save the new time') }));
    await waitFor(() => expect(onDone).toHaveBeenCalled());
    expect(mocks.patch.mock.calls[0][1]).not.toHaveProperty('schedule_override');
  });

  it('when the schedule changed meanwhile, the server asks: the till shows the warning and saves on confirmation', async () => {
    mocks.get.mockResolvedValue(slotsAnswer);
    const noShift = { kind: 'no_shift', staffName: 'Αθηνά Κομμώτρια', date: '2027-03-02' };
    mocks.patch
      .mockResolvedValueOnce({ success: false, status: 409, code: 'SCHEDULE_CONFIRMATION_REQUIRED', error: 'Outside the staff schedule', errorBody: { warnings: [noShift] } })
      .mockResolvedValueOnce({ success: true, data: { success: true } });
    const { onToast, onDone } = renderMove();
    await screen.findByTestId('appointment-reschedule-schedule-slots');
    fireEvent.click(screen.getByRole('button', { name: '10:00' }));
    fireEvent.click(screen.getByRole('button', { name: mocks.t('appointments.workflow.rescheduleSave', 'Save the new time') }));
    expect((await screen.findByTestId('appointment-schedule-warning')).textContent).toContain('Αθηνά Κομμώτρια: χωρίς βάρδια στις 02/03');
    expect(onToast).not.toHaveBeenCalled();
    expect(onDone).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Ναι, καταχώρηση' }));
    await waitFor(() => expect(onDone).toHaveBeenCalled());
    expect(mocks.patch.mock.calls[0][1]).not.toHaveProperty('schedule_override');
    expect(mocks.patch.mock.calls[1][1]).toMatchObject({ schedule_override: { confirmed: true, confirmed_by_staff_id: '9a9a9a9a-1111-4222-8333-444455556666' } });
  });

  it('an unreadable refusal still asks (title and question), never a silent dead end', async () => {
    mocks.get.mockResolvedValue(slotsAnswer);
    mocks.patch.mockResolvedValueOnce({ success: false, status: 409, code: 'SCHEDULE_CONFIRMATION_REQUIRED', error: 'x' });
    renderMove();
    await screen.findByTestId('appointment-reschedule-schedule-slots');
    fireEvent.click(screen.getByRole('button', { name: '10:00' }));
    fireEvent.click(screen.getByRole('button', { name: mocks.t('appointments.workflow.rescheduleSave', 'Save the new time') }));
    expect((await screen.findByTestId('appointment-schedule-warning')).textContent).toContain('Εκτός προγράμματος');
    expect(screen.getByRole('button', { name: 'Ναι, καταχώρηση' })).toBeTruthy();
  });

  it('nobody on shift: the reason is named, the window says a staff member on shift must confirm, and nothing is sent', async () => {
    mocks.shiftStaffId = null;
    try {
      mocks.get.mockResolvedValue(slotsAnswer);
      renderMove();
      const outside = await screen.findByTestId('appointment-reschedule-schedule-slots');
      fireEvent.click(within(outside).getByRole('button', { name: '13:00' }));
      expect(screen.getByTestId('appointment-schedule-warning').textContent).toContain('Αθηνά Κομμώτρια: διάλειμμα 13:00–14:00');
      expect(screen.getByTestId('appointment-schedule-needs-staff').textContent).toBe(mocks.t('appointments.scheduleWarning.needsStaff'));
      const confirm = screen.getByRole('button', { name: 'Ναι, καταχώρηση' }) as HTMLButtonElement;
      expect(confirm.disabled).toBe(true);
      fireEvent.click(confirm);
      expect(mocks.patch).not.toHaveBeenCalled();
    } finally {
      mocks.shiftStaffId = '9a9a9a9a-1111-4222-8333-444455556666';
    }
  });

  it('an overlap with another booking stays a refusal: no confirmation is offered', async () => {
    mocks.get.mockResolvedValue(slotsAnswer);
    mocks.patch.mockResolvedValueOnce({ success: false, status: 409, code: 'APPOINTMENT_OVERLAP', error: 'overlap' });
    const { onToast, onDone } = renderMove();
    await screen.findByTestId('appointment-reschedule-schedule-slots');
    fireEvent.click(screen.getByRole('button', { name: '10:00' }));
    fireEvent.click(screen.getByRole('button', { name: mocks.t('appointments.workflow.rescheduleSave', 'Save the new time') }));
    await waitFor(() => expect(onToast).toHaveBeenCalledWith('error', expect.any(String)));
    expect(screen.queryByTestId('appointment-schedule-warning')).toBeNull();
    expect(onDone).not.toHaveBeenCalled();
  });
});
