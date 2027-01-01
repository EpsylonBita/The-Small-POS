import { Loader2, ScanLine } from 'lucide-react';
import React from 'react';
import { LayoutGroup } from 'framer-motion';
import { useTranslation } from 'react-i18next';
import { DashboardTabStrip } from '../OrderTabsBar';
import { LiquidGlassModal } from '../ui/pos-glass-components';
import { CentsMoneyInput } from '../ui/CentsMoneyInput';
import type { CartLineDiscountMode } from '../../utils/cart-line-discounts';
import { formatCurrency } from '../../utils/format';
import { getStoreCurrency } from '../../utils/store-currency';
import './menu-cart-tools.css';

interface MenuCartDialogProps {
  heading: string;
  hint?: string;
  onClose: () => void;
  onApply: () => void;
  disabled: boolean;
  applyLabel: React.ReactNode;
  clear?: { label: string; onClick: () => void };
  inputRef?: React.RefObject<HTMLInputElement | null>;
  children: React.ReactNode;
}

export function MenuCartDialog({
  heading, hint, onClose, onApply, disabled, applyLabel, clear, inputRef, children,
}: MenuCartDialogProps) {
  const { t } = useTranslation();
  return (
    <LiquidGlassModal
      isOpen
      onClose={onClose}
      title={heading}
      titleAccessory={hint && <p className="cart-tool-hint">{hint}</p>}
      initialFocusRef={inputRef}
      size={clear ? 'md' : 'sm'}
      className={clear ? 'cart-tool-dialog cart-discount-dialog' : 'cart-tool-dialog'}
      contentClassName="cart-tool-content"
      footer={
        <div className="cart-tool-actions">
          {clear && (
            <button type="button" className="cart-tool-action cart-tool-clear" onClick={clear.onClick}>
              {clear.label}
            </button>
          )}
          <button type="button" className="cart-tool-action" onClick={onClose}>
            {t('common.cancel', 'Cancel')}
          </button>
          <button type="button" className="cart-tool-action cart-tool-primary" onClick={onApply} disabled={disabled}>
            {applyLabel}
          </button>
        </div>
      }
    >
      {children}
    </LiquidGlassModal>
  );
}

const presets = Array.from({ length: 10 }, (_, index) => (index + 1) * 10);

interface CartDiscountDialogProps extends Pick<MenuCartDialogProps, 'heading' | 'hint' | 'onClose' | 'onApply' | 'disabled'> {
  clear: NonNullable<MenuCartDialogProps['clear']>;
  mode: CartLineDiscountMode;
  draft: number;
  input: string;
  maxPercentage: number;
  overMax: boolean;
  subtotal: number;
  fixedDisabled?: boolean;
  onModeChange: (mode: CartLineDiscountMode) => void;
  onChange: (input: string, amount?: number) => void;
}

