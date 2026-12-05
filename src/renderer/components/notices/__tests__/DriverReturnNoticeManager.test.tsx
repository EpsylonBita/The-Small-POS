import React from 'react';
import { act, cleanup, fireEvent, render } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { DriverReturnMetadata } from '../../../types/driverReturn';
import { DriverReturnNoticeManager } from '../DriverReturnNoticeManager';

const mocks = vi.hoisted(() => ({
  listen: vi.fn(),
  loadOrders: vi.fn(),
  custom: vi.fn(),
  remove: vi.fn(),
}));

vi.mock('@tauri-apps/api/event', () => ({ listen: mocks.listen }));
vi.mock('../../../hooks/useOrderStore', () => ({
  useOrderStore: { getState: () => ({ loadOrders: mocks.loadOrders }) },
}));
vi.mock('react-hot-toast', () => ({ toast: { custom: mocks.custom, remove: mocks.remove } }));
vi.mock('react-i18next', async () => {
  const { useTranslationEn } = await import('../../../test/en-translate');
  return { useTranslation: useTranslationEn };
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it('reloads orders and keeps the cashier notice until OK', async () => {
  const unlisten = vi.fn();
  mocks.listen.mockResolvedValue(unlisten);
  const manager = render(<DriverReturnNoticeManager enabled />);
  expect(mocks.listen).toHaveBeenCalledWith('driver_return_applied', expect.any(Function));
  const receive = mocks.listen.mock.calls[0][1] as (event: { payload: DriverReturnMetadata }) => void;
  act(() => receive({
    payload: {
      returnId: 'return-1', orderNumber: '47', driver: 'Nikos',
      reason: 'cannot_deliver', returnedAt: '2026-11-26T14:24:00Z',
    },
  }));
  expect(mocks.loadOrders).toHaveBeenCalledOnce();
  expect(mocks.custom).toHaveBeenCalledWith(expect.any(Function), {
    id: 'driver-return:return-1',
    duration: Infinity,
  });
  const renderNotice = mocks.custom.mock.calls[0][0] as () => React.ReactElement;
  const notice = render(renderNotice());
  expect(notice.getByRole('status').textContent).toContain(
    'Nikos returned #47 · I can’t deliver it. It’s back in active orders.',
  );
  expect(mocks.remove).not.toHaveBeenCalled();
  fireEvent.click(notice.getByRole('button', { name: 'OK' }));
  expect(mocks.remove).toHaveBeenCalledWith('driver-return:return-1');
  manager.unmount();
  await Promise.resolve();
  expect(unlisten).toHaveBeenCalledOnce();
});
