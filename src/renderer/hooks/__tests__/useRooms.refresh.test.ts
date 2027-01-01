import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { useRooms } from '../useRooms';

const fetchRooms = vi.hoisted(() => vi.fn(async (): Promise<any[]> => []));
vi.mock('../../services/RoomsService', () => ({ getRoomEffectiveStatus: (room: any) => room.status, roomsService: {
  updateStatus: async (id: string, status: string) => ({ id, status }),
  setContext: vi.fn(), fetchRooms, calculateStats: vi.fn(), getUniqueFloors: vi.fn(),
  subscribeToUpdates: vi.fn(), unsubscribeFromUpdates: vi.fn(),
} }));
afterEach(cleanup);

it('refreshes rooms on return and reconnect, and stops on unmount', async () => {
  const { unmount } = renderHook(() => useRooms({ branchId: 'b', organizationId: 'o' }));
  await waitFor(() => expect(fetchRooms).toHaveBeenCalledTimes(1));
  await act(async () => { window.dispatchEvent(new Event('online')); });
  expect(fetchRooms).toHaveBeenCalledTimes(2);
  await act(async () => { document.dispatchEvent(new Event('visibilitychange')); });
  expect(fetchRooms).toHaveBeenCalledTimes(3);
  unmount();
  window.dispatchEvent(new Event('online'));
  expect(fetchRooms).toHaveBeenCalledTimes(3);
});

it.each(['new read', 'status change'])('rejects a stale room list after a %s', async action => {
  const props = { branchId: 'b', organizationId: 'o' };
  const room = { id: 'r', status: 'available', roomNumber: '1' };
  fetchRooms.mockResolvedValueOnce([room]);
  const { result } = renderHook(() => useRooms(props));
  await waitFor(() => expect(result.current.rooms).toHaveLength(1));
  let resolve!: (rows: any[]) => void;
  fetchRooms.mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  act(() => { void result.current.refetch(); });
  await act(async () => {
    if (action === 'new read') {
      fetchRooms.mockResolvedValueOnce([{ ...room, status: 'occupied' }]);
      await result.current.refetch();
    } else await result.current.updateStatus('r', 'occupied');
    resolve([room]);
  });
  expect(result.current.allRooms[0]).toMatchObject({ status: 'occupied', roomNumber: '1' });
  expect(result.current.isLoading).toBe(false);
});
