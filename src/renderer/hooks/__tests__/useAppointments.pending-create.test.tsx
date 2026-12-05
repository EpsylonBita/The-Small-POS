/**
 * Salon simulation #70 (28/11/2026): a booking made at the till vanished from the list for ~13 s. The
 * create added it, then a reload ran before the queued create reached the server and replaced the list
 * without it; the reception thought nothing had been booked.
 */
import { act, renderHook, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({ fetch: vi.fn(), create: vi.fn() }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string, o?: { defaultValue?: string }) => o?.defaultValue ?? key }) }));
vi.mock('react-hot-toast', () => ({ default: Object.assign(vi.fn(), { error: vi.fn(), success: vi.fn() }) }));
vi.mock('../../../lib', () => ({ onEvent: vi.fn(), offEvent: vi.fn() }));
vi.mock('../../services/AppointmentsService', () => ({
  appointmentsService: { setContext: vi.fn(), fetchAppointments: mocks.fetch, createAppointment: mocks.create, calculateStats: (list: unknown[]) => ({ total: list.length }), getUniqueStaff: () => [] },
}));
import { mergePendingCreated, useAppointments } from '../useAppointments';

const server = { id: 'online-1', staffId: 'dimitra', serviceId: 'cut', startTime: '2026-12-01T14:15:00.000Z', endTime: '2026-12-01T15:00:00.000Z', status: 'confirmed' };
const created = { id: 'local-appointment-1', staffId: 'giorgos', serviceId: 'men', startTime: '2026-12-01T08:00:00.000Z', endTime: '2026-12-01T08:30:00.000Z', status: 'scheduled' };
const filters = { dateFrom: '2026-12-01', dateTo: '2026-12-01' };

afterEach(() => vi.clearAllMocks());

