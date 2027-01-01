import type { TFunction } from 'i18next';

export function registerRefusal(t: TFunction, result: { success: boolean; errorKey?: string; rate?: string }) {
  switch (result.errorKey) {
    case 'orderDashboard.registerCardAlreadyTaken':
    case 'orderDashboard.registerVatUnreadable':
      return t(result.errorKey);
    case 'orderDashboard.registerVatMissing':
      if (/^\d+(?:\.\d+)?$/.test(result.rate ?? '')) return t(result.errorKey, { rate: result.rate });
  }
  return t('orderDashboard.fiscalPrintFailed', { defaultValue: 'Cash register print failed' });
}
