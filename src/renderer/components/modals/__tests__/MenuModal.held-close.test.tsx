import React, { useState } from 'react';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { draftStorage, mocks } from './MenuModal.test-fixture';
import { MenuModal } from '../MenuModal';
import { getBridge } from '../../../../lib';

const orderId = 'ORD-00008';
const scope = { organizationId: 'org-1', branchId: 'branch-1', terminalId: 'terminal-1' };
const openSale = {
  schemaVersion: 1, draftId: 'other-sale', checkoutRequestId: 'other-sale', phase: 'editing',
  cartItems: [{ id: 'other-line', menuItemId: 'tea', name: 'Tea', quantity: 1, unitPrice: 5, totalPrice: 5, price: 5 }],
  context: { orderType: 'pickup', editMode: false }, state: {},
};

function openCorrection(restored?: Record<string, unknown>) {
  mocks.settings.unavailable = false;
  mocks.editOrder = { id: orderId, version: 1, order_type: 'pickup',
    items: [{ id: 'original-line', menu_item_id: 'tea', name: 'Tea', quantity: 1, unit_price: 6, total_price: 6 }] };
  draftStorage.strictCas = true;
  if (restored) {
    draftStorage.draft = restored;
    draftStorage.generation = 4;
  }
  mocks.applyEditSettlement.mockResolvedValue({ success: true, state: 'reconciled' });
  const completeSale = vi.fn(async () => true);
  const preflight = vi.fn(async () => ({ kind: 'settlement' as const, requiredAction: 'refund' as const }));
  const completeEdit = vi.fn(async (data: any, lifecycle?: any) => {
    await lifecycle.beforeCommit({ ...data, action: 'edit_settlement', settlementAction: { type: 'refund', amount: 2 } });
    throw new Error('ORDER_EDIT_SETTLEMENT_PENDING');
  });
  function Checkout() {
    const [screenState, setScreenState] = useState<'edit' | 'closed' | 'sale'>('edit');
    return <>
      <span data-testid="held-close-screen">{screenState}</span>
      <button onClick={() => setScreenState('sale')}>Start next sale</button>
      <MenuModal isOpen={screenState !== 'closed'} orderType="pickup" editMode={screenState === 'edit'}
        editOrderId={screenState === 'edit' ? orderId : undefined}
        onClose={() => setScreenState('closed')}
        onDraftRestore={context => setScreenState(context.editMode ? 'edit' : 'sale')}
        onEditPreflight={preflight} onEditComplete={completeEdit} onOrderComplete={completeSale} />
    </>;
  }
  render(<Checkout />);
  return { completeEdit, completeSale, preflight };
}

async function submitSwap() {
  await waitFor(() => expect(draftStorage.draft?.cartItems[0]?.name).toBe('Tea'));
  fireEvent.click(screen.getByText('Remove first item'));
  fireEvent.click(screen.getByText('Add espresso'));
  await waitFor(() => expect(draftStorage.draft?.cartItems).toMatchObject([{ name: 'Espresso' }]));
  fireEvent.click(screen.getByText('Checkout'));
  await screen.findByTestId('menu-order-held-edit');
  expect(draftStorage.draft?.phase).toBe('checkout_pending');
  return structuredClone(draftStorage.draft);
}

function closeHeldCorrection() {
  fireEvent.click(screen.getByTestId('menu-order-close-held-edit'));
}

async function takeCashSale(completeSale: ReturnType<typeof openCorrection>['completeSale']) {
  await waitFor(() => {
    expect(screen.getByTestId('held-close-screen').textContent).toBe('sale');
    expect(screen.queryByText('Loading the saved cart…')).toBeNull();
  });
  fireEvent.click(screen.getByText('Checkout'));
  await screen.findByTestId('payment-modal');
  fireEvent.click(screen.getByText('Confirm cash'));
  await waitFor(() => expect(completeSale).toHaveBeenCalledOnce());
}

