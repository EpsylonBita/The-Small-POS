import { readFileSync } from 'node:fs';
import ts from 'typescript';
import { expect, it, vi } from 'vitest';

const source = readFileSync('src/renderer/components/OrderDashboard.tsx', 'utf8');
function block(start: string, end: string) {
  const code = source.slice(source.indexOf(start), source.indexOf(end, source.indexOf(start)));
  return ts.transpile(code, { target: ts.ScriptTarget.ES2022 });
}

it('limits a table append to the edited order’s own session', () => {
  const scope = new Function('orders', 'currentEditOrderId', 'selectedTable',
    block('const tableEditScope =', 'const handleEditMenuPreflight') + 'return tableEditScope({ orderId: "edit" });');
  const table = { id: 'table', tableSessionId: 'session' };
  for (const id of [undefined, 'another', 'session']) {
    expect(scope([{ id: 'edit', table_session_id: id }], 'edit', table)).toEqual(
      id === 'session' ? { tableId: 'table', tableSessionId: 'session' } : null);
  }
});

it.each(['resetEditOrderState', 'handleMenuModalClose'])('%s clears the selected table', name => {
  const start = 'const ' + name + ' =';
  const code = block(start, name === 'resetEditOrderState' ? 'const normalizeEditOrderItems' : '\n    };');
  const setSelectedTable = vi.fn();
  const setters = Object.fromEntries([...code.matchAll(/\b(set\w+|dismissCheckoutRequestId)\(/g)].map(m => [m[1], vi.fn()]));
  new Function('scope', 'with(scope){' + code + ';' + name + '();}')({ ...setters, setSelectedTable, useCallback: (fn: unknown) => fn });
  expect(setSelectedTable).toHaveBeenCalledWith(null);
});
