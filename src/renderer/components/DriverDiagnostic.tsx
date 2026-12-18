import React, { useState } from 'react';
import { Check } from 'lucide-react';
import { LiquidGlassModal } from './ui/pos-glass-components';
import toast from 'react-hot-toast';
import i18n from '../../lib/i18n';
import { getBridge } from '../../lib';

interface DiagnosticResult {
  total: number;
  withDriver: number;
  withoutDriver: number;
  earningsCount: number;
  ordersWithoutDriver: Array<{
    id: string;
    orderNumber: string;
    status: string;
    createdAt: string;
  }>;
  recentDriverShifts: Array<{
    id: string;
    staff_id: string;
    status: string;
    check_in_time: string;
    check_out_time?: string;
  }>;
}

export const DriverDiagnostic: React.FC<{ isOpen: boolean; onClose: () => void }> = ({
  isOpen,
  onClose,
}) => {
  const bridge = getBridge();
  const [isChecking, setIsChecking] = useState(false);
  const [isFixing, setIsFixing] = useState(false);
  const [result, setResult] = useState<DiagnosticResult | null>(null);
  const [selectedDriverId, setSelectedDriverId] = useState('');

  const handleCheck = async () => {
    setIsChecking(true);
    try {
      const response = await bridge.diagnostics.checkDeliveredOrders();
      if (response?.success) {
        setResult(response.data);
        toast.success(i18n.t('delivery.messages.diagnosticCount', { count: response.data.total }));
      } else {
        console.error('Check failed:', response?.error);
        toast.error(i18n.t('kitchen.loadError'));
      }
    } catch (error) {
      console.error('Check failed:', error);
      toast.error(i18n.t('kitchen.loadError'));
    } finally {
      setIsChecking(false);
    }
  };

  const handleFix = async () => {
    if (!selectedDriverId) {
      toast.error(i18n.t('delivery.messages.selectDriver'));
      return;
    }

    setIsFixing(true);
    try {
      const response = await bridge.diagnostics.fixMissingDriverIds(selectedDriverId);
      if (response?.success) {
        toast.success(i18n.t('delivery.messages.diagnosticFixed', {
          fixed: response.fixed,
          earnings: response.earningsCreated,
        }));
        // Re-check to update the display
        await handleCheck();
      } else {
        console.error('Fix failed:', response?.error);
        toast.error(response?.error === 'Driver not found or has no shifts'
          ? i18n.t('delivery.messages.diagnosticDriverMissing')
          : i18n.t('errors.updateFailed'));
      }
    } catch (error) {
      console.error('Fix failed:', error);
      toast.error(i18n.t('errors.updateFailed'));
    } finally {
      setIsFixing(false);
    }
  };

  return (
    <LiquidGlassModal isOpen={isOpen} onClose={onClose} title="Driver Orders Diagnostic" size="lg" className="max-w-2xl!">
      <div className="space-y-6">
        {/* Check Button */}
        <div className="flex justify-between items-center">
          <p className="liquid-glass-modal-text-muted text-sm">
            Check for delivery orders without driver assignment
          </p>
          <button
            onClick={handleCheck}
            disabled={isChecking}
            className="liquid-glass-modal-text px-4 py-2 bg-(--pos-s-surface-2) border border-(--pos-s-border) rounded-xl active:bg-(--pos-s-surface-2) disabled:opacity-50 disabled:cursor-not-allowed transition-all"
          >
            {isChecking ? 'Checking...' : 'Check Orders'}
          </button>
        </div>

        {/* Results */}
        {result && (
          <div className="space-y-4">
            {/* Summary */}
            <div className="grid grid-cols-4 gap-4">
              <div className="bg-(--pos-s-surface-2) border border-(--pos-s-border) rounded-2xl p-3">
                <div className="liquid-glass-modal-text text-2xl font-bold">{result.total}</div>
                <div className="liquid-glass-modal-text-muted text-sm">Total Delivered</div>
              </div>
              <div className="bg-(--pos-s-surface-2) border border-(--pos-s-border) rounded-2xl p-3">
                <div className="text-2xl font-bold text-green-700 dark:text-green-400">{result.withDriver}</div>
                <div className="liquid-glass-modal-text-muted text-sm">With Driver</div>
              </div>
              <div className="bg-(--pos-s-surface-2) border border-(--pos-s-border) rounded-2xl p-3">
                <div className="text-2xl font-bold text-red-700 dark:text-red-400">{result.withoutDriver}</div>
                <div className="liquid-glass-modal-text-muted text-sm">Missing Driver</div>
              </div>
              <div className="bg-(--pos-s-surface-2) border border-(--pos-s-border) rounded-2xl p-3">
                <div className="text-2xl font-bold text-purple-400">{result.earningsCount}</div>
                <div className="liquid-glass-modal-text-muted text-sm">Driver Earnings</div>
              </div>
            </div>

            {/* Driver Selection */}
            {result.withoutDriver > 0 && (
              <div className="bg-(--pos-s-surface-2) border border-(--pos-s-border) rounded-2xl p-4">
                <h3 className="liquid-glass-modal-text text-lg font-semibold mb-3">
                  Fix Missing Driver Assignments
                </h3>
                <p className="liquid-glass-modal-text-muted text-sm mb-3">
                  Select a driver to assign to all {result.withoutDriver} orders without a driver:
                </p>

                {/* Driver Shift Selection */}
                <div className="space-y-2 mb-3">
                  {result.recentDriverShifts.length > 0 ? (
                    result.recentDriverShifts.map((shift) => (
                      <button
                        key={shift.id}
                        onClick={() => setSelectedDriverId(shift.staff_id)}
                        className={`w-full text-left p-3 rounded-lg border transition-all ${
                          selectedDriverId === shift.staff_id
                            ? 'bg-(--pos-s-surface-2) border-(--pos-s-border)'
                            : 'liquid-glass-modal-inset'
                        }`}
                      >
                        <div className="flex justify-between items-center">
                          <div>
                            <div className="liquid-glass-modal-text font-medium">
                              Driver: {shift.staff_id.substring(0, 8)}...
                            </div>
                            <div className="liquid-glass-modal-text-muted text-sm">
                              Shift: {shift.id.substring(0, 8)}... | Status: {shift.status}
                            </div>
                          </div>
                          {selectedDriverId === shift.staff_id && (
                            <div className="flex items-center gap-1 text-green-700 dark:text-green-400">
                              <Check className="w-4 h-4" />
                              <span>Selected</span>
                            </div>
                          )}
                        </div>
                      </button>
                    ))
                  ) : (
                    <div className="liquid-glass-modal-text-muted text-center py-4">
                      No driver shifts found. Please create a driver shift first.
                    </div>
                  )}
                </div>

                <button
                  onClick={handleFix}
                  disabled={isFixing || !selectedDriverId}
                  className="liquid-glass-modal-text w-full px-4 py-3 bg-(--pos-s-surface-2) border border-(--pos-s-border) rounded-xl active:bg-(--pos-s-surface-2) font-semibold disabled:opacity-50 disabled:cursor-not-allowed transition-all"
                >
                  {isFixing ? 'Fixing...' : `Assign Driver to ${result.withoutDriver} Orders`}
                </button>
              </div>
            )}

            {/* Orders Without Driver */}
            {result.ordersWithoutDriver.length > 0 && (
              <div>
                <h3 className="liquid-glass-modal-text text-lg font-semibold mb-2">
                  Orders Without Driver ({result.ordersWithoutDriver.length})
                </h3>
                <div className="max-h-60 overflow-y-auto space-y-2 scrollbar-hide">
                  {result.ordersWithoutDriver.map((order) => (
                    <div
                      key={order.id}
                      className="liquid-glass-modal-inset rounded-xl p-3"
                    >
                      <div className="flex justify-between items-center">
                        <div>
                          <div className="liquid-glass-modal-text font-medium">#{order.orderNumber}</div>
                          <div className="liquid-glass-modal-text-muted text-sm">
                            Status: {order.status} | Created:{' '}
                            {new Date(order.createdAt).toLocaleString()}
                          </div>
                        </div>
                        <div className="text-red-700 dark:text-red-400 text-sm">No Driver</div>
                      </div>
                    </div>
                  ))}
                </div>
              </div>
            )}
          </div>
        )}
      </div>
    </LiquidGlassModal>
  );
};
