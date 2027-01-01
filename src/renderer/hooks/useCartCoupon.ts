import { useCallback, useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import toast from 'react-hot-toast';
import type { AppliedCoupon } from '../components/menu/MenuCart';
import { getBridge, isBrowser } from '../../lib';
import { getCachedTerminalCredentials } from '../services/terminal-credentials';
import { posApiPost } from '../utils/api-helpers';
import { resolveCouponErrorKey, COUPON_ERROR_FALLBACKS } from '../utils/couponErrors';

export function useCartCoupon(orderTotal: number, preferredBranchId?: string | null, onValidated?: (coupon: AppliedCoupon) => void) {
  const { t } = useTranslation();
  const [appliedCoupon, setAppliedCoupon] = useState<AppliedCoupon | null>(null);
  const [isValidatingCoupon, setIsValidatingCoupon] = useState(false);
  const [couponError, setCouponError] = useState<string | null>(null);

  const request = useRef(0);
  useEffect(() => () => { request.current++; }, []);
  const cancelCouponValidation = useCallback(() => {
    request.current++;
    setIsValidatingCoupon(false);
    setCouponError(null);
  }, []);

  const handleApplyCoupon = async (code: string) => {
    const current = ++request.current;
    setIsValidatingCoupon(true);
    setCouponError(null);
    try {
      const branchId = preferredBranchId || getCachedTerminalCredentials().branchId || undefined;
      const result = isBrowser()
        ? await posApiPost<{
            valid: boolean;
            coupon?: AppliedCoupon;
            error?: string;
          }>('pos/coupons/validate', { code, order_total: orderTotal })
        : await getBridge().branchData.validateCoupon({
            code,
            order_total: orderTotal,
            ...(branchId ? { branch_id: branchId } : {}),
          });

      if (current !== request.current) return;
      const couponPayload = (result.data ?? null) as {
        valid: boolean;
        coupon?: AppliedCoupon;
        error?: string;
      } | null;

      if (!result.success) {
        // Transport/system failure (coupon validation reasons come back as
        // success:true with valid:false). Keep the generic localized message and
        // log the raw server detail for diagnostics instead of leaking English.
        if (result.error) {
          console.warn('Coupon validation request failed:', result.error);
        }
        setCouponError(t('menu.cart.couponError', 'Failed to validate coupon'));
        return;
      }

      if (couponPayload?.valid && couponPayload?.coupon) {
        setAppliedCoupon(couponPayload.coupon);
        setCouponError(null);
        // Room coupons are only applied when the server prepares the bill.
        if (onValidated) onValidated(couponPayload.coupon);
        else toast.success(t('menu.cart.couponApplied', 'Coupon applied!'));
      } else {
        // Localize the validation reason at the source: map the server's machine
        // code (browser) or English sentence (desktop bridge) to a locale key so
        // Greek UI shows Greek instead of "Coupon not found" / "COUPON_NOT_FOUND".
        const reasonKey = resolveCouponErrorKey(couponPayload?.error);
        setCouponError(t(reasonKey, COUPON_ERROR_FALLBACKS[reasonKey]));
      }
    } catch (error) {
      if (current !== request.current) return;
      console.error('Error validating coupon:', error);
      setCouponError(t('menu.cart.couponError', 'Failed to validate coupon'));
    } finally {
      if (current === request.current) setIsValidatingCoupon(false);
    }
  };

  const handleRemoveCoupon = () => {
    cancelCouponValidation();
    setAppliedCoupon(null);
  };

  return { cancelCouponValidation, appliedCoupon, setAppliedCoupon, isValidatingCoupon, couponError, setCouponError, handleApplyCoupon, handleRemoveCoupon };
}
