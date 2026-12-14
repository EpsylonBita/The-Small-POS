import React from 'react';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import BulkActionsBar from '../BulkActionsBar';

vi.mock('../../contexts/i18n-context', async () => {
  const { useTranslationEn } = await import('../../test/en-translate');
  return { useI18n: useTranslationEn };
});

afterEach(cleanup);

function fixture() {
  return {
    activeTab: 'orders' as const, selectionType: 'pickup' as const, selectedCount: 1,
    onClearSelection: vi.fn(), onBulkAction: vi.fn(),
  };
}

describe('Order selection actions', () => {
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
