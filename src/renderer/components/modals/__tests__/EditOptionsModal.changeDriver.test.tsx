import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

const { getActive, getBranchId } = vi.hoisted(() => ({
  getActive: vi.fn(),
  getBranchId: vi.fn(),
}));

vi.mock('react-i18next', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-i18next')>();
  return {
    ...actual,
    useTranslation: () => ({
      t: (key: string, options?: Record<string, unknown>) =>
        options && typeof options.name === 'string' ? `${key}:${options.name}` : key,
    }),
  };
});
vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ language: 'en', setLanguage: vi.fn(), t: (key: string) => key }),
}));
vi.mock('../../../../lib', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../../../lib')>()),
  getBridge: () => ({
    drivers: { getActive },
    terminalConfig: { getBranchId },
  }),
}));
vi.mock('react-hot-toast', () => ({ default: { success: vi.fn(), error: vi.fn() } }));

import { EditOptionsModal } from '../EditOptionsModal';
import { DriverAssignmentModal } from '../DriverAssignmentModal';
import { canChangeOrderDriver } from '../../../utils/driverChange';

const baseProps = {
  isOpen: true,
  orderCount: 1,
  onEditInfo: vi.fn(),
  onEditOrder: vi.fn(),
  onChangeOrderType: vi.fn(),
  onEditPayment: vi.fn(),
  canEditPayment: true,
  onClose: vi.fn(),
};

// Founder request (field incident): "Edit" on a delivered delivery order
// offers "Change driver" and shows who the driver is now.
describe('EditOptionsModal actions', () => {
  afterEach(() => {
    cleanup();
    vi.clearAllMocks();
  });

  it('removes conversions from an already open picker on expiry and leaves payment available', () => {
    const view = render(<EditOptionsModal {...baseProps} />)
    expect(screen.getByText('orders.type.delivery')).toBeTruthy()
    view.rerender(<EditOptionsModal {...baseProps} canConvertToDelivery={false} canConvertToTable={false} />)
    expect(screen.queryByText('orders.type.delivery')).toBeNull()
    expect(screen.queryByText('orders.type.dineIn')).toBeNull()
    fireEvent.click(screen.getByText('modals.editOptions.editPaymentMethod'))
    expect(baseProps.onEditPayment).toHaveBeenCalledOnce()
  })

  it.each([
    ['editCustomerInfo', baseProps.onEditInfo],
    ['editOrderItems', baseProps.onEditOrder],
    ['editPaymentMethod', baseProps.onEditPayment],
  ] as const)('opens the requested editor for %s', (label, callback) => {
    render(<EditOptionsModal {...baseProps} />);
    const button = screen.getByRole('button', { name: name => name.includes('modals.editOptions.' + label) });
    expect(button).toBeEnabled();
    fireEvent.click(button);
    expect(callback).toHaveBeenCalledOnce();
    expect(baseProps.onChangeOrderType).not.toHaveBeenCalled();
  });

  it('explains a disabled payment action and only allows it once enabled', () => {
    const { rerender } = render(<EditOptionsModal {...baseProps} canEditPayment={false} />);
    const payment = () => screen.getByRole('button', { name: /modals\.editOptions\.editPaymentMethod/ });
    expect(payment()).toBeDisabled();
    expect(payment()).toHaveTextContent('orderDashboard.paymentMethodEditUnavailable');

    rerender(<EditOptionsModal {...baseProps} canEditPayment={false} paymentEditHint="Select one order" />);
    expect(payment()).toBeDisabled();
    expect(payment()).toHaveTextContent('Select one order');
    fireEvent.click(payment());
    expect(baseProps.onEditPayment).not.toHaveBeenCalled();

    rerender(<EditOptionsModal {...baseProps} paymentEditHint="Select one order" />);
    expect(payment()).toBeEnabled();
    expect(payment()).toHaveTextContent('modals.editOptions.editPaymentMethodDesc');
    expect(screen.queryByText('Select one order')).toBeNull();
  });

  it('marks the current order type and only requests a different type', () => {
    render(<EditOptionsModal {...baseProps} currentOrderType="delivery" />);
    const current = screen.getByRole('button', { name: 'orders.type.delivery', pressed: true });
    expect(current).toBeDisabled();
    fireEvent.click(current);
    expect(baseProps.onChangeOrderType).not.toHaveBeenCalled();

    const other = screen.getByRole('button', { name: 'orders.type.dineIn', pressed: false });
    expect(other).toBeEnabled();
    fireEvent.click(other);
    expect(baseProps.onChangeOrderType).toHaveBeenCalledExactlyOnceWith('dine-in');
  });

  it('offers the change for a delivered delivery order and shows the current driver', () => {
    const onChangeDriver = vi.fn();
    render(
      <EditOptionsModal
        {...baseProps}
        canChangeDriver={canChangeOrderDriver({ status: 'delivered', orderType: 'delivery' })}
        currentDriverName="Nikos"
        onChangeDriver={onChangeDriver}
      />,
    );

    const option = screen.getByTestId('edit-options-change-driver');
    expect(option).toHaveTextContent('modals.editOptions.changeDriver');
    expect(screen.getByTestId('edit-options-current-driver')).toHaveTextContent(
      'modals.editOptions.changeDriverCurrent:Nikos',
    );
    fireEvent.click(option);
    expect(onChangeDriver).toHaveBeenCalledTimes(1);
  });

  it('has no driver option for a cancelled order', () => {
    render(
      <EditOptionsModal
        {...baseProps}
        canChangeDriver={canChangeOrderDriver({ status: 'cancelled', orderType: 'delivery' })}
        currentDriverName="Nikos"
        onChangeDriver={vi.fn()}
      />,
    );
    expect(screen.queryByTestId('edit-options-change-driver')).toBeNull();
  });

  it('has no driver option when several orders are edited together', () => {
    render(
      <EditOptionsModal
        {...baseProps}
        orderCount={2}
        canChangeDriver
        onChangeDriver={vi.fn()}
      />,
    );
    expect(screen.queryByTestId('edit-options-change-driver')).toBeNull();
  });
});

describe('DriverAssignmentModal change mode', () => {
  afterEach(() => {
    cleanup();
    vi.clearAllMocks();
  });

  it('keeps the current driver out of reach and hands the chosen one to the parent', async () => {
    getBranchId.mockResolvedValue('branch-1');
    getActive.mockResolvedValue([
      { staffId: 'driver-wrong', staffName: 'Nikos' },
      { staffId: 'driver-right', staffName: 'Giorgos' },
    ]);
    const onDriverAssign = vi.fn();
    const onClose = vi.fn();
    render(
      <DriverAssignmentModal
        isOpen
        mode="change"
        orderCount={1}
        currentDriverId="driver-wrong"
        currentDriverName="Nikos"
        onDriverAssign={onDriverAssign}
        onClose={onClose}
      />,
    );

    expect(screen.getByTestId('driver-change-current')).toHaveTextContent(
      'modals.driverAssignment.currentDriver:Nikos',
    );
    const current = await screen.findByTestId('driver-option-driver-wrong');
    expect(current).toBeDisabled();
    fireEvent.click(current);
    expect(onDriverAssign).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId('driver-option-driver-right'));
    await waitFor(() =>
      expect(onDriverAssign).toHaveBeenCalledWith(expect.objectContaining({ id: 'driver-right', name: 'Giorgos' })),
    );
    // The parent closes the picker once the change is saved (it may ask a PIN).
    expect(onClose).not.toHaveBeenCalled();
  });
});
