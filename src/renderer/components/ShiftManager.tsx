import React, { useState, useEffect, forwardRef, useImperativeHandle } from 'react';
import { AlertTriangle, CheckCircle } from 'lucide-react';
import { useShift } from '../contexts/shift-context';
import { DeferredModal } from './ui/DeferredModal';
import { toast } from 'react-hot-toast';
import { useI18n } from '../contexts/i18n-context';
import { useFeatures } from '../hooks/useFeatures';
import { formatCurrency } from '../utils/format';

import type { ShiftLaunch } from './modals/StaffShiftModal';

const StaffShiftModal = React.lazy(() =>
  import('./modals/StaffShiftModal').then(module => ({ default: module.StaffShiftModal }))
);

export interface ShiftManagerRef {
  openCheckout: () => void;
  openCheckin: (origin?: ShiftLaunch) => void;
}

interface ShiftManagerProps {
  suppressAutoCheckin?: boolean;
}

export const ShiftManager = forwardRef<ShiftManagerRef, ShiftManagerProps>(({ suppressAutoCheckin = false }, ref) => {
  const { t } = useI18n();
  const { staff, activeShift, isShiftActive } = useShift();
  const { isFeatureEnabled, isMobileWaiter } = useFeatures();
  const hasCashDrawer = isFeatureEnabled('cashDrawer');
  const [shiftModalOrigin, setShiftModalOrigin] = useState<ShiftLaunch | null>(null);
  const showShiftModal = shiftModalOrigin !== null;
  const [shiftModalMode, setShiftModalMode] = useState<'checkin' | 'checkout'>('checkin');
  const [hasPromptedCheckIn, setHasPromptedCheckIn] = useState(false);

  // Auto-prompt check-in when logged in without active shift
  useEffect(() => {
    if (staff && !isShiftActive && !hasPromptedCheckIn && !suppressAutoCheckin) {
      // Small delay to ensure UI is ready
      const timer = setTimeout(() => {
        setShiftModalMode('checkin');
        setShiftModalOrigin('default');
        setHasPromptedCheckIn(true);
      }, 500);

      return () => clearTimeout(timer);
    }

    // Reset prompt flag when staff logs out
    if (!staff) {
      setHasPromptedCheckIn(false);
    }
  }, [staff, isShiftActive, hasPromptedCheckIn, suppressAutoCheckin]);

  // Expose checkout method via ref
  useImperativeHandle(ref, () => ({
    openCheckout: () => {
      if (isShiftActive) {
        setShiftModalMode('checkout');
        setShiftModalOrigin('default');
      } else {
        toast.error(t('shiftManager.noActiveShift'));
      }
    },
    openCheckin: (origin: ShiftLaunch = 'default') => {
      setShiftModalMode('checkin');
      setShiftModalOrigin(origin);
    }
  }));

  const handleShiftStarted = () => {
    toast.success(t('shiftManager.shiftStarted'));
    setShiftModalOrigin(null);
  };

  const handleShiftEnded = (variance?: number) => {
    if (variance !== undefined) {
      const amount = formatCurrency(Math.abs(variance));
      const varianceText = variance >= 0
        ? t('shiftManager.overage', { amount })
        : t('shiftManager.shortage', { amount });

      const toastStyle = variance >= 0
        ? { icon: <CheckCircle className="w-4 h-4" />, style: { background: '#10b981', color: 'white' } }
        : { icon: <AlertTriangle className="w-4 h-4" />, style: { background: '#facc15', color: '#18181b' } };

      toast.success(t('shiftManager.shiftEndedWithVariance', { variance: varianceText }), toastStyle);
    } else {
      toast.success(t('shiftManager.shiftEnded'));
    }
    setShiftModalOrigin(null);
  };

  const handleOpenCheckout = () => {
    if (isShiftActive) {
      setShiftModalMode('checkout');
      setShiftModalOrigin('default');
    }
  };

  const closeShift = () => setShiftModalOrigin(null);
  return (
    <DeferredModal isOpen={showShiftModal} onClose={closeShift}>
      <StaffShiftModal
        isOpen={showShiftModal}
        onClose={closeShift}
        mode={shiftModalMode}
        openedFrom={shiftModalOrigin ?? 'default'}
        hideCashDrawer={!hasCashDrawer}
        isMobileWaiter={isMobileWaiter}
      />
    </DeferredModal>
  );
});

ShiftManager.displayName = 'ShiftManager';