export function CartDiscountDialog({
  mode, draft, input, maxPercentage, overMax, subtotal, fixedDisabled = false,
  onModeChange, onChange, ...dialog
}: CartDiscountDialogProps) {
  const { t } = useTranslation();
  const id = React.useId();
  const inputRef = React.useRef<HTMLInputElement>(null);
  const percentage = mode === 'percentage';
  const fieldProps = {
    id,
    ref: inputRef,
    value: input,
    className: 'cart-tool-input',
    'aria-invalid': overMax,
    'aria-describedby': overMax ? id + '-error' : undefined,
    onKeyDown: (event: React.KeyboardEvent<HTMLInputElement>) => {
      if (event.key === 'Enter' && !dialog.disabled) {
        event.preventDefault();
        dialog.onApply();
      }
    },
  };

  return (
    <MenuCartDialog {...dialog} inputRef={inputRef} applyLabel={t('menu.cart.applyDiscount', 'Apply discount')}>
      <LayoutGroup id={id}>
        <DashboardTabStrip<CartLineDiscountMode>
          label={dialog.heading}
          activeTab={mode}
          onTabChange={onModeChange}
          tabs={[
            { id: 'percentage', label: t('menu.cart.percentMode', '% Mode') },
            { id: 'fixed', label: t('menu.cart.fixedMode', 'Fixed') },
          ]}
        />
      </LayoutGroup>
      <div>
        <p className="cart-tool-label">{t('menu.cart.quickDiscounts', 'Quick discounts')}</p>
        <div className="cart-discount-presets">
          {presets.map((value) => (
            <button
              key={value}
              type="button"
              className="cart-tool-action"
              aria-pressed={Math.abs(draft - value) < 0.001}
              disabled={percentage ? value > maxPercentage : fixedDisabled}
              onClick={() => {
                const nextValue = percentage ? value : Math.min(value, subtotal);
                onChange(String(nextValue), nextValue);
              }}
            >
              {percentage ? `${value}%` : formatCurrency(value)}
            </button>
          ))}
        </div>
      </div>
      <div>
        <label className="cart-tool-label" htmlFor={id}>{t('menu.cart.manualDiscount', 'Manual discount')}</label>
        <div className="cart-tool-amount">
          {percentage ? (
            <input
              {...fieldProps}
              type="text"
              inputMode="decimal"
              placeholder="0"
              onChange={(event) => onChange(event.target.value)}
            />
          ) : (
            <CentsMoneyInput
              {...fieldProps}
              aria-label={t('menu.cart.discountAmount', 'Discount amount')}
              placeholder={t('menu.cart.discountAmount', 'Discount amount')}
              onValueChange={onChange}
            />
          )}
          <span>{percentage ? '%' : (getStoreCurrency() ?? '—')}</span>
        </div>
        {overMax && (
          <p className="cart-tool-error" role="alert" id={id + '-error'}>
            {t('menu.cart.discountExceeded', { max: maxPercentage })}
          </p>
        )}
      </div>
    </MenuCartDialog>
  );
}

export function CouponDialog({ heading, onClose, couponInput, setCouponInput, onApplyCoupon, isValidatingCoupon,
  couponError, startLoyaltyReader }: {
  heading: string;
  onClose: () => void;
  couponInput: string;
  setCouponInput: (code: string) => void;
  onApplyCoupon: (code: string) => void;
  isValidatingCoupon: boolean;
  couponError?: string | null;
  startLoyaltyReader?: () => Promise<unknown>;
}) {
  const { t } = useTranslation();
  const couponInputRef = React.useRef<HTMLInputElement | null>(null);
  const applyCouponFromModal = React.useCallback(() => {
    const normalizedCode = couponInput.trim().toUpperCase();
    if (!normalizedCode) {
      return;
    }
    setCouponInput(normalizedCode);
    onApplyCoupon(normalizedCode);
  }, [couponInput, onApplyCoupon, setCouponInput]);

  return (
    <MenuCartDialog
      heading={heading}
      onClose={onClose}
      onApply={applyCouponFromModal}
      disabled={!couponInput.trim() || isValidatingCoupon}
      applyLabel={isValidatingCoupon
        ? <Loader2 className="w-5 h-5 animate-spin" aria-label={t('menu.cart.applyCoupon', 'Apply')} />
        : t('menu.cart.applyCoupon', 'Apply')}
      inputRef={couponInputRef}
    >
      <div>
        <div className="cart-coupon-entry">
          <input
            ref={couponInputRef}
            type="text"
            autoComplete="off"
            value={couponInput}
            onChange={(event) => setCouponInput(event.target.value.toUpperCase())}
            onKeyDown={(event) => {
              if (event.key === 'Enter' && couponInput.trim() && !isValidatingCoupon) {
                event.preventDefault();
                applyCouponFromModal();
              }
            }}
            aria-label={t('menu.cart.couponPlaceholder', 'Coupon code')}
            placeholder={t('menu.cart.couponPlaceholder', 'Coupon code')}
            className="cart-tool-input"
          />
          <button
            type="button"
            className="cart-tool-action"
            onClick={() => {
              startLoyaltyReader?.().catch(() => undefined);
              couponInputRef.current?.focus();
            }}
          >
            <ScanLine className="w-5 h-5" aria-hidden="true" />
            {t('menu.cart.scanCoupon', 'Scan')}
          </button>
        </div>
        {couponError && <p role="alert" className="mt-2 text-sm liquid-glass-modal-text">{couponError}</p>}
      </div>
    </MenuCartDialog>
  );
}
