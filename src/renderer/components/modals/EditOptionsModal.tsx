import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import React from 'react';
import { ArrowRightLeft, ChevronRight, ClipboardList, CreditCard, LockKeyhole, SquarePen, UserRound } from 'lucide-react';
import '../OrderTabsBar.css';
import './order-actions.css';
import { useTranslation } from 'react-i18next';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { DeliveryScooterIcon } from '../icons/OrderTypeGlyphs';

interface EditOptionsModalProps {
  isOpen: boolean;
  orderCount: number;
  onEditInfo: () => void;
  onEditOrder: () => void;
  onChangeOrderType: (type: "pickup" | "delivery" | "dine-in") => void;
  currentOrderType?: "pickup" | "delivery" | "dine-in";
  onEditPayment: () => void;
  canEditPayment: boolean;
  canConvertToDelivery?: boolean;
  canConvertToTable?: boolean;
  canConvertFromOrder?: boolean;
  paymentEditHint?: string;
  /**
   * "Change driver" (founder request, field incident): one delivery order
   * that is not cancelled, delivered ones included. The cashier picked the
   * wrong driver; the driver earning and the courier's cash follow the change.
   */
  canChangeDriver?: boolean;
  currentDriverName?: string | null;
  onChangeDriver?: () => void;
  onClose: () => void;
}

export const EditOptionsModal: React.FC<EditOptionsModalProps> = ({
  isOpen,
  orderCount,
  onEditInfo,
  onEditOrder,
  onChangeOrderType,
  currentOrderType = "pickup",
  onEditPayment,
  canEditPayment,
  canConvertToDelivery = true,
  canConvertToTable = true,
  canConvertFromOrder = true,
  paymentEditHint,
  canChangeDriver = false,
  currentDriverName,
  onChangeDriver,
  onClose
}) => {
  const canChangeType = canConvertFromOrder && (currentOrderType !== 'pickup' || canConvertToDelivery || canConvertToTable);
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  const { t } = useTranslation();

  return (
    <LiquidGlassModal
      isOpen={isOpen}
      onClose={onClose}
      title={t('modals.editOptions.title')}
      titleAccessory={
        <>
          <span className="order-action-emblem" aria-hidden="true"><SquarePen /></span>
          <p className="order-action-count">{t('modals.editOptions.message', { count: orderCount })}</p>
        </>
      }
      size="md"
      className="order-action-window"
      contentClassName="order-action-scroll"
    >
      <div className="order-action-body">
        <div className="order-action-panel order-edit-list">
          <button type="button" className="order-edit-row" onClick={onEditInfo}>
            <span className="order-edit-icon" aria-hidden="true"><UserRound /></span>
            <span>
              <strong>{t('modals.editOptions.editCustomerInfo')}</strong>
              <span className="order-action-hint">{t('modals.editOptions.editCustomerInfoDesc')}</span>
            </span>
            <ChevronRight aria-hidden="true" />
          </button>
          <button type="button" className="order-edit-row" onClick={onEditOrder}>
            <span className="order-edit-icon order-edit-items" aria-hidden="true"><ClipboardList /></span>
            <span>
              <strong>{t('modals.editOptions.editOrderItems')}</strong>
              <span className="order-action-hint">{t('modals.editOptions.editOrderItemsDesc')}</span>
            </span>
            <ChevronRight aria-hidden="true" />
          </button>
          <button type="button" className="order-edit-row" onClick={onEditPayment} disabled={!canEditPayment}>
            <span className="order-edit-icon order-edit-payment" aria-hidden="true"><CreditCard /></span>
            <span>
              <strong>{t('modals.editOptions.editPaymentMethod')}</strong>
              <span className="order-action-hint">
                {canEditPayment
                  ? t('modals.editOptions.editPaymentMethodDesc')
                  : (paymentEditHint || t('orderDashboard.paymentMethodEditUnavailable'))}
              </span>
            </span>
            {canEditPayment ? <ChevronRight aria-hidden="true" /> : <LockKeyhole aria-hidden="true" />}
          </button>
          <AnimatePresence initial={false}>
            {orderCount === 1 && canChangeDriver && onChangeDriver && (
              <motion.div {...revealMotion}>
                <button type="button" className="order-edit-row" data-testid="edit-options-change-driver" onClick={onChangeDriver}>
                  <span className="order-edit-icon" aria-hidden="true">
                    <DeliveryScooterIcon className="h-7 w-7 shrink-0 text-sky-700 dark:text-sky-300" />
                  </span>
                  <span>
                    <strong>{t('modals.editOptions.changeDriver')}</strong>
                    <span className="order-action-hint" data-testid="edit-options-current-driver">
                      {currentDriverName
                        ? t('modals.editOptions.changeDriverCurrent', { name: currentDriverName })
                        : t('modals.editOptions.changeDriverNone')}
                    </span>
                  </span>
                  <ChevronRight aria-hidden="true" />
                </button>
              </motion.div>
            )}
          </AnimatePresence>
        </div>
        <AnimatePresence initial={false} key={String(canChangeType)}>
          {canChangeType && orderCount === 1 && (
            <motion.section {...revealMotion} className="order-action-panel order-edit-type">
              <h3>
                <ArrowRightLeft aria-hidden="true" />
                {t('modals.editOptions.changeOrderType', 'Change Order Type')}
              </h3>
              <p className="order-action-hint">
                {t('modals.editOptions.changeOrderTypeDesc', 'Reprice the order using pickup, delivery, or dine-in tiers')}
              </p>
              <div
                className="order-tab-strip order-action-choices"
                role="group"
                aria-label={t('modals.editOptions.changeOrderType', 'Change Order Type')}
              >
                {([
                  ["pickup", t('orders.type.pickup', 'Pickup')],
                  ["delivery", t('orders.type.delivery', 'Delivery')],
                  ["dine-in", t('orders.type.dineIn', 'Dine In')],
                ] as const).map(([type, label]) => {
                  if ((type === 'delivery' && !canConvertToDelivery) || (type === 'dine-in' && !canConvertToTable)) return null;
                  const isActive = currentOrderType === type;
                  return (
                    <button
                      key={type}
                      type="button"
                      onClick={() => onChangeOrderType(type)}
                      aria-pressed={isActive}
                      disabled={isActive}
                      className="order-tab"
                    >
                      {label}
                    </button>
                  );
                })}
              </div>
            </motion.section>
          )}
        </AnimatePresence>
      </div>
    </LiquidGlassModal>
  );
};

export default EditOptionsModal;
