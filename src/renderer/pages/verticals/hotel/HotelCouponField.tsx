import React, { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { CouponDialog } from '../../../components/menu/MenuCartDialog';
import { useOnBarcodeScan } from '../../../contexts/barcode-scanner-context';
import { useCartCoupon } from '../../../hooks/useCartCoupon';
import { useLoyaltyReader } from '../../../hooks/useLoyaltyReader';

export function HotelCouponField({ amount, branchId, onChange }: {
  amount: number; branchId: string | null; onChange: (id?: string) => void;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [input, setInput] = useState('');
  const { appliedCoupon, handleApplyCoupon, handleRemoveCoupon, cancelCouponValidation, couponError, isValidatingCoupon } =
    useCartCoupon(amount, branchId, coupon => {
      onChange(coupon.id);
      setOpen(false);
      setInput('');
    });
  const scan = (value: string) => {
    const code = value.trim().toUpperCase();
    if (!open || !code || isValidatingCoupon) return;
    setInput(code);
    void handleApplyCoupon(code);
  };
  const { start } = useLoyaltyReader(false, ({ uid }) => scan(uid));
  useOnBarcodeScan(scan);
  const label = t('menu.cart.couponButton');
  return <div className="flex items-center justify-between gap-2">
    {appliedCoupon ? <>
      <span className="rounded-xl bg-[#facc15] px-3 py-2 font-semibold text-black">{appliedCoupon.code}</span>
      <button type="button" className="pos-service-action min-h-11 min-w-11 active:scale-95"
        onClick={() => { handleRemoveCoupon(); onChange(undefined); }}>{t('common.remove')}</button>
    </> : <button type="button" className="pos-service-action min-h-11 min-w-11 active:scale-95"
      onClick={() => setOpen(true)}>{label}</button>}
    {open && <CouponDialog heading={label} couponInput={input} setCouponInput={setInput}
      onClose={() => { cancelCouponValidation(); setOpen(false); setInput(''); }}
      startLoyaltyReader={start} onApplyCoupon={handleApplyCoupon}
      isValidatingCoupon={isValidatingCoupon} couponError={couponError} />}
  </div>;
}