describe('ORD-00008 checkout ownership after closing a held correction', () => {
  it('reads the durable slot after close, rejects a late old save, and takes a fresh sale', async () => {
    const { completeSale } = openCorrection();
    const old = await submitSwap();
    const editingPreimage = { ...old, phase: 'editing', submission: undefined };
    const staleGeneration = draftStorage.generation;
    let landOldSave!: () => void;
    const lateSave = new Promise<void>(resolve => { landOldSave = resolve; }).then(() =>
      getBridge().invoke('checkout_draft_put', { ...scope, expectedGeneration: staleGeneration, draft: editingPreimage }));
    draftStorage.afterSetAside = async () => {
      draftStorage.afterSetAside = null;
      landOldSave();
      await expect(lateSave).rejects.toThrow('CHECKOUT_DRAFT_VERSION_CHANGED');
    };
    const invocations = vi.mocked(getBridge().invoke).mock.calls;
    const commandsBeforeClose = invocations.length;
    closeHeldCorrection();
    await waitFor(() => expect(draftStorage.draft?.phase).toBe('editing'));
    expect(draftStorage.draft.checkoutRequestId).not.toBe(old.checkoutRequestId);
    expect(draftStorage.draft.submission).toBeUndefined();
    expect(draftStorage.draft.context.supersedesEditEvent).toBeUndefined();
    expect(draftStorage.setAside.submission.settlementAction.type).toBe('refund');
    expect(invocations.slice(commandsBeforeClose).map(([command]) => command)).toContain('checkout_draft_get');

    fireEvent.click(screen.getByRole('button', { name: 'common.actions.close' }));
    await waitFor(() => expect(draftStorage.draft).toBeNull());
    fireEvent.click(screen.getByText('Start next sale'));
    fireEvent.click(await screen.findByText('Add espresso'));
    await waitFor(() => expect(draftStorage.draft?.context.editMode).toBe(false));
    await takeCashSale(completeSale);
  });

  it('retires the editor while an already issued autosave finishes', async () => {
    const { preflight } = openCorrection();
    preflight.mockRejectedValueOnce(new Error('ORDER_EDIT_SETTLEMENT_PENDING'));
    await waitFor(() => expect(draftStorage.draft?.cartItems).toHaveLength(1));
    const oldIdentity = draftStorage.draft.checkoutRequestId;
    fireEvent.click(screen.getByText('Checkout'));
    await screen.findByTestId('menu-order-held-edit');

    let releasePut!: () => void;
    const putGate = new Promise<void>(resolve => { releasePut = resolve; });
    const pendingPut = vi.fn(async () => putGate);
    draftStorage.beforePut = pendingPut;
    fireEvent.click(screen.getByText('Add espresso'));
    await waitFor(() => expect(pendingPut).toHaveBeenCalledOnce());
    closeHeldCorrection();
    await waitFor(() => expect(mocks.applyEditSettlement).toHaveBeenCalledOnce());
    expect(draftStorage.setAside).toBeNull();
    draftStorage.beforePut = null;
    await act(async () => releasePut());

    await waitFor(() => {
      expect(draftStorage.setAside?.checkoutRequestId).toBe(oldIdentity);
      expect(draftStorage.draft?.phase).toBe('editing');
      expect(draftStorage.draft.checkoutRequestId).not.toBe(oldIdentity);
    });
    expect(draftStorage.draft.cartItems).toHaveLength(2);
  });

  it('hands a second owner the screen after closing a single refused event', async () => {
    mocks.inspect = { success: true, outcome: 'uncertain', canCollect: false,
      recovery: { state: 'refused', response: { success: false, code: 'EDIT_SETTLEMENT_NOT_APPLIED', requoteAllowed: true } } };
    const { completeSale } = openCorrection({
      ...openSale, draftId: 'held-edit', checkoutRequestId: 'held-event', phase: 'checkout_pending',
      context: { editMode: true, editOrderId: orderId, orderType: 'pickup', editExpectedVersion: 1 },
      submission: { action: 'edit_settlement', orderId, client_event_id: 'held-event' },
    });
    draftStorage.afterSetAside = async () => {
      await getBridge().invoke('checkout_draft_put', { ...scope, expectedGeneration: draftStorage.generation, draft: openSale });
      mocks.inspect = null;
    };
    fireEvent.click(await screen.findByText('Check original checkout'));
    fireEvent.click(await screen.findByTestId('menu-edit-close-without-money'));
    await waitFor(() => expect(draftStorage.draft?.checkoutRequestId).toBe('other-sale'));
    expect(draftStorage.setAside?.checkoutRequestId).toBe('held-event');
    await takeCashSale(completeSale);
  });

  it('retires a frozen correction when recovery finds reconciliation already committed', async () => {
    mocks.inspect = { success: true, outcome: 'uncertain', canCollect: false, recovery: { state: 'reconciled' } };
    const { completeEdit } = openCorrection({
      ...openSale, draftId: 'held-edit', checkoutRequestId: 'closed-event', phase: 'checkout_pending',
      context: { editMode: true, editOrderId: orderId, orderType: 'pickup', editExpectedVersion: 1 },
      submission: { action: 'edit_settlement', orderId, client_event_id: 'closed-event', expected_version: 1,
        settlementAction: { type: 'refund', amount: 2 } },
    });
    fireEvent.click(await screen.findByText('Check original checkout'));
    await waitFor(() => expect(draftStorage.draft?.phase).toBe('editing'));
    expect(draftStorage.setAside?.checkoutRequestId).toBe('closed-event');
    expect(draftStorage.draft?.checkoutRequestId).not.toBe('closed-event');
    expect(completeEdit).not.toHaveBeenCalled();
    expect(mocks.applyEditSettlement).not.toHaveBeenCalled();
  });

  it.each(['before readback', 'before the retained cart write'])('shows a second owner’s sale written %s', async timing => {
    const { completeSale } = openCorrection();
    const old = await submitSwap();
    const installOtherSale = async () => {
      await getBridge().invoke('checkout_draft_put', { ...scope, expectedGeneration: draftStorage.generation, draft: openSale });
    };
    if (timing === 'before readback') {
      draftStorage.afterSetAside = installOtherSale;
    } else {
      draftStorage.beforePut = async input => {
        if (input.draft.context.editMode && input.draft.checkoutRequestId !== old.checkoutRequestId) {
          draftStorage.beforePut = null;
          await installOtherSale();
        }
      };
    }
    closeHeldCorrection();

    await waitFor(() => expect(screen.queryByTestId('menu-order-held-edit')).toBeNull());
    expect(draftStorage.draft).toMatchObject({ checkoutRequestId: 'other-sale', cartItems: openSale.cartItems });
    expect(draftStorage.setAside).toMatchObject({ draftId: old.draftId, phase: 'checkout_pending', cartItems: old.cartItems });
    await takeCashSale(completeSale);
    expect(completeSale).toHaveBeenCalledWith(expect.objectContaining({ clientRequestId: 'other-sale' }));
  });
});
