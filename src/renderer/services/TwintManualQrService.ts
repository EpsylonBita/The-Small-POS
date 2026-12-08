import { hasBoughtTwint, readTwintManualQr } from '../../../../shared/payments/twint-qr';
import { getBridge } from '../../lib';
import { configuredStoreCurrency } from '../utils/store-currency';
export { configuredStoreCurrency } from '../utils/store-currency';
import { storePlugins, storeScope } from './store-acquisitions';
import { getCachedTerminalCredentials } from './terminal-credentials';

export type TwintManualConfiguration = { qrImageData: string; currency: 'CHF'; scope: string };
export const currentTwintScope = storeScope;

/**
 * Spares the payment window the question where the till has not learned that its store has TWINT.
 * The fresh read below still decides every TWINT payment.
 */
export const storeHasTwint = (): boolean => hasBoughtTwint(storePlugins() ?? [], getCachedTerminalCredentials().branchId);

/** A fresh scoped online read; nothing is cached for later payment admission. */
export async function loadTwintManualConfiguration(): Promise<TwintManualConfiguration | null> {
  const scope = currentTwintScope();
  if (!scope || navigator.onLine === false) return null;
  try {
    const settings = await getBridge().terminalConfig.getSettings();
    if (configuredStoreCurrency(settings || {}) !== 'CHF') return null;
    const response = await getBridge().adminApi.fetchFromAdmin('/api/pos/integrations', { method: 'GET' });
    const envelope = response as { success?: boolean; data?: { integrations?: unknown[] }; meta?: { source?: string; offlineFallback?: boolean } };
    // The generic POS helper discards this native marker; a cached purchase/setup
    // cannot authorize a payment after an outage or revoked branch configuration.
    if (currentTwintScope() !== scope || !envelope.success || envelope.meta?.source !== 'remote'
      || envelope.meta.offlineFallback === true) return null;
    const branchId = getCachedTerminalCredentials().branchId;
    for (const item of envelope.data?.integrations || []) {
      if (!item || typeof item !== 'object' || (item as Record<string, unknown>).branch_id !== branchId) continue;
      const configuration = readTwintManualQr(item);
      if (configuration) return { ...configuration, scope };
    }
  } catch { /* No fresh configuration means no manual payment choice. */ }
  return null;
}

export type TwintConfirmationAction = 'confirm' | 'skip';
export function twintManualMetadata(action: TwintConfirmationAction) {
  return { provider: 'twint', confirmation: 'cashier', confirmation_action: action, qr_mode: 'static_qr_manual' } as const;
}
