import React from 'react';
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import ts from 'typescript';
import en from '../../../locales/en.json';
import { usePrivilegedActionConfirmation } from '../../hooks/usePrivilegedActionConfirmation';
import { commitMenuOrderEdit, type MenuOrderEditData } from '../../services/MenuOrderEdit';
import { isPrivilegedConfirmationCancelled } from '../../utils/privileged-actions';

const mocks = vi.hoisted(() => ({ confirm: vi.fn(), available: vi.fn() }));

vi.mock('../../../lib', () => ({
  getBridge: () => ({ auth: { confirmPrivilegedAction: mocks.confirm } }),
}));
vi.mock('../../services/manager-approval', () => ({ managerApprovalAvailable: mocks.available }));
vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string, options?: { defaultValue?: string }) =>
    key.split('.').reduce<any>((item, part) => item?.[part], en) ?? options?.defaultValue ?? key }),
}));
vi.mock('../auth/PINLoginModal', () => ({
  default: ({ isOpen, title, subtitle, onSubmit, onClose, blockedMessage }: any) => isOpen && (
    <section role="dialog">
      <h2>{title}</h2>
      <p>{subtitle}</p>
      {!blockedMessage && <button onClick={() => void onSubmit('')}>Confirm approval</button>}
      <button onClick={onClose}>Cancel approval</button>
    </section>
  ),
}));

type Runner = ReturnType<typeof usePrivilegedActionConfirmation>['runWithPrivilegedConfirmation'];

function Harness({ run, settled }: { run: (approval: Runner) => Promise<unknown>; settled: (result?: unknown) => void }) {
  const { runWithPrivilegedConfirmation, confirmationModal } = usePrivilegedActionConfirmation();
  return <>
    <button onClick={() => void run(runWithPrivilegedConfirmation).then(() => settled(), settled)}>Save</button>
    {confirmationModal}
  </>;
}

