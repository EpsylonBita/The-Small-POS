import { act, renderHook } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { useAutoUpdater } from '../useAutoUpdater';

const testBridge = vi.hoisted(() => ({
  browser: false,
  updates: { check: vi.fn(), getState: vi.fn() },
  system: { getInfo: vi.fn() },
}));
vi.mock('../../../lib', () => ({
  getBridge: () => testBridge,
  isBrowser: () => testBridge.browser,
  onEvent: vi.fn(),
  offEvent: vi.fn(),
}));
vi.mock('../../components/updates/UpdateToast', () => ({ showUpdateToast: vi.fn() }));

beforeEach(() => {
  vi.useFakeTimers();
  testBridge.browser = false;
  testBridge.updates.check.mockReset().mockResolvedValue(undefined);
  testBridge.updates.getState.mockResolvedValue({});
  testBridge.system.getInfo.mockResolvedValue({ version: '1' });
});
afterEach(() => { vi.useRealTimers(); });

const advance = async (ms: number) => {
  await act(async () => { await vi.advanceTimersByTimeAsync(ms); });
};

const mountHydrated = async () => {
  const view = renderHook(useAutoUpdater);
  await advance(0);
  expect(view.result.current.hydrated).toBe(true);
  return view;
};

it('runs a single startup check after hydration and cancels the periodic check on unmount', async () => {
  const view = await mountHydrated();
  await advance(4999);
  expect(testBridge.updates.check).not.toHaveBeenCalled();
  await advance(1);
  expect(testBridge.updates.check).toHaveBeenCalledTimes(1);
  await advance(4 * 60 * 60 * 1000);
  expect(testBridge.updates.check).toHaveBeenCalledTimes(2);
  view.unmount();
  await advance(4 * 60 * 60 * 1000);
  expect(testBridge.updates.check).toHaveBeenCalledTimes(2);
});

it('skips native checks in a browser preview', async () => {
  testBridge.browser = true;
  const view = await mountHydrated();
  await advance(4 * 60 * 60 * 1000 + 5000);
  expect(testBridge.updates.check).not.toHaveBeenCalled();
  view.unmount();
});

it('keeps a downloaded update intact', async () => {
  testBridge.updates.getState.mockResolvedValueOnce({ ready: true, downloadedVersion: '2' });
  const view = await mountHydrated();
  await advance(4 * 60 * 60 * 1000 + 5000);
  expect(testBridge.updates.check).not.toHaveBeenCalled();
  expect(view.result.current.ready).toBe(true);
  view.unmount();
});

it('handles a rejected bridge check and permits a later retry', async () => {
  testBridge.updates.check.mockRejectedValueOnce(new Error('offline'));
  const view = await mountHydrated();
  await advance(5000);
  expect(view.result.current.error).toBe('offline');
  act(() => { view.result.current.checkForUpdates(); });
  expect(testBridge.updates.check).toHaveBeenCalledTimes(2);
  view.unmount();
});
