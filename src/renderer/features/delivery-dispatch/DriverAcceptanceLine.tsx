import { Trans, useTranslation } from 'react-i18next';
import { driverReturnTime } from '../../types/driverReturn';
import { acceptanceElapsed, acceptanceForOrder, type AcceptanceOrder } from './driver-acceptance';
import { useDriverAcceptance } from './driver-acceptance-store';

export const ACCEPTANCE_WARNING = 'text-amber-800 dark:text-amber-300';
const success = 'text-green-800 dark:text-green-300';

export function DriverAcceptanceLine({ order }: { order: AcceptanceOrder }) {
  const { t } = useTranslation();
  const row = useDriverAcceptance(({ states }) => acceptanceForOrder(states, order));
  const name = order.driver_name || order.driverName;
  if (!row || !name) return null;

  const elapsed = acceptanceElapsed(row.elapsedSeconds);
  const accepted = row.assignment.accepted_at !== null;
  return (
    <div className="flex flex-wrap gap-x-2 text-xs text-gray-600 dark:text-gray-300">
      <span className="font-medium text-gray-800 dark:text-gray-100">{name}</span>
      {row.state === 'waiting'
        ? <span>{t('driverAcceptance.cardWaiting', { elapsed })}</span>
        : <span>
          <Trans t={t} i18nKey={accepted ? 'driverAcceptance.cardAccepted' : 'driverAcceptance.cardOverdue'}
            values={{ elapsed, time: accepted ? driverReturnTime(row.assignment.accepted_at!) : '' }}
            components={{ state: <span className={accepted ? success : ACCEPTANCE_WARNING} /> }} />
        </span>}
    </div>
  );
}
