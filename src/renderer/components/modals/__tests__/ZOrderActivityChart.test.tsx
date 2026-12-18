import React from 'react';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { activityGeometry, buildZOrderActivity } from '../../../../../../shared/pos/z-order-activity';
import type { ZReportData, ZReportDayOrder } from '../../../types/reports';
import { ZOrderActivityChart } from '../z-report/ZOrderActivityChart';

vi.mock('react-i18next', () => ({ useTranslation: () => ({ t: (key: string) => key }) }));
vi.mock('../../../utils/format', () => ({
  formatTime: (ms: number) => new Date(ms).toISOString().slice(11, 16),
}));

const start = Date.parse('2026-12-17T23:30:00Z');
const at = (minutes: number) => new Date(start + minutes * 60_000).toISOString();
const source = {
  openedAt: Date.parse(at(60)),
  periodStart: '1970-01-01T00:00:00Z',
  dayStart: at(0),
  orders: [0, 4, 5, 60, 61].map((time, id) => ({ id, createdAt: at(time) })),
  totalOrders: 5,
};

afterEach(cleanup);

describe('Z order activity', () => {
  it('spans midnight, preserves quiet periods and counts the cutoff once', () => {
    const day = buildZOrderActivity(source)!;
    expect(day.start).toBe(start);
    expect(day.intervalMinutes).toBe(5);
    expect(day.buckets.map(b => b.count)).toEqual([2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    expect(day.peakIndex).toBe(0);
    expect(day.total).toBe(4);
    expect(day.partial).toBe(false);
  });

  it('uses the earliest actual shift for legacy reports and respects a stored close', () => {
    const day = buildZOrderActivity({ ...source, dayStart: null, periodEnd: at(12),
      shiftStarts: [at(2), at(0)], orders: [...source.orders, source.orders[0]] })!;
    expect(day.start).toBe(start);
    expect(day.end).toBe(Date.parse(at(12)));
    expect(day.total).toBe(3);
    expect(day.partial).toBe(false);
  });

  it('distinguishes a carried order from a missing timestamp', () => {
    const orders = [...source.orders, { id: 8, createdAt: at(-200) }];
    const day = buildZOrderActivity({ ...source, orders, totalOrders: 6, periodStart: at(-120) })!;
    expect(day).toMatchObject({ total: 4, beforeStart: 1, partial: false, start });
  });

  it('distinguishes repeated local hours at the end of daylight saving time', () => {
    const day = buildZOrderActivity({
      dayStart: '2026-10-25T02:00:00+02:00',
      openedAt: Date.parse('2026-10-25T03:00:00+01:00'),
      orders: ['+02:00', '+01:00'].map(offset => ({ createdAt: '2026-10-25T02:15:00' + offset })),
    })!;
    expect(day.buckets.filter(b => b.count === 1)).toHaveLength(2);
  });

  it('keeps an empty day distinct from a missing window or incomplete detail', () => {
    expect(buildZOrderActivity({ ...source, dayStart: undefined, orders: [] })).toBeNull();
    const empty = buildZOrderActivity({ ...source, totalOrders: 0, orders: [] })!;
    expect(empty.peakIndex).toBe(-1);
    expect(empty.partial).toBe(false);
    expect(buildZOrderActivity({ ...source, orders: [{ createdAt: 'invalid' }] })?.partial).toBe(true);
    expect(buildZOrderActivity({ ...source, truncated: true })?.partial).toBe(true);
    expect(activityGeometry(empty, 200, 80, 1).path).not.toMatch(/NaN|Infinity/);
  });

  it('renders a short final interval at its elapsed width and maps touches to the same scale', () => {
    const activity = buildZOrderActivity({ ...source, openedAt: Date.parse(at(61)) })!;
    const { x, bucketAt, position } = activityGeometry(activity, 610, 100, 2);
    expect(position(Date.parse(at(60)))).toBeCloseTo(600);
    expect(x(12)).toBeCloseTo(605);
    expect(bucketAt(599)).toBe(11);
    expect(bucketAt(610)).toBe(12);
  });

  it('allows keyboard inspection and never claims a peak from the first 1000 orders', () => {
    const props = {
      report: { businessDayStartAt: source.dayStart, dayOrders: [], sales: { totalOrders: 5 } } as ZReportData,
      openedAt: source.openedAt,
      orders: source.orders.map(order => ({ ...order, id: String(order.id) })) as ZReportDayOrder[],
    };
    const { rerender } = render(<ZOrderActivityChart {...props} />);
    const plot = screen.getByRole('slider');
    expect(plot.getAttribute('aria-valuetext')).toContain('23:30–23:35');
    fireEvent.keyDown(plot, { key: 'End' });
    expect(plot.getAttribute('aria-valuetext')).toContain('00:25–00:30');
    fireEvent.keyDown(plot, { key: 'ArrowLeft' });
    expect(plot.getAttribute('aria-valuetext')).toContain('00:20–00:25');
    rerender(<ZOrderActivityChart {...props} report={{ ...props.report, dayOrdersTruncated: true }} />);
    expect(screen.queryByRole('slider')).toBeNull();
    expect(screen.getByText('modals.zReport.activity.partial')).toBeTruthy();
  });
});
