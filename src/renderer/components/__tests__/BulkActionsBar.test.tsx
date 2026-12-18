import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import BulkActionsBar from '../BulkActionsBar';
import type { Order } from '../../types/orders';
import { resetDispatchPlan, setDispatchReadyState } from '../../features/delivery-dispatch/dispatch-plan-store';

vi.mock('../../contexts/i18n-context', async () => {
  const { useTranslationEn } = await import('../../test/en-translate');
  return { useI18n: useTranslationEn };
});

afterEach(() => { cleanup(); resetDispatchPlan(); });

function fixture() {
  return {
    activeTab: 'orders' as const, selectionType: 'pickup' as const, selectedCount: 1,
    onClearSelection: vi.fn(), onBulkAction: vi.fn(),
  };
}

describe('Order selection actions', () => {
  it('keeps one platform Ready and hides dispatch Ready for mixed and ineligible selections', () => {
    setDispatchReadyState({ mode: 'suggest', marks: [], skipped: [] });
    const own = { id: 'own', status: 'confirmed', orderType: 'delivery' } as Order;
    const platform = {
      ...own, id: 'platform', plugin: 'efood', external_plugin_order_id: 'platform-id',
      ghost_metadata: { food_delivery: { delivery_provider: 'vendor_delivery' } },
    } as Order;
    const props = { ...fixture(), selectionType: 'delivery' as const };
    const { rerender } = render(<BulkActionsBar {...props} selectedOrderObjects={[platform]} platformReadySelectionEligible />);
    expect(screen.getAllByRole('button', { name: 'Ready' })).toHaveLength(1);
    fireEvent.click(screen.getByRole('button', { name: 'Ready' }));
    expect(props.onBulkAction).toHaveBeenLastCalledWith('platform_ready');
    rerender(<BulkActionsBar {...props} selectedCount={2} selectedOrderObjects={[own, platform]} />);
    expect(screen.queryByRole('button', { name: 'Ready' })).toBeNull();
    for (const food_delivery of [{ delivery_provider: 'platform_delivery' }, {}]) {
      const blocked = { ...platform, status: 'ready', ghost_metadata: { food_delivery } } as Order;
      rerender(<BulkActionsBar {...props} selectedOrderObjects={[blocked]} />);
      expect(screen.queryByRole('button', { name: 'Ready' })).toBeNull();
    }
  });

  it.each(['suggest', 'auto'] as const)('toggles the dispatch action for a marked delivery in %s', mode => {
    const own = { id: 'own', status: 'ready', orderType: 'delivery' } as Order;
    const props = { ...fixture(), selectionType: 'delivery' as const, selectedOrderObjects: [own] };
    setDispatchReadyState({ mode, marks: [], skipped: [] });
    const { unmount } = render(<BulkActionsBar {...props} />);
    fireEvent.click(screen.getByRole('button', { name: 'Ready' }));
    expect(props.onBulkAction).toHaveBeenLastCalledWith('dispatch_ready');
    unmount();
    setDispatchReadyState({ mode, marks: [{ order_id: 'own', ready_at: new Date().toISOString(), source: 'button' }], skipped: [] });
    const undo = render(<BulkActionsBar {...props} />);
    fireEvent.click(screen.getByRole('button', { name: 'Not ready' }));
    expect(props.onBulkAction).toHaveBeenCalledTimes(2);
    undo.unmount();
    setDispatchReadyState({ mode: 'manual', marks: [], skipped: [] });
    render(<BulkActionsBar {...props} />);
    expect(screen.queryByRole('button', { name: 'Ready' })).toBeNull();
  });

  it('separates clearing a selection from cancelling a pickup', () => {
    const props = fixture();
    render(<BulkActionsBar {...props} />);
    fireEvent.click(screen.getByRole('button', { name: 'Clear' }));
    expect(props.onClearSelection).toHaveBeenCalledOnce();
    expect(props.onBulkAction).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect(props.onBulkAction).toHaveBeenCalledWith('cancel');
  });

  it('preserves delivery eligibility and exchanges View for Map on a multi-selection', () => {
    const props = { ...fixture(), selectionType: 'delivery' as const, platformReadySelectionEligible: true };
    const { rerender } = render(<BulkActionsBar {...props} />);
    expect(screen.queryByRole('button', { name: 'Delivered' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Map' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Ready' }));
    fireEvent.click(screen.getByRole('button', { name: 'View' }));
    rerender(<BulkActionsBar {...props} selectedCount={2} deliverySelectionCanBeCompleted />);
    expect(screen.queryByRole('button', { name: 'View' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Map' }));
    fireEvent.click(screen.getByRole('button', { name: 'Delivered' }));
    expect(props.onBulkAction.mock.calls.flat()).toEqual(['platform_ready', 'view', 'map', 'delivered']);
  });

  it('disables the departing group and restores it on immediate reselection', async () => {
    const props = fixture();
    const { rerender } = render(<BulkActionsBar {...props} />);
    const group = screen.getByRole('group');
    rerender(<BulkActionsBar {...props} selectedCount={0} />);
    expect(group).toHaveAttribute('inert');
    rerender(<BulkActionsBar {...props} />);
    expect(screen.getByRole('group')).not.toHaveAttribute('inert');
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    expect(props.onBulkAction).toHaveBeenCalledWith('edit');
    rerender(<BulkActionsBar {...props} selectedCount={0} />);
    await waitFor(() => expect(screen.queryByTestId('bulk-actions-bar')).toBeNull());
  });
});
