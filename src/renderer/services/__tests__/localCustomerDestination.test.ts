import { expect, it, vi } from 'vitest';
import { resolveLocalEditDestination } from '../address-workflow';

const mocks = vi.hoisted(() => ({ searchLocal: vi.fn(), validateLocal: vi.fn() }));
vi.mock('../../../lib', () => ({ getBridge: () => ({
  address: { searchLocal: mocks.searchLocal }, deliveryZones: { validateLocal: mocks.validateLocal },
}) }));

it('uses only a verified point for the exact street, city and new postcode', async () => {
  const old = { name: 'North 1', city: 'North', postal_code: '100', verified: true, location: { lat: 40, lng: 22 } };
  const destination = { address: 'North 1', city: 'North', postal_code: '101' };
  mocks.searchLocal.mockResolvedValueOnce({ places: [old] });
  expect(await resolveLocalEditDestination(destination, 'branch', true)).toBeNull();
  expect(mocks.validateLocal).not.toHaveBeenCalled();
  const fresh = { ...old, postal_code: '101', location: { lat: 41, lng: 23 } };
  mocks.searchLocal.mockResolvedValueOnce({ places: [old, fresh] });
  mocks.validateLocal.mockResolvedValueOnce({ validation_status: 'in_zone' });
  expect(await resolveLocalEditDestination(destination, 'branch', true)).toMatchObject({
    coordinates: fresh.location, validation_status: 'in_zone',
  });
  expect(mocks.validateLocal).toHaveBeenCalledWith(expect.objectContaining({ coordinates: fresh.location, branchId: 'branch' }));
});
