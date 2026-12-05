export type DriverReturnMetadata = {
  returnId: string;
  orderNumber: string;
  driver: string;
  reason: 'wrong_assignment' | 'cannot_deliver' | 'customer_unreachable' | 'other';
  returnedAt: string;
};

export function driverReturnTime(returnedAt: string): string {
  const time = new Date(returnedAt);
  if (!Number.isFinite(time.getTime())) return '';
  return new Intl.DateTimeFormat(undefined, {
    hour: '2-digit',
    minute: '2-digit',
    hourCycle: 'h23',
  }).format(time);
}
