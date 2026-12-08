import React from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';

// Item D1, fix review 30/09/2026. An order that still owes money could not be
// cancelled from its table check: a table released with money owed left it
// open (the server no longer cancels it), payable but never cancellable.
// The check now cancels it explicitly: a reason, then the manager's
// approval, then the table's session ends and the table is freed.

const mocks = vi.hoisted(() => ({
  get: vi.fn(),
  patch: vi.fn(),
  post: vi.fn(),
  record: vi.fn(),
  enqueueOpen: vi.fn(),
  retryable: vi.fn().mockReturnValue(false),
  invoke: vi.fn(),
  emit: vi.fn(),
  orders: vi.fn(),
  payments: vi.fn(),
  snapshot: vi.fn(),
  cancelWithApproval: vi.fn(),
  confirmPrivilegedAction: vi.fn(),
  toastError: vi.fn(),
  t: (_key: string, options: any) =>
    String(options?.defaultValue || _key).replace(/\{\{(\w+)\}\}/g, (_match, name) =>
      String(options?.[name] ?? ''),
    ),
  directory: vi.fn().mockResolvedValue({ staff: [] }),
}));
vi.mock('../../../contexts/i18n-context', () => ({ useI18n: () => ({ t: mocks.t }) }));
vi.mock('../../../utils/api-helpers', () => ({
  posApiGet: mocks.get,
  posApiPatch: mocks.patch,
  posApiPost: mocks.post,
}));
vi.mock('../../../../lib', () => ({
  getBridge: () => ({
    invoke: mocks.invoke,
    orders: { getAll: mocks.orders, cancelWithApproval: mocks.cancelWithApproval },
    payments: {
      getOrderPayments: mocks.payments,
      getPaidItems: async () => [],
      getSettlementSnapshot: mocks.snapshot,
      recordPayment: mocks.record,
    },
    staffAuth: { refreshDirectory: mocks.directory },
    auth: { confirmPrivilegedAction: mocks.confirmPrivilegedAction },
  }),
  emitCompatEvent: mocks.emit,
}));
vi.mock('../../../utils/tableSessionOfflineQueue', () => ({
  isRetryableTableServiceError: mocks.retryable,
  enqueueTableSessionOpen: mocks.enqueueOpen,
  enqueueTableSessionUpdate: vi.fn(async () => 'queued'),
}));
vi.mock('../../../utils/format', () => ({
  formatCurrency: (amount: number) => `EUR ${amount.toFixed(2)}`,
}));
vi.mock('react-i18next', () => ({ useTranslation: () => ({ i18n: { language: 'en' }, t: (key: string) => ({ 'modals.orderCancellation.confirm': 'Cancel the order', 'modals.orderCancellation.keepOrder': 'Keep order', 'modals.orderCancellation.cashDrawer': 'Cash drawer', 'modals.orderCancellation.bank': 'Bank' }[key] ?? key) }) }));
vi.mock('react-hot-toast', () => ({
  default: Object.assign(vi.fn(), { success: vi.fn(), error: mocks.toastError, dismiss: vi.fn() }),
}));
vi.mock('framer-motion', () => {
  // founder 11/11/2026: motion mocks support the glass reveals; behavioral assertions stay unchanged.
  // Any tag (div, button, fieldset…), one component per tag so a re-render never remounts it.
  const cache = new Map<string, any>();
  const motion = new Proxy({}, {
    get: (_target, tag: string) => {
      if (!cache.has(tag)) {
        cache.set(tag, React.forwardRef(
          ({ children, initial, animate, exit, transition, whileTap, whileHover, layout, layoutId, variants, ...props }: any, ref: any) =>
            React.createElement(tag, { ref, ...props }, children),
        ));
      }
      return cache.get(tag);
    },
  });
  return {
    useReducedMotion: () => false,
    AnimatePresence: ({ children }: any) => children,
    motion,
  };
});
import { TableCheckManagerModal } from '../TableCheckManagerModal';

const sessionId = '11111111-1111-4111-8111-111111111111';
const line = { id: 'line-1', menu_item_id: 'menu-1', name: 'Coffee', quantity: 3, unit_price: 10, total_price: 30 };
const order = {
  id: 'local-order',
  supabase_id: 'remote-order',
  table_id: 'T01',
  table_number: 'T01',
  table_session_id: sessionId,
  order_type: 'dine-in',
  status: 'pending',
  total_amount: 30,
  items: [line],
};
const table: any = {
  id: 'T01',
  tableNumber: 'T01',
  tableSessionId: sessionId,
  currentOrderId: 'remote-order',
  status: 'occupied',
  branchId: 'branch',
  organizationId: 'org',
};
const session = {
  id: sessionId,
  primary_table_id: 'T01',
  active_order_id: 'remote-order',
  status: 'open',
  guest_count: 1,
  order: {
    id: 'remote-order',
    table_session_id: sessionId,
    table_id: 'T01',
    table_display_number: 'T01',
    total_amount: 30,
    order_items: [line],
  },
  items: [{ order_item_id: 'line-1', quantity: 3, status: 'open' }],
  balance: { order_total: 30, paid_total: 0, outstanding_balance: 30 },
  payments: [],
};
const onClose = vi.fn();
const refresh = vi.fn();

