import React from 'react';
import { AnimatePresence, motion, stagger, useIsPresent, useReducedMotion, type Variants } from 'framer-motion';
import { useI18n } from '../contexts/i18n-context';
import { User, CheckCircle, Pencil, Ban, Eraser, Map as MapIcon, Eye, RotateCcw, PackageCheck } from 'lucide-react';
import type { TabId } from './OrderTabsBar';
import type { Order } from '../types/orders';
import { useDispatchPlan } from '../features/delivery-dispatch/dispatch-plan-store';
import { dispatchReadyAction } from '../features/delivery-dispatch/dispatch-ready';
import './BulkActionsBar.css';

interface BulkActionsBarProps {
  selectedCount: number;
  selectionType?: 'pickup' | 'delivery' | null;
  deliverySelectionCanBeCompleted?: boolean;
  // «Έτοιμη» (THE-435): every selected order is a platform order that can
  // still advance to 'ready' — the button relays prepared/ready to the
  // platform, summoning the platform's own rider.
  platformReadySelectionEligible?: boolean;
  selectedOrderObjects?: readonly Order[];
  activeTab: TabId;
  onBulkAction: (action: string) => void;
  onClearSelection: () => void;
  isLoading?: boolean;
}

// The list moves on its own damped spring. Only the individual drops rebound.
const IOS_SPRING = { type: 'spring', duration: 0.38, bounce: 0 } as const;

const groupMotion: Variants = {
  open: { transition: { delayChildren: stagger(0.036) } },
  closing: { transition: { delayChildren: stagger(0.012, { from: 'last' }) } },
};

const dropMotion: Variants = {
  seed: { opacity: 0, x: -12, y: 16, scaleX: 0.28, scaleY: 0.62 },
  open: {
    opacity: 1,
    x: 0,
    y: [null, -3, 1, 0],
    scaleX: [null, 0.66, 1.04, 0.99, 1],
    scaleY: [null, 1.08, 0.96, 1.02, 1],
    transition: {
      duration: 0.5, ease: 'easeInOut',
      opacity: { duration: 0.1 },
      x: { duration: 0.32, ease: 'easeOut' },
    },
  },
  closing: {
    opacity: 0, x: -6, y: 9, scaleX: 0.65, scaleY: 0.78,
    transition: { duration: 0.16, ease: 'easeIn' },
  },
};

const labelMotion: Variants = {
  seed: { opacity: 0 },
  open: { opacity: 1, transition: { delay: 0.12, duration: 0.14 } },
  closing: { opacity: 0, transition: { duration: 0.08 } },
};

// Keep press feedback on the native button independent of the drop's shape.
export function ActionDrop({ children, ...props }: React.ButtonHTMLAttributes<HTMLButtonElement>) {
  return (
    <motion.div className="order-action-drop" layout="position" variants={dropMotion}>
      <button type="button" {...props}>
        <motion.span className="order-action-label" variants={labelMotion}>
          {children}
        </motion.span>
      </button>
    </motion.div>
  );
}

export function SelectionDrops({ count, children }: { count: number; children: React.ReactNode }) {
  const { t } = useI18n();
  const present = useIsPresent();
  const reduced = useReducedMotion();
  return (
    <motion.div
      className="order-action-drops"
      role="group"
      aria-label={t('orders.title')}
      inert={!present}
      variants={groupMotion}
      initial={reduced ? false : "seed"}
      animate={reduced ? undefined : "open"}
      exit={reduced ? undefined : "closing"}
    >
      <motion.div
        className="order-action-count border-2 border-(--pos-s-yellow) bg-(--pos-s-surface-2) text-(--pos-s-fg)"
        layout="position"
        variants={dropMotion}
        aria-live="polite"
        aria-atomic="true"
      >
        <span className="sr-only">{t('orders.title')} </span>
        <span>{count}</span>
      </motion.div>
      {children}
    </motion.div>
  );
}

type ButtonVariant = 'primary' | 'secondary' | 'warning' | 'danger' | 'success' | 'reset' | 'info' | 'map' | 'neutral';

