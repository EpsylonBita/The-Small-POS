import React from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { TableHistoryPanel } from '../TableHistoryPanel';
import { posApiGet } from '../../../utils/api-helpers';
vi.mock('../../../utils/api-helpers',()=>({posApiGet:vi.fn()}));
vi.mock('../../../contexts/i18n-context',()=>({useI18n:()=>({t:(key:string)=>key, language:'el'})}));
afterEach(()=>{cleanup();vi.clearAllMocks();});
describe('canonical table history',()=>{
  it('shows closed orders with original currency without an active table binding',async()=>{
    vi.mocked(posApiGet).mockResolvedValue({success:true,data:{orders:[{id:'order',order_number:'0029',created_at:'2026-10-09',status:'completed',payment_status:'paid',total_amount:38,currency:'CHF'}],has_more:false}});
    render(<TableHistoryPanel tableId="p04" />);
    expect(await screen.findByText('38,00 CHF')).toBeTruthy();
    expect(posApiGet).toHaveBeenCalledWith('/api/pos/tables/p04/history?limit=50&offset=0');
  });
  it('uses a compact display code and retains the currency and payment state on each row',async()=>{
    const legacy = 'ORD-20261012-24f36293c05e558191ec25136902c3f7';
    vi.mocked(posApiGet).mockResolvedValue({success:true,data:{orders:[
      {id:'legacy',order_number:legacy,created_at:'2026-10-12',status:'completed',payment_status:'paid',total_amount:10.5,currency:'CHF'},
      {id:'regular',order_number:'ORD-20261012-0029',created_at:'2026-10-12',status:'cancelled',payment_status:'pending',total_amount:5,currency:null},
    ],has_more:false}});
    render(<TableHistoryPanel tableId="p04" />);
    expect(await screen.findByText('ORD #0029')).toBeTruthy();
    expect(screen.getByText(/^ORD #[0-9A-Z]{11}$/)).toBeTruthy();
    expect(screen.queryByText(legacy)).toBeNull();
    expect(screen.getByText('10,50 CHF').closest('li')).toHaveTextContent('payment.receipt.paid');
    expect(screen.getByText('5,00').closest('li')).toHaveTextContent('payment.status.pending');
  });
  it('distinguishes failure from empty history and recovers with retry',async()=>{
    vi.mocked(posApiGet).mockResolvedValueOnce({success:false}).mockResolvedValue({success:true,data:{orders:[],has_more:false}});
    render(<TableHistoryPanel tableId="p04" />);
    expect(await screen.findByRole('alert')).toBeTruthy();
    expect(screen.queryByText('tables.noHistory')).toBeNull();
    fireEvent.click(screen.getByRole('button',{name:'common.retry'}));
    await waitFor(()=>expect(screen.getByText('tables.noHistory')).toBeTruthy());
  });
});
