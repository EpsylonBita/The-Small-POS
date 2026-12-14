import React, { useState, useEffect } from 'react';
import toast from 'react-hot-toast';
import { ChevronRight } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { getBridge } from '../../../lib';
import { DRIVER_DUTY_LABELS, dutyToAsk, type AskedDuty } from '../../features/delivery-dispatch/driver-duty';
import { DriverDutyQuestion } from '../../features/delivery-dispatch/DriverDutyQuestion';
import { useDriverDuty } from '../../features/delivery-dispatch/useDriverDuty';

interface Driver {
  id: string;
  name: string;
  phone?: string;
  status: 'available' | 'busy' | 'offline';
  current_orders?: number;
  assignable?: boolean;
  availabilityReason?: 'active' | 'missing_shift' | 'inactive';
}

interface DriverAssignmentModalProps {
  isOpen: boolean;
  orderCount: number;
  branchId?: string;
  onDriverAssign: (driver: Driver) => void;
  onClose: () => void;
  /**
   * `change`: "Change driver" from an order's Edit options (founder request,
   * Tomikro 26/10/2026). The current driver is shown and cannot be picked
   * again; the parent announces the outcome and closes the picker once the
   * change is saved (it may first ask for an approval PIN).
   */
  mode?: 'assign' | 'change';
  currentDriverId?: string | null;
  currentDriverName?: string | null;
  isSaving?: boolean;
}

