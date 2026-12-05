import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { toast } from 'react-hot-toast';
import { getBridge } from '../../../lib';
import { isOrderOpenNoticeRefusal, orderNoticeRefusalCode } from '../../../lib/order-open-notice';
import { usePrivilegedActionConfirmation } from '../../hooks/usePrivilegedActionConfirmation';
import { announceOrderNoticeMoveRefusal } from '../../services/OrderNoticeStatusGuard';
import { driverChangeErrorKey } from '../../utils/driverChange';
import DriverAssignmentModal from './DriverAssignmentModal';

export interface DriverChangeTarget {
  orderId: string;
  orderNumber?: string;
  currentDriverId: string | null;
  currentDriverName: string | null;
}

export function DriverChangeDialog({ target, onClose, onChanged }: {
  target: DriverChangeTarget;
  onClose: () => void;
  onChanged: () => void | Promise<void>;
}) {
  const { t } = useTranslation();
  const { runWithPrivilegedConfirmation, confirmationModal } = usePrivilegedActionConfirmation();
  const [saving, setSaving] = useState(false);

  const selectDriver = async (driver: { id: string; name: string }) => {
    if (saving) return;
    setSaving(true);
    try {
      const result: any = await runWithPrivilegedConfirmation({
        scope: 'cash_drawer_control',
        action: () => getBridge().orders.changeDriver({ orderId: target.orderId, driverId: driver.id }),
        title: t('orderDashboard.driverChange.approvalTitle'),
        approvalSubtitle: t('orderDashboard.driverChange.approvalSubtitle'),
      });
      if (result?.success !== true) throw new Error(result?.error || 'DRIVER_CHANGE_FAILED');
      if (isOrderOpenNoticeRefusal(result)) {
        announceOrderNoticeMoveRefusal([{
          id: target.orderId,
          number: target.orderNumber || target.orderId,
          errorCode: orderNoticeRefusalCode(result),
        }], t);
      } else {
        toast.success(t('orderDashboard.driverChange.success', { name: result?.data?.driverName || driver.name }));
      }
      await onChanged();
    } catch (error) {
      const details = error as { error?: unknown; message?: unknown } | null;
      if (/confirmation cancelled/i.test(String(details?.error || details?.message || error))) return;
      console.error('Failed to change the driver:', error);
      toast.error(t(driverChangeErrorKey(error)), { id: 'driver-change-error', duration: 8000 });
    } finally {
      setSaving(false);
    }
  };

  return (
    <>
      <DriverAssignmentModal
        isOpen
        mode="change"
        orderCount={1}
        currentDriverId={target.currentDriverId}
        currentDriverName={target.currentDriverName}
        isSaving={saving}
        onDriverAssign={selectDriver}
        onClose={() => { if (!saving) onClose(); }}
      />
      {confirmationModal}
    </>
  );
}
