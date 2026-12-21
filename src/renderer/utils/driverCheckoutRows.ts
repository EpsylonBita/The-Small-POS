import type { TFunction } from 'i18next';
import {
  driverCheckoutLines,
  type DriverCheckoutFigures,
  type DriverCheckoutLine,
} from '../../../../shared/reports/driver-checkout';

export interface DriverCheckoutRow extends DriverCheckoutLine {
  label: string;
  value: string;
}

function lineLabel(t: TFunction, { key, orders }: DriverCheckoutLine): string {
  switch (key) {
    case 'deliveries':
      return t('modals.staffShift.driverLines.deliveries', { count: orders ?? 0, defaultValue: '{{count}} deliveries' });
    case 'card':
      return `${t('modals.staffShift.card', 'Card')}: ${orders}`;
    case 'cash':
      return `${t('modals.staffShift.cash', 'Cash')}: ${orders}`;
    case 'twint':
      return `TWINT: ${orders}`;
    case 'other':
      return `${t('payment.methods.other', 'Other')}: ${orders}`;
    case 'cancelled':
      return `${t('modals.staffShift.driverLines.cancelled', 'Canceled/Refunded')}: ${orders}`;
    case 'opening':
      return t('modals.staffShift.driverLines.opening', 'Starting amount');
    case 'expenses':
      return t('modals.staffShift.expenses', 'Expenses');
    case 'keptTips':
      return t('modals.staffShift.driverTipsKept', 'Tips kept');
    case 'return':
      return t('modals.staffShift.amountToReturn', 'Return');
    case 'payout':
      return t('modals.staffShift.drawerPayout', 'Drawer payout');
    case 'actualReturned':
      return t('modals.staffShift.driverLines.actualReturned', 'Actual returned');
    case 'variance':
      return t('modals.staffShift.driverLines.variance', 'Variance');
  }
}

/** The lines of a driver's checkout slip in this till's words, for the checkout screen and the Z. */
export function driverCheckoutRows(
  t: TFunction,
  figures: DriverCheckoutFigures,
  formatMoney: (amount: number) => string,
): DriverCheckoutRow[] {
  return driverCheckoutLines(figures).map((line) => ({
    ...line,
    label: lineLabel(t, line),
    // The variance shows which way it goes: "+" over, "-" short.
    value: `${line.key === 'variance' && line.cents > 0 ? '+' : ''}${formatMoney(line.cents / 100)}`,
  }));
}