export function getButtonStyles(
  variant: ButtonVariant,
  _isCompact = false
) {
  const baseStyles =
    'pos-solid-btn pos-solid-btn--sm min-h-[40px] sm:min-h-touch flex items-center justify-center whitespace-nowrap ' +
    'transition-transform duration-150 active:scale-95 touch-feedback ' +
    'focus-visible:outline-hidden focus-visible:ring-2 focus-visible:ring-(--pos-s-fg) focus-visible:ring-offset-2';

  switch (variant) {
    case 'success':
    case 'reset':
      return `${baseStyles} pos-solid-btn--primary`;
    case 'danger':
      return `${baseStyles} pos-solid-btn--danger`;
    case 'warning':
    case 'primary':
    case 'secondary':
    case 'info':
    case 'map':
    case 'neutral':
      return baseStyles;
    default:
      return baseStyles;
  }
}

const BulkActionsBar: React.FC<BulkActionsBarProps> = React.memo(({
  selectedCount,
  selectionType = null,
  deliverySelectionCanBeCompleted = false,
  platformReadySelectionEligible = false,
  selectedOrderObjects,
  activeTab,
  onBulkAction,
  onClearSelection,
  isLoading,
}) => {
  const { t } = useI18n();
  const ready = useDispatchPlan(({ mode, marks }) => activeTab === 'orders' && selectionType === 'delivery' &&
    !platformReadySelectionEligible && selectedOrderObjects && selectedOrderObjects.length === selectedCount
    ? dispatchReadyAction(selectedOrderObjects, mode, marks) : null);

  const reduced = useReducedMotion();

  return (
    <AnimatePresence initial={false}>
      {selectedCount > 0 && (
        <motion.div
          key="bulk-actions"
          data-testid="bulk-actions-bar"
          initial={{ height: 0, opacity: 0, overflow: 'hidden' }}
          animate={{ height: 'auto', opacity: 1, pointerEvents: 'auto', transitionEnd: { overflow: 'visible' } }}
          // A closing bar takes no taps: the selection is already gone.
          exit={{ height: 0, opacity: 0, overflow: 'hidden', pointerEvents: 'none' }}
          transition={reduced ? { duration: 0 } : IOS_SPRING}
          style={{ container: "order-actions / inline-size" }}
        >
          <SelectionDrops count={selectedCount}>
            {activeTab === 'delivered' && (
              <>
                <ActionDrop className={`${getButtonStyles('reset')} bulk-action-reset uppercase`} onClick={(e) => { e.preventDefault(); onBulkAction('reset'); }}>
                  <RotateCcw aria-hidden="true" />{t('bulkActions.reset')}
                </ActionDrop>
                <ActionDrop className={getButtonStyles('warning')} onClick={(e) => { e.preventDefault(); onBulkAction('edit'); }}>
                  <Pencil aria-hidden="true" />{t('bulkActions.edit')}
                </ActionDrop>
                <ActionDrop className={getButtonStyles('danger')} onClick={(e) => { e.preventDefault(); onBulkAction('cancel'); }}>
                  <Ban aria-hidden="true" />{t('bulkActions.cancel')}
                </ActionDrop>
              </>
            )}

            {/* Conditional actions by selectionType */}
            {activeTab === 'canceled' && (
              <ActionDrop className={getButtonStyles('success')} onClick={(e) => { e.preventDefault(); onBulkAction('restore'); }}>
                <RotateCcw aria-hidden="true" />{t('bulkActions.restore')}
              </ActionDrop>
            )}

            {activeTab === 'orders' && selectionType === 'delivery' && (
              <>
                <ActionDrop className={getButtonStyles('primary')} onClick={(e) => { e.preventDefault(); onBulkAction('assign'); }}>
                  <User aria-hidden="true" />{t('bulkActions.driver')}
                </ActionDrop>
                {/* Platform orders only: relays prepared/ready to the platform so
                    THEIR rider is dispatched. «Οδηγός» stays for phone orders and
                    for platform agreements served by store drivers (THE-435). */}
                {platformReadySelectionEligible && (
                  <ActionDrop className={getButtonStyles(deliverySelectionCanBeCompleted ? 'neutral' : 'success')} onClick={(e) => { e.preventDefault(); onBulkAction('platform_ready'); }}>
                    <PackageCheck aria-hidden="true" />{t('bulkActions.ready')}
                  </ActionDrop>
                )}
                {ready && (
                  <ActionDrop className={getButtonStyles('success')} disabled={isLoading} onClick={(e) => { e.preventDefault(); onBulkAction('dispatch_ready'); }}>
                    <PackageCheck aria-hidden="true" />{t(ready === 'undo' ? 'driverDispatch.unready' : 'bulkActions.ready')}
                  </ActionDrop>
                )}
                {deliverySelectionCanBeCompleted && (
                  <ActionDrop className={getButtonStyles('success')} onClick={(e) => { e.preventDefault(); onBulkAction('delivered'); }}>
                    <CheckCircle aria-hidden="true" />{t('bulkActions.delivered')}
                  </ActionDrop>
                )}
                <ActionDrop className={getButtonStyles('warning')} onClick={(e) => { e.preventDefault(); onBulkAction('edit'); }}>
                  <Pencil aria-hidden="true" />{t('bulkActions.edit')}
                </ActionDrop>
                <ActionDrop className={getButtonStyles('danger')} onClick={(e) => { e.preventDefault(); onBulkAction('cancel'); }}>
                  <Ban aria-hidden="true" />{t('bulkActions.cancel')}
                </ActionDrop>
                {/* Single-stop directions live in the order details modal. */}
                {selectedCount >= 2 && (
                  <ActionDrop className={getButtonStyles('map')} onClick={(e) => { e.preventDefault(); onBulkAction('map'); }}>
                    <MapIcon aria-hidden="true" />{t('bulkActions.map')}
                  </ActionDrop>
                )}
              </>
            )}

            {activeTab === 'orders' && selectionType === 'pickup' && (
              <>
                {/* Platform takeaway orders need the same prepared/ready relay —
                    efood notifies the customer their pickup is ready. */}
                {platformReadySelectionEligible && (
                  <ActionDrop className={getButtonStyles('neutral')} onClick={(e) => { e.preventDefault(); onBulkAction('platform_ready'); }}>
                    <PackageCheck aria-hidden="true" />{t('bulkActions.ready')}
                  </ActionDrop>
                )}
                <ActionDrop className={`${getButtonStyles('success')}`} onClick={(e) => { e.preventDefault(); onBulkAction('delivered'); }}>
                  <CheckCircle aria-hidden="true" />{t('bulkActions.delivered')}
                </ActionDrop>
                <ActionDrop className={getButtonStyles('warning')} onClick={(e) => { e.preventDefault(); onBulkAction('edit'); }}>
                  <Pencil aria-hidden="true" />{t('bulkActions.edit')}
                </ActionDrop>
                <ActionDrop className={getButtonStyles('danger')} onClick={(e) => { e.preventDefault(); onBulkAction('cancel'); }}>
                  <Ban aria-hidden="true" />{t('bulkActions.cancel')}
                </ActionDrop>
              </>
            )}

            {/* View shows only when single selection */}
            {selectedCount === 1 && (
              <ActionDrop className={getButtonStyles('neutral', true)} onClick={(e) => { e.preventDefault(); onBulkAction('view'); }}>
                <Eye aria-hidden="true" />{t('bulkActions.view')}
              </ActionDrop>
            )}

            <ActionDrop
              onClick={(e) => {
                e.preventDefault();
                onClearSelection();
              }}
              className={getButtonStyles('neutral')}
            >
              <Eraser aria-hidden="true" />
              <span>{t('bulkActions.clear')}</span>
            </ActionDrop>
          </SelectionDrops>
        </motion.div>
      )}
    </AnimatePresence>
  );
});

export default BulkActionsBar;