describe('cancelling an owing order from its table check', { timeout: 20_000 }, () => {
  afterEach(cleanup);
  beforeEach(() => {
    mocks.invoke.mockReset().mockImplementation(async (_command, args) => ({ success: true, ...args, requiresReturn: false, requiresHandback: false, amountCents: 0, currency: 'EUR', generation: 'generation-1', requestId: 'cancel-event-1' }));
    mocks.orders.mockResolvedValue([order]);
    mocks.payments.mockResolvedValue([]);
    mocks.snapshot.mockReset().mockResolvedValue({ netPaid: 0, outstandingAmount: 30, cancelRefusal: null });
    mocks.get.mockReset().mockResolvedValue({ success: true, data: { success: true, session } });
    mocks.patch.mockReset().mockResolvedValue({ success: true, data: { success: true } });
    mocks.cancelWithApproval.mockReset().mockResolvedValue({ success: true, orderId: 'local-order', data: { workflow: {
      affected_session_ids: [sessionId, 'sibling-check'], affected_table_ids: ['T01', 'T02'],
    } } });
    mocks.emit.mockClear();
    mocks.toastError.mockClear();
    onClose.mockClear();
  });

  it('asks a reason, runs the approval, cancels the order and frees the table', async () => {
    render(
      <TableCheckManagerModal
        isOpen
        tables={[table]}
        table={table}
        localOrders={[order] as any}
        onClose={onClose}
        onAddItems={vi.fn()}
        onRefreshOrders={refresh}
        onRefreshTables={refresh}
      />,
    );
    await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel the order' }));
    });
    const sheet = screen.getAllByRole('dialog').at(-1)!;
    const confirm = within(sheet).getByRole('button', { name: 'Cancel the order' });
    expect((confirm as HTMLButtonElement).disabled).toBe(true);
    fireEvent.change(within(sheet).getByRole('textbox'), {
      target: { value: 'The customer left without ordering' },
    });
    await act(async () => {
      fireEvent.click(within(sheet).getByRole('button', { name: 'Cancel the order' }));
    });

    await waitFor(() =>
      expect(mocks.cancelWithApproval).toHaveBeenCalledWith(expect.objectContaining({
        orderId: 'remote-order',
        reason: 'The customer left without ordering',
        tableSessionId: sessionId,
      })),
    );
    expect(mocks.patch).not.toHaveBeenCalled();
    expect(mocks.emit).toHaveBeenCalledWith('table-session-settled', expect.objectContaining({ tableId: 'T01', releaseStatus: 'available' }));
    expect(mocks.emit).toHaveBeenCalledWith('table-session-settled', expect.objectContaining({ tableId: 'T02', releaseStatus: 'available' }));
    expect(onClose).toHaveBeenCalled();
  });

  // 07/12/2026: a paid check left on screen opened its table again. Staff saw the server's English refusal, and an open
  // that can never be sent was queued every 30 seconds. Opening a check before its order was uploaded also sent that
  // order's own open again, changed, and the server refused one of the two for good.
  describe('a table the server has no open check for', () => {
    const openTable = { ...table, tableSessionId: null, currentOrderId: 'local-order' };
    const uploaded = { ...order, table_session_id: null };
    const base = { isOpen: true, table: openTable, tables: [openTable], onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const settle = () => act(async () => { await new Promise(resolve => setTimeout(resolve, 50)); });
    const opensNothing = () => {
      expect(mocks.post).not.toHaveBeenCalled();
      expect(mocks.enqueueOpen).not.toHaveBeenCalled();
    };
    beforeEach(() => {
      mocks.post.mockReset().mockResolvedValue({ success: false, error: 'Waiting for parent order sync' });
      mocks.enqueueOpen.mockReset().mockResolvedValue(undefined);
      mocks.retryable.mockImplementation((error: Error) => /parent order sync/.test(error.message));
      mocks.get.mockReset().mockResolvedValue({ success: true, data: { success: true, sessions: [] } });
    });
    afterEach(() => { mocks.retryable.mockReturnValue(false); });

    it('closes a paid check once the server has closed it', async () => {
      mocks.orders.mockResolvedValue([uploaded]);
      mocks.get.mockImplementation(async (path: string) => ({ success: true, data: path.includes('?')
        ? { success: true, sessions: [{ id: sessionId }] } : { success: true, session } }));
      const view = render(<TableCheckManagerModal {...base} localOrders={[uploaded] as any} />);
      await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());

      const paid = { ...uploaded, payment_status: 'paid' };
      mocks.orders.mockResolvedValue([paid]);
      mocks.get.mockImplementation(async (path: string) => ({ success: true, data: path.includes('?')
        ? { success: true, sessions: [] }
        : { success: true, session: { ...session, status: 'closed', balance: { order_total: 30, paid_total: 30, outstanding_balance: 0 } } } }));
      view.rerender(<TableCheckManagerModal {...base} localOrders={[paid] as any} />);
      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      opensNothing();
      expect(mocks.toastError).not.toHaveBeenCalled();
    });

    it('keeps the check on screen when its table goes to the next party', async () => {
      mocks.orders.mockResolvedValue([uploaded]);
      const answer = (listed: string) => mocks.get.mockImplementation(async (path: string) => ({ success: true, data: path.includes('?')
        ? { success: true, sessions: [{ id: listed }] } : { success: true, session: { ...session, id: path.split('/').at(-1) } } }));
      answer(sessionId);
      const view = render(<TableCheckManagerModal {...base} localOrders={[uploaded] as any} />);
      await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
      mocks.get.mockClear();
      answer('next-party');
      view.rerender(<TableCheckManagerModal {...base} localOrders={[{ ...uploaded }] as any} />);
      await settle();
      expect(mocks.get.mock.calls.map(([path]) => path)).toEqual([`/api/pos/table-sessions/${sessionId}`]);
    });

    it('shows a new order that is not uploaded without opening its table a second time', async () => {
      const fresh = { ...uploaded, supabase_id: null };
      mocks.orders.mockResolvedValue([fresh]);
      const view = render(<TableCheckManagerModal {...base} localOrders={[fresh] as any} />);
      await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
      view.rerender(<TableCheckManagerModal {...base} localOrders={[{ ...fresh }] as any} />);
      await settle();
      opensNothing();
      expect(onClose).not.toHaveBeenCalled();
    });

    // 07/12/2026: without internet the server's answers are saved copies. The table's previous party was shown as the
    // new order's check, and its payment went to their order.
    describe('whose saved check is the previous party\'s', () => {
      const theirs = { ...session, id: 'their-check', active_order_id: 'their-order' };
      beforeEach(() => {
        mocks.record.mockReset().mockResolvedValue({ success: true });
        mocks.get.mockImplementation(async (path: string) => ({ success: true, stale: true, data: { success: true,
          ...(path.includes('?') ? { sessions: [theirs] } : { session: path.endsWith('their-check') ? theirs : session }) } }));
      });
      const pay = async (shown: any) => {
        mocks.orders.mockResolvedValue([shown]);
        render(<TableCheckManagerModal {...base} localOrders={[shown] as any} />);
        await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
        fireEvent.click(screen.getByRole('button', { name: 'Pay' }));
        await act(async () => { fireEvent.click(within(screen.getAllByRole('dialog').at(-1)!).getByRole('button', { name: 'Card' })); });
        expect(mocks.record).toHaveBeenCalledTimes(1);
        return mocks.record.mock.calls[0][0].orderId;
      };

      it('pays a new order that is not uploaded', async () => {
        expect(await pay({ ...uploaded, supabase_id: null })).toBe('local-order');
      });

      it('pays an uploaded order by its own check', async () => {
        expect(await pay({ ...uploaded, table_session_id: sessionId })).toBe('remote-order');
      });

      it('pays an uploaded order by its own check in the saved list', async () => {
        mocks.get.mockImplementation(async (path: string) => ({ success: true, stale: true, data: { success: true,
          ...(path.includes('?') ? { sessions: [theirs, session] } : { session: path.endsWith('their-check') ? theirs : session }) } }));
        expect(await pay(uploaded)).toBe('remote-order');
      });
    });

    it('closes the till\'s own copy of a check that was paid and has since been uploaded', async () => {
      const fresh = { ...uploaded, supabase_id: null, payment_status: 'paid' };
      mocks.orders.mockResolvedValue([fresh]);
      const view = render(<TableCheckManagerModal {...base} localOrders={[fresh] as any} />);
      await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
      mocks.orders.mockResolvedValue([{ ...fresh, supabase_id: 'remote-order' }]);
      view.rerender(<TableCheckManagerModal {...base} localOrders={[{ ...fresh, supabase_id: 'remote-order' }] as any} />);
      await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
      opensNothing();
    });

    it.each([
      ['paid', [{ ...uploaded, payment_status: 'paid' }]],
      ['not on this till', []],
    ])('does not open it for an order that is %s', async (_what, orders) => {
      mocks.orders.mockResolvedValue(orders);
      render(<TableCheckManagerModal {...base} localOrders={orders as any} />);
      await waitFor(() => expect(mocks.toastError).toHaveBeenCalledWith('Failed to load table check'));
      opensNothing();
    });

    it('opens it again for an uploaded order still to be paid', async () => {
      mocks.orders.mockResolvedValue([uploaded]);
      mocks.post.mockResolvedValue({ success: false, error: 'Open retry conflicts with recorded event' });
      render(<TableCheckManagerModal {...base} localOrders={[uploaded] as any} />);
      await waitFor(() => expect(mocks.post).toHaveBeenCalledTimes(1));
      expect(mocks.post).toHaveBeenCalledWith('/api/pos/table-sessions', expect.objectContaining({ client_order_id: 'remote-order' }));
      // Staff never see the server's own words.
      await waitFor(() => expect(mocks.toastError).toHaveBeenCalledWith('Failed to load table check'));
    });
  });

  it('keeps waiter selection open when the standalone caller omits localOrders', async () => {
    // Bound subsequent reads so the broken reload loop fails through observable UI,
    // rather than leaving the test runner in an unbounded promise/render loop.
    mocks.get.mockResolvedValueOnce({ success: true, data: { success: true, session } })
      .mockImplementation(() => new Promise(() => {}));
    mocks.directory.mockResolvedValue({ staff: [{ id: 'waiter-1', name: 'Alice Waiter', isActive: true, canLoginPos: true }] });
    render(<TableCheckManagerModal isOpen tables={[table]} table={table} onClose={onClose}
      onAddItems={vi.fn()} onRefreshOrders={refresh} onRefreshTables={refresh} />);
    await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Assign' }));
    const sheet = screen.getAllByRole('dialog').at(-1)!;
    fireEvent.click(within(sheet).getByRole('button', { name: /Alice Waiter/ }));
    expect(within(sheet).getByRole('button', { name: 'Save Waiter' })).toBeInTheDocument();
    expect(screen.getAllByRole('dialog')).toContain(sheet);
    expect(mocks.get).toHaveBeenCalledTimes(1);
  });

  it('preserves a payment draft through a periodic same-check parent snapshot refresh, including the read in flight', async () => {
    const canonical = { ...session, snapshot_revision: 21, order: { ...session.order, version: 7 } };
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: canonical } });
    const base = { isOpen: true, table, tables: [table], localOrders: [order] as any, onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const view = render(<TableCheckManagerModal {...base} />);
    await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Pay' }));
    const sheet = screen.getAllByRole('dialog').at(-1)!;
    const fields = within(sheet).getAllByRole('textbox');
    fireEvent.change(fields[0], { target: { value: '12.34' } });
    fireEvent.change(fields[1], { target: { value: '1.50' } });
    fireEvent.change(fields[2], { target: { value: '2' } });
    let finishRead!: (value: unknown) => void;
    mocks.get.mockImplementationOnce(() => new Promise(resolve => { finishRead = resolve; }));
    view.rerender(<TableCheckManagerModal {...base} table={{ ...table }} localOrders={[{ ...order }] as any}
      onRefreshTables={vi.fn()} />);
    await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(2));
    expect(screen.getAllByRole('dialog')).toContain(sheet);
    expect(within(sheet).getAllByRole('textbox').map(field => (field as HTMLInputElement).value)).toEqual(['12,34', '1,50', '2']);
    await act(async () => { finishRead({ success: true, data: { success: true, session: { ...canonical } } }); });
    expect(screen.getAllByRole('dialog')).toContain(sheet);
    expect(within(sheet).getAllByRole('textbox').map(field => (field as HTMLInputElement).value)).toEqual(['12,34', '1,50', '2']);
    expect(mocks.toastError).not.toHaveBeenCalled();
  });

  it.each(['Pay', 'Cancel the order'])('keeps the %s dialog when an upload only moves the check\'s revision and version', async (opener) => {
    const canonical = { ...session, snapshot_revision: 12, order: { ...session.order, version: 5 } };
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: canonical } });
    const base = { isOpen: true, table, tables: [table], localOrders: [order] as any, onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const view = render(<TableCheckManagerModal {...base} />);
    await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: opener })); });
    const field = within(screen.getAllByRole('dialog').at(-1)!).getAllByRole('textbox')[0];
    mocks.get.mockResolvedValue({ success: true, data: { success: true,
      session: { ...canonical, snapshot_revision: 16, order: { ...canonical.order, version: 6 } } } });
    view.rerender(<TableCheckManagerModal {...base} localOrders={[{ ...order, version: 6 }] as any} />);
    await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(2));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 50)); });
    expect(field).toBeInTheDocument();
    expect(mocks.toastError).not.toHaveBeenCalled();
  });

  // 07/12/2026: the payment of a check opened seconds after its order closed by itself with "The check changed" once
  // the order was uploaded: the same lines and money came back under the server's ids.
  describe('a check opened before its order is uploaded', () => {
    const lines = [line, { ...line, id: 'line-2', name: 'Tea', menu_item_id: 'menu-2', quantity: 1, unit_price: 5, total_price: 5 }];
    const fresh = { ...order, supabase_id: null, table_session_id: null, total_amount: 35, items: lines };
    const freshTable = { ...table, tableSessionId: null, currentOrderId: 'local-order' };
    // Another order of the lines, another id for each, and the fields only the server keeps.
    const uploaded = (extra: Record<string, unknown> = {}) => ({
      ...session, snapshot_revision: 1,
      order: { ...session.order, version: 1, total_amount: 35, order_items: [...lines].reverse().map(item => ({ ...item, id: `server-${item.id}` })) },
      items: lines.map(item => ({ id: `allocation-${item.id}`, order_item_id: `server-${item.id}`, quantity: item.quantity, status: 'open', updated_at: 'now' })),
      balance: { order_total: 35, paid_total: 0, outstanding_balance: 35, order_status: 'pending' }, ...extra,
    });
    const open = async () => {
      mocks.record.mockReset().mockResolvedValue({ success: true });
      mocks.orders.mockResolvedValue([fresh]);
      mocks.get.mockResolvedValue({ success: true, data: { success: true, sessions: [] } });
      mocks.post.mockReset().mockResolvedValue({ success: false, error: 'busy' });
      const base = { isOpen: true, table: freshTable, tables: [freshTable], localOrders: [fresh] as any, onClose,
        onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
      const view = render(<TableCheckManagerModal {...base} />);
      await waitFor(() => expect(screen.getByText('Tea')).toBeInTheDocument());
      return async (next: unknown) => {
        mocks.get.mockReset().mockImplementation(async (path: string) => ({ success: true, data: path.includes('?')
          ? { success: true, sessions: [{ id: sessionId }] } : { success: true, session: next } }));
        const sent = { ...fresh, supabase_id: 'remote-order' };
        mocks.orders.mockResolvedValue([sent]);
        view.rerender(<TableCheckManagerModal {...base} localOrders={[sent] as any} />);
        await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(2));
        await act(async () => { await new Promise(resolve => setTimeout(resolve, 50)); });
      };
    };

    it('keeps its payment open and collects for the uploaded check', async () => {
      const upload = await open();
      fireEvent.click(screen.getByRole('button', { name: 'Pay' }));
      const sheet = screen.getByRole('dialog', { name: 'Pay Table' });
      await upload(uploaded());
      expect(sheet).toBeInTheDocument();
      expect(mocks.toastError).not.toHaveBeenCalled();

      await act(async () => { fireEvent.click(within(sheet).getByRole('button', { name: 'Card' })); });
      expect(mocks.record).toHaveBeenCalledTimes(1);
      expect(mocks.record).toHaveBeenCalledWith(expect.objectContaining({
        orderId: 'remote-order', tableSessionId: sessionId, method: 'card', amount: 35 }));
    });

    it('follows the chosen line to its uploaded id', async () => {
      const upload = await open();
      fireEvent.pointerDown(screen.getByText('Tea'), { button: 0 });
      fireEvent.pointerUp(screen.getByText('Tea'));
      fireEvent.click(screen.getByRole('button', { name: 'Pay Item' }));
      await upload(uploaded());
      expect(mocks.toastError).not.toHaveBeenCalled();

      await act(async () => { fireEvent.click(within(screen.getAllByRole('dialog').at(-1)!).getByRole('button', { name: /Card/ })); });
      expect(mocks.record.mock.calls[0][0].items).toEqual([expect.objectContaining({ order_item_id: 'server-line-2', itemAmount: 5 })]);
    });

    it.each([
      ['money', { balance: { order_total: 35, paid_total: 10, outstanding_balance: 25 } }],
      ['lines', { order: { ...session.order, total_amount: 35, order_items: [{ ...line, id: 'server-line-1' }, { ...lines[1], id: 'server-line-2', menu_item_id: 'menu-3' }] } }],
    ])('still closes its payment when the uploaded check has other %s', async (_what, extra) => {
      const upload = await open();
      fireEvent.click(screen.getByRole('button', { name: 'Pay' }));
      await upload(uploaded(extra));
      expect(screen.queryByRole('dialog', { name: 'Pay Table' })).not.toBeInTheDocument();
      expect(mocks.toastError).toHaveBeenCalledWith('The check changed. Review its updated items and balance before continuing.');
    });
  });

  it('keeps an open payment when the kitchen moves the order on', async () => {
    const canonical = { ...session, balance: { ...session.balance, order_status: 'pending' }, items: [{ ...session.items[0], updated_at: '1' }] };
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: canonical } });
    const base = { isOpen: true, table, tables: [table], localOrders: [order] as any, onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const view = render(<TableCheckManagerModal {...base} />);
    await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Pay' }));
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: { ...canonical,
      balance: { ...canonical.balance, order_status: 'ready' }, items: [{ ...canonical.items[0], updated_at: '2' }] } } });
    view.rerender(<TableCheckManagerModal {...base} localOrders={[{ ...order, status: 'ready' }] as any} />);
    await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(2));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 50)); });
    expect(screen.getByRole('dialog', { name: 'Pay Table' })).toBeInTheDocument();
    expect(mocks.toastError).not.toHaveBeenCalled();
  });

  it('invalidates a payment draft visibly when the same check has new contents', async () => {
    const canonical = { ...session, snapshot_revision: 21, order: { ...session.order, version: 7 } };
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: canonical } });
    const base = { isOpen: true, table, tables: [table], localOrders: [order] as any, onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const view = render(<TableCheckManagerModal {...base} />);
    await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Pay' }));
    mocks.get.mockResolvedValue({ success: true, data: { success: true,
      session: { ...canonical, snapshot_revision: 22, order: { ...canonical.order, version: 8 },
        balance: { order_total: 30, paid_total: 10, outstanding_balance: 20 } } } });
    view.rerender(<TableCheckManagerModal {...base} localOrders={[{ ...order, version: 8 }] as any} />);
    await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'Pay Table' })).not.toBeInTheDocument());
    expect(mocks.toastError).toHaveBeenCalledWith('The check changed. Review its updated items and balance before continuing.');
    expect(mocks.cancelWithApproval).not.toHaveBeenCalled();
  });

  it('does not apply an older response after a newer parent refresh has completed', async () => {
    // Keep this race isolated from local item decoration: both replies carry
    // their own complete canonical items.
    mocks.orders.mockResolvedValue([]);
    const canonical = { ...session, snapshot_revision: 21, order: { ...session.order, version: 7 } };
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: canonical } });
    const base = { isOpen: true, table, tables: [table], localOrders: [] as any, onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const view = render(<TableCheckManagerModal {...base} />);
    await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
    let finishOlderRead!: (value: unknown) => void;
    mocks.get.mockImplementationOnce(() => new Promise(resolve => { finishOlderRead = resolve; }));
    view.rerender(<TableCheckManagerModal {...base} localOrders={[] as any} />);
    await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(2));
    const latest = { ...canonical, snapshot_revision: 22,
      order: { ...canonical.order, version: 8, order_items: [{ ...line, name: 'Fresh Coffee' }] } };
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: latest } });
    view.rerender(<TableCheckManagerModal {...base} localOrders={[] as any} />);
    await waitFor(() => expect(screen.getByText('Fresh Coffee')).toBeInTheDocument());
    await act(async () => { finishOlderRead({ success: true, data: { success: true, session: canonical } }); });
    expect(screen.getByText('Fresh Coffee')).toBeInTheDocument();
    expect(screen.queryByText('Coffee')).not.toBeInTheDocument();
    expect(mocks.invoke.mock.calls.filter(([command]) => command === 'orders:apply-table-session-snapshot')).toHaveLength(2);
  });

  it('does not persist a pending reply after closing the check', async () => {
    let finishRead!: (value: unknown) => void;
    mocks.get.mockImplementationOnce(() => new Promise(resolve => { finishRead = resolve; }));
    const base = { isOpen: true, table, tables: [table], localOrders: [order] as any, onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const view = render(<TableCheckManagerModal {...base} />);
    await waitFor(() => expect(mocks.get).toHaveBeenCalledTimes(1));
    view.rerender(<TableCheckManagerModal {...base} isOpen={false} />);
    await act(async () => { finishRead({ success: true, data: { success: true, session } }); });
    expect(mocks.invoke.mock.calls.filter(([command]) => command === 'orders:apply-table-session-snapshot')).toHaveLength(0);
    expect(mocks.emit).not.toHaveBeenCalled();
  });

  it('does not persist or display a reply belonging to another check', async () => {
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: { ...session, id: 'another-check' } } });
    render(<TableCheckManagerModal isOpen tables={[table]} table={table} localOrders={[order] as any}
      onClose={onClose} onAddItems={vi.fn()} onRefreshOrders={refresh} onRefreshTables={refresh} />);
    await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());
    expect(screen.queryByText('Coffee')).not.toBeInTheDocument();
    expect(mocks.invoke.mock.calls.filter(([command]) => command === 'orders:apply-table-session-snapshot')).toHaveLength(0);
    expect(mocks.toastError).toHaveBeenCalled();
  });

  it.each([{ organization_id: 'another-org' }, { branch_id: 'another-branch' }])(
    'does not persist a reply with another tenant scope: %j', async foreignScope => {
      mocks.get.mockResolvedValue({ success: true, data: { success: true, session: { ...session, ...foreignScope } } });
      render(<TableCheckManagerModal isOpen tables={[table]} table={table} localOrders={[order] as any}
        onClose={onClose} onAddItems={vi.fn()} onRefreshOrders={refresh} onRefreshTables={refresh} />);
      await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());
      expect(screen.queryByText('Coffee')).not.toBeInTheDocument();
      expect(mocks.invoke.mock.calls.filter(([command]) => command === 'orders:apply-table-session-snapshot')).toHaveLength(0);
      expect(mocks.toastError).toHaveBeenCalled();
    },
  );

  it('retains the newer check as read-only when a subsequent response regresses its revision', async () => {
    const canonical = { ...session, snapshot_revision: 22, order: { ...session.order, version: 8 } };
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: canonical } });
    const base = { isOpen: true, table, tables: [table], localOrders: [order] as any, onClose,
      onAddItems: vi.fn(), onRefreshOrders: refresh, onRefreshTables: refresh };
    const view = render(<TableCheckManagerModal {...base} />);
    await waitFor(() => expect(screen.getByText('Coffee')).toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Pay' }));
    const sheet = screen.getAllByRole('dialog').at(-1)!;
    fireEvent.change(within(sheet).getAllByRole('textbox')[0], { target: { value: '12.34' } });
    mocks.get.mockResolvedValue({ success: true, data: { success: true,
      session: { ...canonical, snapshot_revision: 21, order: { ...canonical.order, version: 7 } } } });
    view.rerender(<TableCheckManagerModal {...base} localOrders={[{ ...order }] as any} />);
    await waitFor(() => expect(screen.getByText(/Saved check — amounts may be stale/)).toBeInTheDocument());
    expect(screen.getAllByRole('dialog')).toContain(sheet);
    expect((within(sheet).getAllByRole('textbox')[0] as HTMLInputElement).value).toBe('12,34');
    expect(within(sheet).getByRole('button', { name: 'Cash' })).toBeDisabled();
    expect(mocks.invoke.mock.calls.filter(([command]) => command === 'orders:apply-table-session-snapshot')).toHaveLength(1);
    expect(mocks.toastError).not.toHaveBeenCalled();
  });

  it('offers the return channel before the reason for a fully paid manual table', async () => {
    mocks.get.mockResolvedValue({ success: true, data: { success: true, session: { ...session,
      balance: { order_total: 30, paid_total: 30, outstanding_balance: 0 } } } });
    mocks.invoke.mockImplementation(async (command, args) => command === 'order_prepare_manual_cancel'
      ? { success: true, ...args, requiresReturn: true, requiresHandback: true, amountCents: 3000,
          currency: 'EUR', generation: 'paid-generation', requestId: 'paid-table-event' }
      : { success: true });
    render(<TableCheckManagerModal isOpen tables={[table]} table={table} localOrders={[order] as any}
      onClose={onClose} onAddItems={vi.fn()} onRefreshOrders={refresh} onRefreshTables={refresh} />);
    await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel the order' })); });
    const sheet = screen.getAllByRole('dialog').at(-1)!;
    expect(within(sheet).queryByRole('textbox')).toBeNull();
    fireEvent.click(within(sheet).getByRole('button', { name: 'Bank' }));
    fireEvent.change(within(sheet).getByRole('textbox'), { target: { value: 'Returned through bank' } });
    await act(async () => { fireEvent.click(within(sheet).getByRole('button', { name: 'Cancel the order' })); });
    expect(mocks.cancelWithApproval).toHaveBeenCalledWith(expect.objectContaining({
      clientEventId: 'paid-table-event', reason: 'Returned through bank',
      manualCancellation: { generation: 'paid-generation', returnChannel: 'bank' }, tableSessionId: sessionId,
    }));
  });

  it('keeps the order and the table when the approval is refused', async () => {
    mocks.cancelWithApproval.mockRejectedValue(new Error('Privileged action confirmation cancelled'));
    render(
      <TableCheckManagerModal
        isOpen
        tables={[table]}
        table={table}
        localOrders={[order] as any}
        onClose={onClose}
        onAddItems={vi.fn()}
        onRefreshOrders={refresh}
        onRefreshTables={refresh}
      />,
    );
    await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel the order' }));
    });
    const sheet = screen.getAllByRole('dialog').at(-1)!;
    fireEvent.change(within(sheet).getByRole('textbox'), { target: { value: 'No show' } });
    await act(async () => {
      fireEvent.click(within(sheet).getByRole('button', { name: 'Cancel the order' }));
    });

    expect(mocks.patch).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  it('refuses an order money was taken on and says what to do', async () => {
    mocks.cancelWithApproval.mockRejectedValue(
      'ORDER_HAS_PAYMENTS: money was taken on this order. Void or refund it from the order first, or collect the rest.',
    );
    const toast = (await import('react-hot-toast')).default as unknown as {
      error: ReturnType<typeof vi.fn>;
    };
    toast.error.mockClear();
    render(
      <TableCheckManagerModal
        isOpen
        tables={[table]}
        table={table}
        localOrders={[order] as any}
        onClose={onClose}
        onAddItems={vi.fn()}
        onRefreshOrders={refresh}
        onRefreshTables={refresh}
      />,
    );
    await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel the order' }));
    });
    const sheet = screen.getAllByRole('dialog').at(-1)!;
    fireEvent.change(within(sheet).getByRole('textbox'), { target: { value: 'The customer left' } });
    await act(async () => {
      fireEvent.click(within(sheet).getByRole('button', { name: 'Cancel the order' }));
    });

    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        'Money was taken on this order. Void or refund it from the order first, or collect the rest.',
      ),
    );
    expect(mocks.patch).not.toHaveBeenCalled();
    expect(onClose).not.toHaveBeenCalled();
  });

  // Review 06/10/2026: a refused attempt is never sent again, and the check
  // manager had no way to clear it, so the table and the Z stayed held.
  it('lets a manager clear a refused attempt from the check, then offers a fresh cancellation', async () => {
    let prepared = 0;
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command !== 'order_prepare_manual_cancel') return { success: true };
      prepared += 1;
      return prepared === 1
        ? { success: true, ...args, requiresReturn: false, requiresHandback: false, amountCents: 0, currency: 'EUR',
            generation: 'generation-1', requestId: 'refused-event', pending: true, refused: true, reason: 'No show' }
        : { success: true, ...args, requiresReturn: false, requiresHandback: false, amountCents: 0, currency: 'EUR',
            generation: 'generation-2', requestId: 'fresh-event' };
    });
    mocks.cancelWithApproval.mockReset().mockResolvedValue({ success: true, released: true });
    render(<TableCheckManagerModal isOpen tables={[table]} table={table} localOrders={[order] as any}
      onClose={onClose} onAddItems={vi.fn()} onRefreshOrders={refresh} onRefreshTables={refresh} />);
    await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Cancel the order' })); });

    const sheet = screen.getAllByRole('dialog').at(-1)!;
    expect(within(sheet).getByTestId('order-cancellation-saved-attempt')).toBeInTheDocument();
    await act(async () => {
      fireEvent.click(within(sheet).getByRole('button', { name: 'modals.orderCancellation.clearRefusedAttempt' }));
    });

    await waitFor(() => expect(mocks.cancelWithApproval).toHaveBeenCalledWith(expect.objectContaining({
      orderId: 'remote-order', tableSessionId: sessionId,
      releaseRefusedCancellation: { clientEventId: 'refused-event' },
    })));
    await waitFor(() => expect(prepared).toBe(2));
    await waitFor(() => expect(screen.queryByTestId('order-cancellation-saved-attempt')).toBeNull());
    expect(mocks.cancelWithApproval).toHaveBeenCalledTimes(1);
    expect(onClose).not.toHaveBeenCalled();
  });

  // Round 2 review (01/10/2026; founder rule: a refusal comes before any
  // reason or PIN). An order labelled paid with no payment record here is
  // refused when "Cancel the order" is pressed: no reason is asked.
  it('refuses a paid label with no payment record before it asks the reason', async () => {
    mocks.invoke.mockImplementation(async (command) => { if (command === 'order_prepare_manual_cancel') throw new Error('ORDER_PAYMENT_NOT_RECORDED'); return { success: true }; });
    const toast = (await import('react-hot-toast')).default as unknown as {
      error: ReturnType<typeof vi.fn>;
    };
    toast.error.mockClear();
    render(
      <TableCheckManagerModal
        isOpen
        tables={[table]}
        table={table}
        localOrders={[order] as any}
        onClose={onClose}
        onAddItems={vi.fn()}
        onRefreshOrders={refresh}
        onRefreshTables={refresh}
      />,
    );
    await waitFor(() => expect(screen.queryByText('Loading table check...')).not.toBeInTheDocument());
    const dialogsBefore = screen.getAllByRole('dialog').length;

    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Cancel the order' }));
    });

    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        'This order is marked paid, but its payment is not recorded on this till. Restore it from the server with Sync Now, or record the payment from the Z Report, then cancel.',
      ),
    );
    expect(mocks.invoke).toHaveBeenCalledWith('order_prepare_manual_cancel', { orderId: 'remote-order', tableSessionId: sessionId });
    expect(screen.getAllByRole('dialog')).toHaveLength(dialogsBefore);
    expect(screen.queryByRole('textbox')).toBeNull();
    expect(mocks.cancelWithApproval).not.toHaveBeenCalled();
  });
});
