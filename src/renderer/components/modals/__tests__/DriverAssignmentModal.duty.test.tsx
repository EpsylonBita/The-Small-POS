import React from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const { getActive } = vi.hoisted(() => ({ getActive: vi.fn() }));

vi.mock('react-i18next', async (importOriginal) => {
  const { useTranslationEn } = await import('../../../test/en-translate');
  return { ...(await importOriginal<typeof import('react-i18next')>()), useTranslation: useTranslationEn };
});
vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', setLanguage: vi.fn(), t: (key: string) => key }),
}));
vi.mock('../../../../lib', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../../../lib')>()),
  getBridge: () => ({ drivers: { getActive }, terminalConfig: { getBranchId: async () => 'branch-1' } }),
}));
vi.mock('react-hot-toast', () => ({ default: { success: vi.fn(), error: vi.fn() } }));

import { resetDriverAcceptance, setDriverAssignmentRead } from '../../../features/delivery-dispatch/driver-acceptance-store';
import { DriverAssignmentModal } from '../DriverAssignmentModal';

const readStates = (drivers: { staff_id: string; state: string }[] | null, age = 0) => setDriverAssignmentRead({
  server_time: new Date().toISOString(), received_at_ms: Date.now() - age, assignments: [], drivers,
});

async function open(props: Partial<React.ComponentProps<typeof DriverAssignmentModal>> = {}) {
  const onDriverAssign = vi.fn();
  const onClose = vi.fn();
  render(
    <DriverAssignmentModal isOpen orderCount={2} onDriverAssign={onDriverAssign} onClose={onClose} {...props} />,
  );
  await screen.findByTestId('driver-option-giorgos');
  return { onDriverAssign, onClose, pick: (id: string) => fireEvent.click(screen.getByTestId(`driver-option-${id}`)) };
}

beforeEach(() => {
  getActive.mockResolvedValue([
    { staffId: 'giorgos', staffName: 'Giorgos' },
    { staffId: 'nikos', staffName: 'Nikos' },
    { staffId: 'stelios', staffName: 'Stelios' },
  ]);
});

afterEach(() => {
  cleanup();
  resetDriverAcceptance();
  vi.clearAllMocks();
});

// Founder, 07/12/2026: an order went to a driver whose phone said off duty. The till asks first.
describe('DriverAssignmentModal and the driver’s phone', () => {
  it('marks each driver and asks once before giving orders to one who is off duty', async () => {
    readStates([
      { staff_id: 'giorgos', state: 'off_duty' }, { staff_id: 'nikos', state: 'on_duty' },
      { staff_id: 'stelios', state: 'no_contact' },
    ]);
    const { onDriverAssign, onClose, pick } = await open();
    expect(screen.getByTestId('driver-duty-giorgos')).toHaveTextContent('Off duty');
    expect(screen.queryByTestId('driver-duty-nikos')).toBeNull();
    expect(screen.getByTestId('driver-duty-stelios')).toHaveTextContent('No contact with the phone');

    pick('giorgos');
    expect(await screen.findByText('Giorgos is off duty. Assign anyway?')).toBeInTheDocument();
    expect(onDriverAssign).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Another driver' }));
    expect(screen.queryByText('Giorgos is off duty. Assign anyway?')).toBeNull();
    expect(onDriverAssign).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();

    pick('giorgos');
    fireEvent.click(await screen.findByRole('button', { name: 'Assign' }));
    expect(onDriverAssign).toHaveBeenCalledTimes(1);
    expect(onDriverAssign).toHaveBeenCalledWith(expect.objectContaining({ id: 'giorgos' }));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  // The founder's own test, the same day: the phone was off its cable, so its «off duty» never reached the till.
  it('asks about a driver whose phone has lost contact', async () => {
    readStates([{ staff_id: 'giorgos', state: 'no_contact' }]);
    const { onDriverAssign, pick } = await open();
    pick('giorgos');
    expect(await screen.findByText('Giorgos: no contact with the phone. Assign anyway?')).toBeInTheDocument();
    expect(screen.getByText('The phone has not been heard from for a while. It may not ring.')).toBeInTheDocument();
    expect(onDriverAssign).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Assign' }));
    expect(onDriverAssign).toHaveBeenCalledWith(expect.objectContaining({ id: 'giorgos' }));
  });

  it('asks when the driver of an order is changed to one on a break, before the parent may ask a PIN', async () => {
    readStates([{ staff_id: 'giorgos', state: 'on_break' }]);
    const { onDriverAssign, pick } = await open({ mode: 'change', currentDriverId: 'nikos', currentDriverName: 'Nikos' });
    pick('giorgos');
    expect(await screen.findByText('Giorgos is on a break. Assign anyway?')).toBeInTheDocument();
    expect(screen.getByText('The phone will ring as usual.')).toBeInTheDocument();
    expect(onDriverAssign).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Assign' }));
    expect(onDriverAssign).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['is on duty', () => readStates([{ staff_id: 'giorgos', state: 'on_duty' }])],
    ['is not in the list', () => readStates([])],
    ['was last heard of more than a minute ago', () => readStates([{ staff_id: 'giorgos', state: 'off_duty' }], 60_001)],
    ['is unknown because the read failed', () => setDriverAssignmentRead(null)],
    ['is unknown because the server is older', () => readStates(null)],
  ])('gives the order in one press to a driver who %s', async (_label, prepare) => {
    prepare();
    const { onDriverAssign, pick } = await open();
    pick('giorgos');
    expect(onDriverAssign).toHaveBeenCalledWith(expect.objectContaining({ id: 'giorgos' }));
  });

  it('keeps the question open until it is answered, even if the state is lost meanwhile', async () => {
    readStates([{ staff_id: 'giorgos', state: 'off_duty' }]);
    const { onDriverAssign, pick } = await open();
    pick('giorgos');
    await screen.findByText('Giorgos is off duty. Assign anyway?');
    act(() => setDriverAssignmentRead(null));
    expect(screen.queryByTestId('driver-duty-giorgos')).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Assign' }));
    expect(onDriverAssign).toHaveBeenCalledTimes(1);
  });
});

it('does not announce an assignment before it is saved', async () => {
  const { default: toast } = await import('react-hot-toast');
  const { pick } = await open({ onDriverAssign: () => new Promise(() => {}) });
  pick('giorgos');
  expect(toast.success).not.toHaveBeenCalled();
});
