import React from 'react';
import { render, screen, fireEvent, waitFor, cleanup, act } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
const APPOINTMENT_ID = '20000000-0000-4000-8000-000000000001';
const mocks = vi.hoisted(() => ({
  translate: (key: string, fallback?: any) => {
    const template = typeof fallback === 'string' ? fallback : fallback?.defaultValue || key;
    return template.replace(/{{(\w+)}}/g, (_: string, name: string) => String(fallback?.[name] ?? ''));
  },
  checkIn: vi.fn(), complete: vi.fn(), update: vi.fn(async () => true), refetch: vi.fn(), toastError: vi.fn(), get: vi.fn(), patch: vi.fn(),
  getAll: vi.fn(async (): Promise<any[]> => []), fetch: vi.fn(),
  service: { id: '10000000-0000-4000-8000-000000000001', name: 'Haircut', price: 25, priceIncludesVat: true },
  bridge: { staffSchedule: { list: vi.fn(async () => ({ success: true, data: { staff: [] } })) }, services: { list: vi.fn(async () => ({ success: true, data: { services: [] } })) } } }));
vi.mock('react-i18next', async original => ({ ...(await original<typeof import('react-i18next')>()), useTranslation: () => ({ t: mocks.translate, i18n: { language: 'en' } }) }));
vi.mock('react-hot-toast', () => ({ default: Object.assign(vi.fn(), { error: mocks.toastError, success: vi.fn() }) }));
vi.mock('../../../../components/OrderFlow', () => ({ default: ({ salonSale, onSalonClose }: any) => <div data-testid="sale">{salonSale.items.map((line: any) => `${line.service_id}:${line.appointment_id}`)}<button onClick={onSalonClose}>Finish salon sale</button></div> }));
vi.mock('../../../../contexts/i18n-context', () => ({ useI18n: () => ({ t: mocks.translate }) }));
vi.mock('../../../../contexts/theme-context', () => ({ useTheme: () => ({ resolvedTheme: 'light' }) }));
vi.mock('../../../../contexts/module-context', () => ({ useModules: () => ({ organizationId: 'org' }) }));
vi.mock('../../../../../lib', () => ({ getBridge: () => Object.assign(mocks.bridge, { orders: { getAll: mocks.getAll } }), isBrowser: () => false, onEvent: vi.fn(), offEvent: vi.fn() }));
vi.mock('../../../../services/terminal-credentials', () => ({ getCachedTerminalCredentials: () => ({ branchId: 'branch', organizationId: 'org' }), refreshTerminalCredentialCache: async () => ({ branchId: 'branch', organizationId: 'org' }),
  getResolvedTerminalIdentity: async () => ({ organizationId: 'org', branchId: 'branch', terminalId: 'till-1' }) }));
vi.mock('../../../../utils/api-helpers', () => ({ posApiGet: mocks.get, posApiPatch: mocks.patch, posApiFetch: mocks.fetch }));
vi.mock('../../../../services/ServicesService', () => ({ servicesService: { setContext: vi.fn(), fetchServices: async () => [mocks.service] } }));
vi.mock('../../../../components/modals/CustomerSearchModal', () => ({ CustomerSearchModal: () => null }));
vi.mock('../../../../hooks/useAppointments', () => ({ useAppointments: () => ({ appointments: [{
  id: '20000000-0000-4000-8000-000000000001', organizationId: 'org', branchId: 'branch', status: 'scheduled',
  startTime: '2026-10-21T07:00:00Z', endTime: '2026-10-21T07:45:00Z', serviceId: mocks.service.id, serviceName: 'Haircut',
  customerName: 'Mia', staffName: 'Ana', staffId: 'stylist', services: [], totalPrice: 25,
}], stats: { total: 1, scheduled: 1 }, staff: [], isLoading: false, refetch: mocks.refetch,
  createAppointment: vi.fn(), updateStatus: mocks.update, checkIn: mocks.checkIn, complete: mocks.complete }) }));
import { AppointmentsView } from '../AppointmentsView';

/**
 * Salon simulation #71 (28/11/2026): the Windows till could neither move nor cancel a booking
 * (Android can). Move keeps person and service, offers the server's free times with the booking's own
 * window excluded, and saves through PATCH; cancel asks first and records the reason.
 */
const ID = '20000000-0000-4000-8000-000000000001';
beforeEach(() => {
  mocks.get.mockImplementation(async (url: string) => url.includes('exclude_appointment_id')
    ? { success: true, data: { success: true, availableSlots: ['2026-10-21T08:00:00Z', '2026-10-21T08:30:00Z'] } }
    : { success: true, data: { timeZone: 'Europe/Athens' } });
  mocks.patch.mockResolvedValue({ success: true, data: { success: true } });
  mocks.fetch.mockResolvedValue({ success: true, data: { success: true } });
});
afterEach(() => { cleanup(); vi.clearAllMocks(); });

describe('reception moves and cancels a booking', () => {
  it('offers Move and Cancel on a scheduled booking', async () => {
    render(<AppointmentsView embedded />);
    expect(await screen.findAllByRole('button', { name: /^Move$/ })).not.toHaveLength(0);
    expect(screen.getAllByRole('button', { name: /^Cancel$/ })).not.toHaveLength(0);
  });

  it('cancels only after the confirmation, with the reason', async () => {
    render(<AppointmentsView embedded />);
    fireEvent.click((await screen.findAllByRole('button', { name: /^Cancel$/ }))[0]!);
    expect(mocks.update).not.toHaveBeenCalled();
    fireEvent.change(screen.getByLabelText('Reason (optional)'), { target: { value: 'Ο πελάτης τηλεφώνησε' } });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Yes, cancel it' })); });
    expect(mocks.update).toHaveBeenCalledWith(ID, 'cancelled', 'Ο πελάτης τηλεφώνησε');
  });

  it('moves to a free time the server lists with the booking itself excluded', async () => {
    render(<AppointmentsView embedded />);
    fireEvent.click((await screen.findAllByRole('button', { name: /^Move$/ }))[0]!);
    const grid = await screen.findByTestId('appointment-reschedule-slots');
    await waitFor(() => expect(grid.textContent).toContain('11:30'));
    expect(mocks.get.mock.calls.some(([url]: [string]) => url.includes(`exclude_appointment_id=${ID}`) && url.includes('staff_id=stylist'))).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: '11:30' }));
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save the new time' })); });
    expect(mocks.patch).toHaveBeenCalledWith(`/api/pos/appointments/${ID}`, expect.objectContaining({ start_time: expect.stringMatching(/T11:30:00$/) }));
    expect(mocks.refetch).toHaveBeenCalled();
  });
});
