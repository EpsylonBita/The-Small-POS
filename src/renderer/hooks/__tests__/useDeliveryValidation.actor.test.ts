import { cleanup, renderHook } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

const fixture = vi.hoisted(() => ({
  staffId: '9c8b5321-71a2-4c41-b2a7-099781e253df',
  signedIn: false,
  operatorId: 'another-operator',
  marked: false,
  validator: vi.fn(),
}));

vi.mock('../../contexts/shift-context', () => ({
  useShift: () => ({
    staff: fixture.signedIn ? { staffId: fixture.operatorId, signedInAt: '2026-01-02T10:00:01.000Z' } : null,
    activeShift: {
      staff_id: fixture.staffId, branch_id: 'branch', terminal_id: 'till',
      check_in_time: '2026-01-02T10:00:00.000Z',
      notes: fixture.marked ? '[OPENED_BY_SUPPORT]' : null,
    },
  }),
}));
vi.mock('../../../services/DeliveryZoneValidator', () => ({
  DeliveryZoneValidator: class {
    constructor(config: unknown) { fixture.validator(config); }
  },
}));

import { useDeliveryValidation } from '../useDeliveryValidation';

afterEach(() => { cleanup(); fixture.validator.mockClear(); });

it.each([
  ['marked shift leaves the delivery override actor unnamed', true, false],
  ['marked shift identifies the delivery override actor after Staff PIN', true, true],
  ['unmarked shift supplies the original delivery override actor despite another operator', false, true],
] as const)('%s', (_case, marked, signedIn) => {
  fixture.marked = marked;
  fixture.signedIn = signedIn;
  fixture.operatorId = marked ? fixture.staffId : '30000000-0000-4000-8000-000000000002';
  renderHook(() => useDeliveryValidation());
  expect(fixture.validator).toHaveBeenLastCalledWith(expect.objectContaining({
    branchId: 'branch', terminalId: 'till', staffId: marked && !signedIn ? undefined : fixture.staffId,
  }));
});
