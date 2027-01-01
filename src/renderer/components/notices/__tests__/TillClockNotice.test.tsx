import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import React from 'react';
import { act, cleanup, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import el from '../../../../locales/el.json';
import { TillClockNotice } from '../TillClockNotice';

const LAST_Z = '2026-12-29T21:00:00.000Z';
const at = (iso: string) => new Date(iso).getTime();
const lib = vi.hoisted(() => {
  const handlers = new Map<string, Set<(payload: unknown) => void>>();
  return { getLocal: vi.fn(), handlers };
});
vi.mock('../../../../lib', () => ({
  getBridge: () => ({ settings: { getLocal: lib.getLocal } }),
  onEvent: (name: string, handler: (payload: unknown) => void) => {
    lib.handlers.set(name, (lib.handlers.get(name) ?? new Set()).add(handler));
  },
  offEvent: (name: string, handler: (payload: unknown) => void) => { lib.handlers.get(name)?.delete(handler); },
}));
vi.mock('react-i18next', async importOriginal => ({
  ...(await importOriginal<typeof import('react-i18next')>()),
  useTranslation: () => ({ t: (key: string, args?: { time: string }) =>
    (key === 'tillClock.title' ? el.tillClock.title : el.tillClock.body).replace('{{time}}', args?.time ?? '') }),
}));

const settle = () => act(async () => { await vi.advanceTimersByTimeAsync(0); });
const tick = () => act(async () => { await vi.advanceTimersByTimeAsync(15_000); });
const emit = (payload: unknown) => act(async () => {
  lib.handlers.get('sync:complete')?.forEach(handler => handler(payload));
  await vi.advanceTimersByTimeAsync(0);
});

describe('TillClockNotice', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    lib.getLocal.mockReset().mockResolvedValue(LAST_Z);
    lib.handlers.clear();
  });
  afterEach(() => { cleanup(); vi.useRealTimers(); });

  it('asks this computer once and says nothing on an ordinary day', async () => {
    vi.setSystemTime(at('2026-12-30T08:00:00Z'));
    render(<TillClockNotice />);
    await settle();
    await tick();
    expect(screen.queryByRole('alert')).toBeNull();
    expect(lib.getLocal.mock.calls).toEqual([['system.last_z_report_timestamp']]);
  });

  it('appears when the clock is set back while the till works, and leaves when it is corrected', async () => {
    vi.setSystemTime(at('2026-12-29T21:05:00Z'));
    render(<TillClockNotice />);
    await settle();
    expect(screen.queryByRole('alert')).toBeNull();

    vi.setSystemTime(at('2026-12-29T19:10:00Z'));
    await tick();
    const notice = screen.getByRole('alert');
    expect(notice.textContent).toContain(el.tillClock.title);
    expect(notice.textContent).toContain('μπορεί να λείπει από το επόμενο Ζ');
    expect(notice.textContent).not.toContain('{{');
    // It refuses nothing and asks for nothing.
    expect(notice.querySelector('button, input')).toBeNull();

    vi.setSystemTime(at('2026-12-29T21:10:00Z'));
    await tick();
    expect(screen.queryByRole('alert')).toBeNull();
    expect(lib.getLocal).toHaveBeenCalledTimes(1);
  });

  it('shows at sign-in when the clock is already behind', async () => {
    vi.setSystemTime(at('2020-01-01T00:00:00Z'));
    render(<TillClockNotice />);
    await settle();
    expect(screen.getByRole('alert')).toBeInTheDocument();
  });

  it('compares with the new report after a Z, and only a Z makes it read again', async () => {
    vi.setSystemTime(at('2026-12-30T21:00:00Z'));
    render(<TillClockNotice />);
    await settle();
    await emit({ entity: 'orders' });
    await emit(undefined);
    expect(lib.getLocal).toHaveBeenCalledTimes(1);

    lib.getLocal.mockResolvedValue('2026-12-30T21:00:00.000Z');
    await emit({ entity: 'z_report' });
    expect(lib.getLocal).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole('alert')).toBeNull();
    vi.setSystemTime(at('2026-12-30T20:00:00Z'));
    await tick();
    expect(screen.getByRole('alert')).toBeInTheDocument();
  });

  it('stays silent, without a tick, when there is no Z or it cannot be read', async () => {
    vi.setSystemTime(at('2026-12-29T19:10:00Z'));
    lib.getLocal.mockResolvedValueOnce(null);
    const first = render(<TillClockNotice />);
    await settle();
    expect(screen.queryByRole('alert')).toBeNull();
    expect(vi.getTimerCount()).toBe(0);
    first.unmount();

    lib.getLocal.mockRejectedValueOnce(new Error('locked'));
    const second = render(<TillClockNotice />);
    await settle();
    expect(screen.queryByRole('alert')).toBeNull();
    second.unmount();
    expect(lib.handlers.get('sync:complete')?.size).toBe(0);
  });
});

// The sale path must not know about the warning: it informs, it never refuses.
it('is shown by the shell and the Z window only', () => {
  const source = (path: string) => readFileSync(resolve(__dirname, '../../..', path), 'utf8');
  expect(source('App.tsx')).toMatch(/<SupportBanner \/>\s*<TillClockNotice \/>/);
  expect(source('components/modals/ZReportModal.tsx')).toContain('<TillClockNotice className=');
});