export const DriverAssignmentModal: React.FC<DriverAssignmentModalProps> = ({
  isOpen,
  orderCount,
  branchId,
  onDriverAssign,
  onClose,
  mode = 'assign',
  currentDriverId,
  currentDriverName,
  isSaving = false,
}) => {
  const isChange = mode === 'change';
  const bridge = getBridge();
  const { t } = useTranslation();
  const [drivers, setDrivers] = useState<Driver[]>([]);
  const [isLoading, setIsLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const dutyOf = useDriverDuty(isOpen);
  // What the till is asking about. One question per choice, however many orders go out, and it
  // stays until it is answered even if the driver's state changes meanwhile.
  const [asked, setAsked] = useState<{ driver: Driver; duty: AskedDuty } | null>(null);

  useEffect(() => {
    setAsked(null);
    if (isOpen) {
      fetchDrivers();
    }
  }, [isOpen, branchId]);

  const fetchDrivers = async () => {
    setIsLoading(true);
    setError(null);
    try {
      // Prefer the branchId passed from parent; otherwise use the terminal's configured branch
      let effectiveBranchId = branchId as string | undefined;
      if (!effectiveBranchId) {
        effectiveBranchId = await bridge.terminalConfig.getBranchId();
      }

      const result = await bridge.drivers.getActive(effectiveBranchId || '');
      const list = Array.isArray(result)
        ? result
        : Array.isArray((result as any)?.data)
          ? (result as any).data
          : [];

      if (!Array.isArray(result) && (result as any)?.success === false) {
        setError((result as any)?.error || t('modals.driverAssignment.fetchFailed'));
        return;
      }

      // Normalize field names: Rust returns staffId/staffName, frontend expects id/name/status
      const mapped: Driver[] = list.map((d: any) => ({
        id: d.id || d.staffId || d.staff_id || '',
        name: d.name || d.staffName || d.staff_name || 'Unknown Driver',
        phone: d.phone || '',
        status: d.status || 'available',
        current_orders: d.current_orders ?? d.currentOrders ?? 0,
        assignable: d.assignable ?? true,
        availabilityReason: d.availabilityReason ?? d.availability_reason ?? 'active',
      }));

      const normalized = mapped.slice().sort((a, b) => (a.name || '').localeCompare(b.name || ''));
      setDrivers(normalized);
    } catch (err) {
      setError(t('modals.driverAssignment.fetchFailed'));
      console.error('Error fetching drivers:', err);
    } finally {
      setIsLoading(false);
    }
  };

  const handleDriverSelect = (driver: Driver, confirmed = false) => {
    if (isChange && (isSaving || driver.id === currentDriverId)) return;
    const duty = confirmed || driver.assignable === false ? null : dutyToAsk(dutyOf(driver.id));
    if (duty) {
      setAsked({ driver, duty });
      return;
    }
    if (isChange) {
      if (driver.assignable === false) {
        toast.error(t('modals.driverAssignment.notAvailable', { name: driver.name }));
        return;
      }
      onDriverAssign(driver);
      return;
    }
    if (driver.assignable !== false) {
      onDriverAssign(driver);
      toast.success(t('modals.driverAssignment.assignedTo', { name: driver.name }));
      onClose();
    } else if (driver.availabilityReason === 'missing_shift' || driver.status !== 'available') {
      toast.error(t('modals.driverAssignment.notAvailable', { name: driver.name }));
    } else {
      toast.error(t('modals.driverAssignment.notAvailable', { name: driver.name }));
    }
  };

  return (
    <>
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={onClose}
      title={isChange ? t('modals.driverAssignment.changeTitle') : t('modals.driverAssignment.title')}
      size="md"
      className="max-w-lg!"
      closeOnBackdrop={false}
    >
      {isChange ? (
        <div className="mb-4 space-y-1">
          <p className="text-sm text-gray-600 dark:text-gray-400" data-testid="driver-change-current">
            {currentDriverName
              ? t('modals.driverAssignment.currentDriver', { name: currentDriverName })
              : t('modals.driverAssignment.noCurrentDriver')}
          </p>
          <p className="text-sm text-gray-600 dark:text-gray-400">
            {t('modals.driverAssignment.changeMessage')}
          </p>
        </div>
      ) : (
        <p className="text-[15px] liquid-glass-modal-text-muted mb-4">
          {t('modals.driverAssignment.message', { count: orderCount })}
        </p>
      )}

      {/* Loading State */}
      {isLoading && (
        <div className="flex justify-center py-8">
          <div className="animate-spin rounded-full h-8 w-8 border-b-2 border-yellow-400"></div>
        </div>
      )}

      {/* Error State */}
      {error && (
        <div className="pos-notice pos-notice--bad">
          {error}
        </div>
      )}

      {/* Empty State */}
      {!isLoading && drivers.length === 0 && !error && (
        <div className="text-center py-8 liquid-glass-modal-text-muted">
          {t('modals.driverAssignment.noDrivers')}
        </div>
      )}

      {/* Drivers List */}
      {!isLoading && drivers.length > 0 && (
        <div className="pos-glass-form-card pos-enter divide-y divide-(--pos-glass-rule) p-0! overflow-clip shrink-0">
          {drivers.map((driver) => {
            const isCurrent = isChange && driver.id === currentDriverId;
            const isDisabled = driver.assignable === false || isCurrent || (isChange && isSaving);
            const duty = dutyOf(driver.id);
            const dutyLabel = duty && DRIVER_DUTY_LABELS[duty];
            return (
              <button
                type="button"
                key={driver.id}
                data-testid={`driver-option-${driver.id}`}
                onClick={() => handleDriverSelect(driver)}
                disabled={isDisabled}
                className="flex w-full min-h-14 items-center justify-between gap-3 px-4 py-3 text-left disabled:opacity-55 enabled:active:bg-(--pos-glass-control) focus-visible:outline-2 focus-visible:-outline-offset-2"
              >
                <div className="font-medium liquid-glass-modal-text">
                  {driver.name}
                  {isCurrent && (
                    <span className="ml-2 text-xs liquid-glass-modal-text-muted">
                      {t('modals.driverAssignment.currentLabel')}
                    </span>
                  )}
                  {dutyLabel && (
                    <span
                      data-testid={`driver-duty-${driver.id}`}
                      className="block text-sm text-yellow-700 dark:text-yellow-300"
                    >
                      {t(dutyLabel)}
                    </span>
                  )}
                </div>
                {!isDisabled && <ChevronRight aria-hidden="true" className="size-5 shrink-0 text-(--pos-s-muted)" />}
              </button>
            );
          })}
        </div>
      )}
    </LiquidGlassModal>
    {isOpen && asked && (
      <DriverDutyQuestion
        name={asked.driver.name}
        duty={asked.duty}
        onGive={() => {
          setAsked(null);
          handleDriverSelect(asked.driver, true);
        }}
        onClose={() => setAsked(null)}
      />
    )}
    </>
  );
};

export default DriverAssignmentModal;
