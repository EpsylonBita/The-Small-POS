import React, { useId, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import {
  activityCeiling, activityGeometry, buildZOrderActivity, type ZOrderActivity,
} from '../../../../../../shared/pos/z-order-activity';
import { formatTime } from '../../../utils/format';
import type { ZReportData, ZReportDayOrder } from '../../../types/reports';
import './order-activity.css';

type Props = {
  report: ZReportData;
  orders: ZReportDayOrder[];
  openedAt: number;
};

export function ZOrderActivityChart({ report, orders, openedAt }: Props) {
  const { t } = useTranslation();
  const activity = useMemo(() => buildZOrderActivity({
    openedAt,
    dayStart: report.businessDayStartAt,
    periodStart: report.period?.start ?? report.periodStart,
    periodEnd: report.period?.end ?? report.periodEnd,
    shiftStarts: [
      ...(report.staffReports ?? []).map(staff => staff.checkIn),
      ...(report.drawers ?? []).map(drawer => drawer.openedAt),
    ],
    orders,
    totalOrders: report.sales?.totalOrders,
    truncated: Array.isArray(report.dayOrders)
      ? report.dayOrdersTruncated
      : report.staffReports?.some(staff => staff.ordersTruncated),
  }), [openedAt, orders, report]);

  if (!activity && !report.sales?.totalOrders) return null;
  const title = t('modals.zReport.activity.title');
  return (
    <section data-z-order-activity className="z-activity" aria-label={title}>
      {activity && !activity.partial ? (
        <ActivityPlot key={activity.start} data={activity} />
      ) : (
        <div className="z-activity-head">
          <h4 className="z-review-label">{title}</h4>
          <span>{activity?.total
            ? t('modals.zReport.activity.partial', { shown: activity.total })
            : t('modals.zReport.activity.unavailable')}</span>
        </div>
      )}
    </section>
  );
}

function clock(ms: number) {
  return formatTime(ms, { hour: '2-digit', minute: '2-digit', hour12: false });
}

function ActivityPlot({ data }: { data: ZOrderActivity }) {
  const { t } = useTranslation();
  const fillId = useId();
  const [cursor, setCursor] = useState<number | null>(null);
  const { buckets, peakIndex, intervalMinutes, start, end } = data;
  const values = buckets.map(bucket => bucket.count);
  const max = activityCeiling(Math.max(...values));
  const ticks = Array.from({ length: max > 3 ? 3 : max + 1 }, (_, i) => i * (max > 3 ? max / 2 : 1));
  const { path, x, bucketAt, position } = activityGeometry(data, 1000, 100, max);
  const index = Math.min(cursor ?? Math.max(0, peakIndex), buckets.length - 1);
  const current = buckets[index];
  const short = current.end - current.start < 60_000;
  const readTime = (ms: number) => short ? formatTime(ms, { hour12: false }) : clock(ms);
  const range = `${readTime(current.start)}–${readTime(current.end)}`;
  const orders = t('modals.zReport.activity.orders');
  const title = t('modals.zReport.activity.title');
  const crossesDay = new Date(start).toDateString() !== new Date(end).toDateString();
  const label = (ms: number) => {
    const d = new Date(ms);
    return crossesDay ? `${d.getDate()}/${d.getMonth() + 1} · ${clock(ms)}` : clock(ms);
  };
  const selectAt = (e: React.PointerEvent<HTMLDivElement>) => {
    const { left, width } = e.currentTarget.getBoundingClientRect();
    if (width > 0) setCursor(bucketAt((e.clientX - left) * 1000 / width));
  };
  const onKey = (e: React.KeyboardEvent) => {
    const last = buckets.length - 1;
    switch (e.key) {
      case 'ArrowRight': case 'ArrowUp': setCursor(Math.min(last, index + 1)); break;
      case 'ArrowLeft': case 'ArrowDown': setCursor(Math.max(0, index - 1)); break;
      case 'Home': setCursor(0); break;
      case 'End': setCursor(last); break;
      default: return;
    }
    e.preventDefault();
    e.stopPropagation();
  };

  return (
    <>
      <div className="z-activity-head">
        <div>
          <h4 className="z-review-label">{title}</h4>
          <span>{intervalMinutes === 1
            ? t('modals.zReport.activity.minute')
            : t('modals.zReport.activity.interval', { minutes: intervalMinutes })}</span>
          {data.beforeStart > 0 && (
            <span>{t('modals.zReport.activity.beforeStart', { earlier: data.beforeStart })}</span>
          )}
        </div>
        {data.total > 0 ? (
          <div className="z-activity-reading">
            <span>{cursor === null ? t('modals.zReport.activity.peak') : orders}</span>
            <strong>{range}</strong>
            <b>{current.count}</b>
          </div>
        ) : <span>{t('modals.zReport.activity.empty')}</span>}
      </div>
      <div className="z-activity-plot"
        role="slider" tabIndex={0} aria-label={title}
        aria-valuemin={1} aria-valuemax={buckets.length} aria-valuenow={index + 1}
        aria-valuetext={`${range} · ${orders} ${current.count}`}
        onPointerDown={selectAt}
        onPointerMove={selectAt}
        onPointerLeave={e => { if (e.pointerType === 'mouse') setCursor(null); }}
        onPointerCancel={() => setCursor(null)}
        onBlur={() => setCursor(null)} onKeyDown={onKey}
      >
        {ticks.map(tick => (
          <span key={tick} className="z-activity-guide" style={{ bottom: `${100 * tick / max}%` }}>
            <span>{tick}</span>
          </span>
        ))}
        <svg viewBox="0 0 1000 100" preserveAspectRatio="none" aria-hidden="true">
          <defs>
            <linearGradient id={fillId} x1="0" x2="0" y1="0" y2="1" gradientUnits="objectBoundingBox">
              <stop stopColor="currentColor" stopOpacity=".34" />
              <stop offset=".58" stopColor="currentColor" stopOpacity=".14" />
              <stop offset="1" stopColor="currentColor" stopOpacity=".02" />
            </linearGradient>
          </defs>
          <path d={`${path} V100 H0 Z`} fill={`url(#${fillId})`} />
          <path d={path} fill="none" stroke="currentColor" strokeWidth="2.6"
            strokeLinecap="round" vectorEffect="non-scaling-stroke" />
        </svg>
        {values.map((value, i) => (value > 0 || cursor === i) && (
          <span key={i} className="z-activity-mark" data-current={i === index}
            style={{ left: `${x(i) / 10}%`, height: `${100 * value / max}%` }} />
        ))}
        <div className="z-activity-times">
          <span>{label(start)}</span>
          {buckets.map((bucket, i) => i > 0 && i % Math.ceil(buckets.length / 5) === 0
            && position(bucket.start) <= 840 && (
            <span key={i} style={{ left: `${position(bucket.start) / 10}%` }}>{clock(bucket.start)}</span>
          ))}
          <span>{label(end)}</span>
        </div>
      </div>
    </>
  );
}
