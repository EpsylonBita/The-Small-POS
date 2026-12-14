import React from 'react';
import { cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { I18nextProvider } from 'react-i18next';
import { afterEach, assert, beforeEach, describe, expect, it, vi } from 'vitest';
import i18n from '../../../../lib/i18n';
import { formatCurrency } from '../../../utils/format';
import { TillHealthWindow, type TillHealthOrderDetails } from '../TillHealthWindow';
import { buildSyncRecoveryIssues } from '../sync-recovery-issues';
import { buildTillHealthCards, issueFamily, type TillHealthCard } from '../till-health-model';
import { healthy, refusedRow, tillHealthFixture } from './till-health-fixtures';

const money = (amount: number) => formatCurrency(amount, 'CHF', 'el');
const normalize = (value: string) => value.replace(/\s+/g, ' ');

function balance(orderId: string, totalAmount: number, settledAmount = 0, orderNumber = '') {
  return {
    orderId, orderNumber, totalAmount, settledAmount, currency: 'CHF',
    paymentStatus: settledAmount ? 'partial' : 'pending', paymentMethod: 'cash',
    reasonCode: settledAmount ? 'split_payment_incomplete' : 'no_persisted_payment',
    reasonText: 'Outstanding balance', suggestedFix: 'Review the order',
  };
}

function renderBalances(details: ReturnType<typeof balance>[], printer = false, solved: TillHealthCard[] = []) {
  const { issues } = buildSyncRecoveryIssues({
    systemHealth: {
      ...healthy,
      checkoutPaymentBlockers: { count: details.length, details, sourceWindow: 'active_shift' },
    },
  });
  const cards = buildTillHealthCards({
    issues, attempts: [], problem: 'ready', printerNeedsAttention: printer, canSend: false,
  });
  const orderDetails = new Map<string, TillHealthOrderDetails>();
  for (const { orderId, orderNumber, totalAmount, currency } of details) {
    orderDetails.set(orderId, {
      number: orderNumber || null, type: 'pickup', total: money(totalAmount), currency,
    });
  }
  const fixture = tillHealthFixture('issue');
  const onCardAction = vi.fn();
  render(<I18nextProvider i18n={i18n}>
    <TillHealthWindow {...fixture} cards={[...cards, ...solved]} orderDetails={orderDetails}
      services={{ ...fixture.services, printer: printer ? 'attention' : 'ready' }}
      onCardAction={onCardAction} onClose={vi.fn()} onRefresh={vi.fn()}
      onAskSupport={vi.fn()} onDismissSolved={vi.fn()} support={null} />
  </I18nextProvider>);
  const dialog = within(screen.getByRole('dialog', { name: i18n.t('tillHealth.title') }));
  return { cards, onCardAction, dialog };
}

beforeEach(async () => { await i18n.changeLanguage('el'); });
afterEach(async () => {
  cleanup();
  await i18n.changeLanguage('en');
});

describe('Till health balances', () => {
  it('counts four pickup balances and the printer, with one localized amount and the correct action per order', () => {
    const details = [38.5, 22, 33.5, 29.5].map((amount, index) => balance(`pickup-${index}`, amount));
    const { cards, onCardAction, dialog } = renderBalances(details, true);
    expect(dialog.getByRole('heading', { name: '5 θέματα χρειάζονται έλεγχο' })).toBeVisible();
    const articles = dialog.getAllByRole('article');
    expect(articles).toHaveLength(5);
    for (const { orderId, totalAmount } of details) {
      const order = articles.find(node => normalize(node.textContent ?? '').includes(normalize(money(totalAmount))));
      assert(order, `Missing balance for ${orderId}`);
      expect(order).toHaveTextContent(i18n.t('tillHealth.orderType.pickup'));
      expect(order.textContent?.match(/\d+[.,]\d{2}/g)).toHaveLength(1);
      const card = cards.find(candidate => candidate.issue?.orderId === orderId);
      assert(card, `Missing action for ${orderId}`);
      fireEvent.click(within(order).getByRole('button', { name: i18n.t('tillHealth.action.openPayment') }));
      expect(onCardAction).toHaveBeenLastCalledWith(card, card.action);
    }
    fireEvent.click(dialog.getByRole('button', { name: i18n.t('tillHealth.action.printer') }));
    expect(onCardAction).toHaveBeenLastCalledWith(cards.find(card => card.localAction === 'printer'), undefined);
    expect(onCardAction).toHaveBeenCalledTimes(5);
  });

  it('distinguishes an earlier open shift from the queue it blocks without exposing internal details', () => {
    const failure = 'PARITY_ITEM_REJECTED:STAFF_SHIFT_ALREADY_ACTIVE: Staff already has an unresolved active shift from 2026-12-11 (private-shift-id)';
    const { issues } = buildSyncRecoveryIssues({
      systemHealth: {
        ...healthy,
        parityQueueStatus: { pending: 1, failed: 1, conflicts: 0, total: 2 },
        syncBlockerDetails: [{
          queue: 'parity_sync_queue', queueItemId: 'failed-shift-row', entityType: 'staff_shifts',
          entityId: 'new-shift-id', queueStatus: 'failed', operation: 'INSERT', blockerReason: failure,
        }],
      },
      lastParitySync: { status: 'failed', trigger: 'manual', processed: 0, failed: 1, remaining: 2,
        error: 'PARITY_SYNC_PARTIAL', conflicts: 0, startedAt: '2026-12-13T18:10:00Z', legacySyncTriggered: false },
      parityItems: [
        { ...refusedRow('failed-shift-row', 'new-shift-id'), tableName: 'staff_shifts', operation: 'INSERT',
          status: 'failed', moduleType: 'shifts', errorMessage: failure },
        { ...refusedRow('pending-order-row', 'awaiting-order'), operation: 'INSERT', status: 'pending',
          errorMessage: 'SHIFT_WAITING_FOR_CHECK_IN: Waiting for check-in' },
      ],
    });
    const cards = buildTillHealthCards({ issues, attempts: [], problem: 'ready', printerNeedsAttention: false, canSend: false });
    expect(cards.filter(card => card.family === 'shiftAlreadyActive')).toHaveLength(1);
    expect(cards.filter(card => card.family === 'shiftSyncWaiting')).toHaveLength(1);
    const { dialog } = renderBalances([], false, cards);
    for (const family of ['shiftAlreadyActive', 'shiftSyncWaiting']) {
      expect(dialog.getByRole('heading', { name: i18n.t(`tillHealth.families.${family}.title`) })).toBeVisible();
    }
    expect(dialog.queryByText(/private-shift-id|STAFF_SHIFT_ALREADY_ACTIVE|new-shift-id/)).toBeNull();
    const shift = cards.find(card => card.family === 'shiftAlreadyActive')!.issue!;
    expect(issueFamily({ ...shift, entityType: 'customers' })).toBe('sending');
    expect(issueFamily({ ...shift, code: 'other', params: { blockerReason: 'Other: STAFF_SHIFT_ALREADY_ACTIVE' } })).toBe('sending');
  });

  it('labels the total and the smaller balance on a partially paid order', () => {
    const { dialog } = renderBalances([balance('partial', 38.5, 10, '00042')]);
    const order = dialog.getByRole('article');
    expect(order).toHaveTextContent('#00042');
    expect(order).toHaveTextContent('Σύνολο');
    expect(order).toHaveTextContent(normalize(money(38.5)));
    expect(order).toHaveTextContent('Υπόλοιπο');
    expect(order).toHaveTextContent(normalize(money(28.5)));
  });

  it('keeps the singular heading while solved actions are still visible', () => {
    const { dialog } = renderBalances([balance('only-open', 22)], false, [
      ...tillHealthFixture('solved').cards,
      { id: 'send', family: 'waiting', pending: false, sendPhase: 'solved' },
    ]);
    expect(dialog.getByRole('heading', { name: i18n.t('tillHealth.states.issue.title') })).toBeVisible();
  });
});
