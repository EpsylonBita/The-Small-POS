import React from 'react';
import { Clock } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { useClockBehindLastZ } from '../../hooks/useClockBehindLastZ';
import { formatDateTime } from '../../utils/format';

/**
 * Founder 29/12/2026: the till says when its clock is behind the last Z, because what is sold then is missing from the
 * next one. It takes its own place in the page, covers no control and refuses nothing.
 */
export function TillClockNotice({ className = '' }: { className?: string }) {
  const { t } = useTranslation();
  const lastZ = useClockBehindLastZ();
  if (lastZ === null) return null;
  return (
    <aside role="alert" data-testid="till-clock-notice"
      className={`flex shrink-0 items-start gap-3 bg-yellow-400 px-4 py-3 text-sm leading-5 text-slate-950 ${className}`}>
      <Clock className="mt-0.5 h-5 w-5 shrink-0" aria-hidden="true" />
      <div className="min-w-0">
        <p className="font-bold">{t('tillClock.title')}</p>
        <p className="font-medium">
          {t('tillClock.body', { time: formatDateTime(lastZ, { dateStyle: 'short', timeStyle: 'short' }) })}
        </p>
      </div>
    </aside>
  );
}