// Load the real callback with its lexical dependencies, matching the nearby
// edit-money-drawer-owner tests without mounting unrelated order widgets.
function componentCallback(file: string, name: string, bindings: Record<string, unknown>) {
  const sourcePath = resolve(dirname(fileURLToPath(import.meta.url)), file);
  const source = ts.createSourceFile(file, readFileSync(sourcePath, 'utf8'),
    ts.ScriptTarget.ESNext, true, ts.ScriptKind.TSX);
  function find(node: ts.Node): ts.Expression | undefined {
    if ((ts.isVariableDeclaration(node) || ts.isPropertyAssignment(node)) &&
      node.name.getText(source) === name && node.initializer && ts.isArrowFunction(node.initializer)) {
      return node.initializer;
    }
    return ts.forEachChild(node, find);
  }
  const initializer = find(source);
  if (!initializer) throw new Error(`Could not find ${name}`);
  const code = ts.transpileModule(`const callback = ${initializer.getText(source)};`, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText;
  return new Function(...Object.keys(bindings), `${code}\nreturn callback;`)(...Object.values(bindings));
}

function refusal(operation: string) {
  return { code: 'REAUTH_REQUIRED', scope: 'cash_drawer_control',
    approval: 'void_payments', operation, reasonCode: 'approver_required' };
}

beforeEach(() => {
  mocks.confirm.mockReset().mockResolvedValue({ success: true });
  mocks.available.mockReset().mockResolvedValue({ available: true, permission: 'pos.refunds.process' });
});
afterEach(cleanup);

describe('WIN6 expected red on 06o', () => {
  it('the dashboard corrects the same payment only after the named approval', async () => {
    const updatePaymentMethod = vi.fn().mockRejectedValueOnce(refusal('correct_payment_method'))
      .mockResolvedValue({ success: true });
    const settled = vi.fn();
    render(<Harness settled={settled} run={approval => componentCallback('../OrderDashboard.tsx', 'handlePaymentMethodSave', {
      bridge: { payments: { updatePaymentMethod } }, runPaymentApproval: approval,
      editPaymentTarget: { orderId: 'order-1', payments: [{ id: 'payment-1', method: 'cash' }] },
      t: (key: string) => key, toast: { success: vi.fn(), error: vi.fn() }, isPrivilegedConfirmationCancelled,
      localizePaymentMethodEditError: () => 'Payment method update failed',
      loadOrders: vi.fn(), setIsUpdatingPaymentMethod: vi.fn(), setShowEditPaymentModal: vi.fn(),
      setEditPaymentTarget: vi.fn(), setPendingEditOrders: vi.fn(), setEditingSingleOrder: vi.fn(), clearBulkSelection: vi.fn(),
    })('payment-1', 'card')} />);
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(await screen.findByRole('heading', { name: 'Correct payment method' })).toBeVisible();
    expect(screen.getByText('Ask someone who can correct the payment method to enter their own PIN.')).toBeVisible();
    expect(updatePaymentMethod).toHaveBeenCalledTimes(1);
    expect(mocks.available).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Confirm approval' }));
    await waitFor(() => expect(settled).toHaveBeenCalledTimes(1));
    expect(updatePaymentMethod.mock.calls).toEqual([
      ['order-1', 'card', 'payment-1'], ['order-1', 'card', 'payment-1'],
    ]);
  });

  it.each(['confirm', 'cancel'])('the edit refund checks approval before freezing, then handles %s', async decision => {
    const applyEditSettlement = vi.fn().mockRejectedValueOnce(JSON.stringify(refusal('refund')))
      .mockResolvedValue({ success: true });
    const freeze = vi.fn().mockResolvedValue(undefined);
    const settled = vi.fn();
    const orders = { applyEditSettlement } as unknown as Parameters<typeof commitMenuOrderEdit>[0];
    const orderData: MenuOrderEditData = {
      orderId: 'order-1', client_event_id: 'edit-1', expected_version: 3, expected_local_version: 1,
      items: [{ id: 'item', name: 'Coffee', quantity: 1, price: 4 }], total: 4,
    };
    render(<Harness settled={settled} run={runWithPrivilegedConfirmation => commitMenuOrderEdit(orders, orderData, {
      type: 'refund', refunds: [{ paymentId: 'payment-1', amount: 2, refundMethod: 'cash', reason: 'Edit settlement' }],
    }, { beforeCommit: componentCallback('../modals/MenuModal.tsx', 'beforeCommit', {
      orderData, editOrderId: orderData.orderId, frozenSubmission: null, bridge: { orders },
      draftSnapshot: {}, draftPersistence: { freeze }, runWithPrivilegedConfirmation,
    }) })} />);
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    expect(await screen.findByRole('heading', { name: 'Refund' })).toBeVisible();
    expect(screen.getByText('This refund needs the PIN of someone allowed to give money back.')).toBeVisible();
    expect(freeze).not.toHaveBeenCalled();
    expect(mocks.available).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: decision === 'confirm' ? 'Confirm approval' : 'Cancel approval' }));
    await waitFor(() => expect(settled).toHaveBeenCalledTimes(1));
    const request = applyEditSettlement.mock.calls[0][0];
    if (decision === 'confirm') {
      expect(applyEditSettlement.mock.calls).toEqual([[request, true], [request, true], [request]]);
      expect(freeze).toHaveBeenCalledTimes(1);
      expect(freeze.mock.invocationCallOrder[0]).toBeLessThan(applyEditSettlement.mock.invocationCallOrder[2]);
    } else {
      expect(applyEditSettlement.mock.calls).toEqual([[request, true]]);
      expect(freeze).not.toHaveBeenCalled();
      expect(isPrivilegedConfirmationCancelled(settled.mock.calls[0][0])).toBe(true);
    }
  });
});

// Characterization: an unknown operation uses the shared approval copy.
it('keeps the generic title and reason for an unknown operation', async () => {
  const action = vi.fn().mockRejectedValueOnce(refusal('future_action')).mockResolvedValue('saved');
  render(<Harness settled={vi.fn()} run={approval => approval({ scope: 'cash_drawer_control', action, title: 'Approve action' })} />);
  fireEvent.click(screen.getByRole('button', { name: 'Save' }));
  expect(await screen.findByRole('heading', { name: 'Approve action' })).toBeVisible();
  expect(screen.getByText(en.auth.managerApproval.subtitle)).toBeVisible();
  await waitFor(() => expect(mocks.available).toHaveBeenCalledWith('void_payments'));
});