describe('useAppointments keeps a booking made here until the server lists it', () => {
  it('survives a reload that does not have it yet, and gives way to the server copy', async () => {
    mocks.fetch.mockResolvedValue([server]);
    mocks.create.mockResolvedValue(created);
    const { result, rerender } = renderHook(({ f }) => useAppointments({ branchId: 'branch', organizationId: 'org', filters: f, enableRealtime: false }), { initialProps: { f: filters } });
    await waitFor(() => expect(result.current.appointments).toHaveLength(1));
    await act(async () => { await result.current.createAppointment({ staffId: 'giorgos', serviceId: 'men', startTime: created.startTime, endTime: created.endTime }); });
    expect(result.current.appointments.map(a => a.id)).toEqual(['local-appointment-1', 'online-1']);
    // A reload right after the create: the server does not have it yet.
    await act(async () => { rerender({ f: { ...filters } }); });
    await waitFor(() => expect(mocks.fetch).toHaveBeenCalledTimes(2));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
    expect(result.current.isLoading).toBe(false);
    expect(result.current.appointments.map(a => a.id)).toEqual(['local-appointment-1', 'online-1']);
    // The server copy arrives under its own id: one row, the server's.
    mocks.fetch.mockResolvedValue([{ ...created, id: 'server-uuid' }, server]);
    await act(async () => { rerender({ f: { ...filters } }); });
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
    expect(result.current.appointments.map(a => a.id)).toEqual(['server-uuid', 'online-1']);
  });

  /**
   * Seen on screen 29/11/2026 (salon-checkout/26-anna-pay.png): the till keeps its own booking with the
   * store's wall time and no zone ('2026-12-01T11:00:00', Athens) and its local id; the server lists it
   * under a UUID, in UTC, with the till's id as client_request_id. On a PC in another zone (Berlin) the
   * first fix compared the two with Date.parse, never matched, and showed the booking twice for 5 minutes.
   */
  it('matches the server copy by client_request_id, whatever the zone of the PC', async () => {
    const tillCopy = { id: 'local-appointment-c509', clientRequestId: 'local-appointment-c509', staffId: 'athina', serviceId: 'blowdry',
      staffName: null, serviceName: null, startTime: '2026-12-01T11:00:00', endTime: '2026-12-01T11:30:00', status: 'scheduled' };
    const serverCopy = { ...tillCopy, id: '455e9a6b-uuid', startTime: '2026-12-01T09:00:00+00:00', endTime: '2026-12-01T09:30:00+00:00',
      staffName: 'Αθηνά Κομμώτρια', serviceName: 'Χτένισμα (brushing)' };
    mocks.fetch.mockResolvedValue([server]);
    mocks.create.mockResolvedValue(tillCopy);
    const { result, rerender } = renderHook(({ f }) => useAppointments({ branchId: 'branch', organizationId: 'org', filters: f, enableRealtime: false }), { initialProps: { f: filters } });
    await waitFor(() => expect(result.current.appointments).toHaveLength(1));
    await act(async () => {
      await result.current.createAppointment({ clientRequestId: tillCopy.id, staffId: 'athina', serviceId: 'blowdry',
        startTime: tillCopy.startTime, endTime: tillCopy.endTime, staffName: 'Αθηνά Κομμώτρια', serviceName: 'Χτένισμα (brushing)' });
    });
    mocks.fetch.mockResolvedValue([serverCopy, server]);
    await act(async () => { rerender({ f: { ...filters } }); });
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
    expect(result.current.appointments.map(a => a.id).sort()).toEqual(['455e9a6b-uuid', 'online-1']);
  });

  it('shows the chosen staff member and service on the card until the server lists it', async () => {
    mocks.fetch.mockResolvedValue([]);
    mocks.create.mockResolvedValue({ id: 'local-appointment-9', staffId: 'athina', serviceId: 'blowdry', staffName: null, serviceName: null,
      startTime: '2026-12-01T11:00:00', endTime: '2026-12-01T11:30:00', status: 'scheduled' });
    const { result } = renderHook(() => useAppointments({ branchId: 'branch', organizationId: 'org', filters, enableRealtime: false }));
    await waitFor(() => expect(result.current.isLoading).toBe(false));
    await act(async () => {
      await result.current.createAppointment({ clientRequestId: 'local-appointment-9', staffId: 'athina', serviceId: 'blowdry',
        startTime: '2026-12-01T11:00:00', endTime: '2026-12-01T11:30:00', staffName: 'Αθηνά Κομμώτρια', serviceName: 'Χτένισμα (brushing)' });
    });
    // Not «Υπηρεσία · Προσωπικό» (the labels of an empty card).
    const card = result.current.appointments[0];
    expect([card?.staffName, card?.serviceName]).toEqual(['Αθηνά Κομμώτρια', 'Χτένισμα (brushing)']);
  });

  // A guard, not a reproduction: a zone-less store time is filed under its own date on any PC.
  it('keeps a zone-less booking in the store day it was made for', () => {
    const pending = new Map([['local-1', { appointment: { id: 'local-1', staffId: 's', serviceId: 'x', startTime: '2026-12-01T00:15:00', endTime: '2026-12-01T00:45:00' } as never, createdAt: 1000 }]]);
    expect(mergePendingCreated([], pending, { dateFrom: '2026-12-01', dateTo: '2026-12-01' }, 2000).map(a => a.id)).toEqual(['local-1']);
    expect(mergePendingCreated([], pending, { dateFrom: '2026-11-30', dateTo: '2026-11-30' }, 2000)).toEqual([]);
  });

  // Review of the release (04/12/2026): a kept booking showed in another staff member's schedule.
  it('applies the staff and status filters to a kept booking, and keeps it for when they allow it', () => {
    const pending = new Map([['local-1', { appointment: { ...created, id: 'local-1' } as never, createdAt: 1000 }]]);
    expect(mergePendingCreated([], pending, { ...filters, staffFilter: 'dimitra' }, 2000)).toEqual([]);
    expect(mergePendingCreated([], pending, { ...filters, statusFilter: 'completed' }, 2000)).toEqual([]);
    expect(mergePendingCreated([], pending, { ...filters, staffFilter: 'giorgos', statusFilter: 'scheduled' }, 2000).map(a => a.id)).toEqual(['local-1']);
    expect(mergePendingCreated([], pending, { ...filters, staffFilter: 'all', statusFilter: 'all' }, 2000).map(a => a.id)).toEqual(['local-1']);
  });
});
