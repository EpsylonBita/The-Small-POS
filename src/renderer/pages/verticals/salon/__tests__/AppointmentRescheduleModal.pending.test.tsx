import React from 'react';
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({ get: vi.fn(), patch: vi.fn() }));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string, fallback?: string) => fallback ?? key }) }));
vi.mock('../../../../utils/api-helpers', () => ({ posApiGet: mocks.get, posApiPatch: mocks.patch }));
import { AppointmentRescheduleModal } from '../AppointmentRescheduleCancel';

/**
 * Salon simulation #70/#71, seen on screen 29/11/2026 (salon-fix-b3/70-probe-move.png): «Μετακίνηση» on a
 * booking made seconds ago at this till (still under its local id) asked the server for free times with
 * that id, was refused, and told the reception to «check the connection» while the connection was fine.
 * «Πληρωμή» already says to wait for the booking to sync; Move now says the same and asks nothing.
 */
const booking = {
  id: 'local-appointment-c509', organizationId: 'org', branchId: 'branch', status: 'scheduled', staffId: 'athina', serviceId: 'blowdry',
  customerName: 'Άννα', serviceName: 'Χτένισμα', staffName: 'Αθηνά', startTime: '2026-12-01T11:00:00', endTime: '2026-12-01T11:30:00', duration: 30,
} as never;

afterEach(() => { cleanup(); vi.clearAllMocks(); });

describe('moving a booking that has not reached the server yet', () => {
  it('asks to wait for the sync instead of blaming the connection', async () => {
    mocks.get.mockResolvedValue({ success: false, error: 'invalid id' });
    render(<AppointmentRescheduleModal appointment={booking} timeZone="Europe/Athens" isDark={false} onClose={vi.fn()} onDone={vi.fn()} onToast={vi.fn()} />);
    expect(await screen.findByText('This booking is still being saved. Wait a few seconds and try again.')).toBeTruthy();
    expect(screen.queryByText(/Check the connection/)).toBeNull();
    expect(mocks.get).not.toHaveBeenCalled();
    expect((screen.getByRole('button', { name: 'Save the new time' }) as HTMLButtonElement).disabled).toBe(true);
  });
});
