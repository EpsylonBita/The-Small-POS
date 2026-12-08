import { useTranslation } from 'react-i18next';
import { ConfirmDialog } from '../../components/ui/ConfirmDialog';
import type { AskedDuty } from './driver-duty';

const TEXT = {
  off_duty: { title: 'driverDuty.askOffDuty', hint: 'driverDuty.askOffDutyHint' },
  on_break: { title: 'driverDuty.askOnBreak', hint: 'driverDuty.askOnBreakHint' },
  no_contact: { title: 'driverDuty.askNoContact', hint: 'driverDuty.askNoContactHint' },
} as const;

/** Asks before an order goes to a driver who is off duty, on a break or out of contact (founder, 07/12/2026). */
export function DriverDutyQuestion({ name, duty, onGive, onClose }: {
  name: string;
  duty: AskedDuty;
  onGive: () => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  return (
    <ConfirmDialog
      isOpen
      variant="warning"
      title={t(TEXT[duty].title, { name })}
      message={t(TEXT[duty].hint)}
      confirmText={t('driverDuty.give')}
      cancelText={t('driverDuty.other')}
      onConfirm={onGive}
      onClose={onClose}
    />
  );
}
