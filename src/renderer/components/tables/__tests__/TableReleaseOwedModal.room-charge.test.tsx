import React from 'react';
import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ isOpen, children, title }: { isOpen: boolean; children: React.ReactNode; title?: React.ReactNode }) =>
    isOpen ? <div role="dialog"><h2>{title}</h2>{children}</div> : null,
}));
vi.mock('../../../contexts/i18n-context', () => ({
  useI18n: () => ({ t: (key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? key, language: 'el' }),
}));

import { TableReleaseOwedModal } from '../TableReleaseOwedModal';
import { ROOM_CHARGE_UNCONFIRMED } from '../../../utils/orderCancelGuard';

/**
 * Hotel simulation #48 added a third cancel refusal (a room charge with no known outcome); the release window
 * typed only the first two, so the till did not type-check (salon follow-up, 29/11/2026) and the window had no
 * words for it. It refuses the cancel and says why, in the till's language, instead of offering «Cancel».
 */
describe('TableReleaseOwedModal with a room charge of unknown outcome', () => {
  afterEach(cleanup);

  it('offers no cancel and says why', () => {
    render(
      <TableReleaseOwedModal isOpen tableLabel="5" outstandingAmount={12} canCancel cancelRefusal={ROOM_CHARGE_UNCONFIRMED}
        busy={false} onCollect={vi.fn()} onKeepOpenTab={vi.fn()} onCancelOrder={vi.fn()} onClose={vi.fn()} />,
    );
    expect(screen.queryByRole('button', { name: /Cancel the order/ })).toBeNull();
    expect(screen.getByTestId('table-release-cancel-refused').textContent).toBe('modals.payment.refusals.roomChargeUnconfirmed');
  });
});
