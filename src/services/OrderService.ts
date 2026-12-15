import { isOrderOpenNoticeRefusal, orderNoticeRefusalCode } from '../lib/order-open-notice';
import i18n from '../lib/i18n';
import { getStoreCurrency } from '../renderer/utils/store-currency';
import { freezeRoomChargeCurrency, recordedFolioCurrency } from '../renderer/utils/folio-currency';
// OrderService for POS system - API integration with admin dashboard
import { Order, OrderStatus } from '../shared/types/orders';
import { mapStatusForSupabase, mapStatusForPOS } from '../shared/types/order-status';
import { environment, getApiUrl } from '../config/environment';
import { debugLogger } from '../shared/utils/debug-logger';
import { ErrorFactory } from '../shared/utils/error-handler';
import {
  hasValidSyncedPosMenuItemId,
  normalizePosOrderItems,
} from '../shared/utils/pos-order-items';
import { isBrowser } from '../lib/platform-detect';
import { getBridge } from '../lib';
import {
  extractPaymentIntegrityPayload,
  formatPaymentIntegrityError,
} from '../lib/payment-integrity';
import {
  getCachedTerminalCredentials,
  refreshTerminalCredentialCache,
  updateTerminalCredentialCache,
} from '../renderer/services/terminal-credentials';
import { getSyncQueueBridge } from '../renderer/services/SyncQueueBridge';
import { buildOrderServiceTableMetadata } from '../renderer/utils/tableOrderFlow';
import { resolvePersistedCustomerId } from '../renderer/utils/persisted-customer-id';
import { toValidLatLng } from '../renderer/utils/coordinates';

// Utility functions - now using centralized debug logger

const normalizeOptionalText = (value: unknown): string | undefined => {
  if (typeof value !== 'string') {
    return undefined;
  }

  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
};

const normalizeDriverFields = <T extends Record<string, unknown>>(order: T): T => {
  const driverId = normalizeOptionalText(order.driverId) || normalizeOptionalText(order.driver_id);
  const driverName = normalizeOptionalText(order.driverName) || normalizeOptionalText(order.driver_name);

  return {
    ...order,
    ...(driverId ? { driverId, driver_id: driverId } : {}),
    ...(driverName ? { driverName, driver_name: driverName } : {}),
  };
};

const TWINT_REFUSAL_CODE = /\bTWINT_[A-Z_]+\b/;

/**
 * A cashier-confirmed TWINT checkout that native did not save (fix review
 * 06/10/2026). The customer already paid: the only safe recorder is the native
 * receipt journal, so this is final. It never becomes an offline retry save or
 * an Admin API create, which would write the order and its TWINT row without
 * the journal, the Z blocker or the recovery.
 */
const twintCheckoutFailure = (
  message: string,
  details: { errorCode?: unknown; shopStickerSelected?: boolean; manualReceiptRetained?: unknown; unsavedPayment?: unknown } = {},
): Error => {
  const code =
    typeof details.errorCode === 'string' && details.errorCode.trim()
      ? details.errorCode.trim()
      : message.match(TWINT_REFUSAL_CODE)?.[0] ?? 'TWINT_RECEIPT_NOT_SAVED';
  return Object.assign(ErrorFactory.system(message), {
    code,
    errorCode: code,
    retryable: false,
    twintReceipt: true,
    manualReceiptConfirmed: details.shopStickerSelected !== true,
    ...(details.shopStickerSelected ? { shopStickerSelected: true } : {}),
    manualReceiptRetained:
      typeof details.manualReceiptRetained === 'boolean' ? details.manualReceiptRetained : null,
    orderPersisted: false,
    unsavedPayment: details.unsavedPayment,
  });
};

const currencyAdmissionError = (error: unknown): Error | null => {
  const message = error instanceof Error ? error.message : typeof error === 'string' ? error : JSON.stringify(error);
  const code = message?.match(/(?:STORE|SHIFT|ORDER|FOLIO|OPERATING)_CURRENCY_(?:UNAVAILABLE|MISMATCH|BRANCH_MISMATCH)|FOLIO_ROOM_MISMATCH/)?.[0];
  if (!code) return null;
  const key = code.startsWith('SHIFT_') ? 'shiftCurrency' : 'storeCurrency';
  return Object.assign(new Error(`${i18n.t(`guestBilling.errors.${key}`)} (${code})`), { code, retryable: false, currencyAdmission: true });
};

export class OrderService {
  private static instance: OrderService;
  private cachedOrganizationId: string | null = null;

  public static getInstance(): OrderService {
    if (!OrderService.instance) {
      OrderService.instance = new OrderService();
    }
    return OrderService.instance;
  }

  private getBridge() {
    if (typeof window === 'undefined') {
      return null;
    }
    try {
      return getBridge();
    } catch {
      return null;
    }
  }

  private allowAdminApiFallback(): boolean {
    return isBrowser();
  }

  /**
   * Resolve organization_id using multiple fallback sources.
   * Priority: cache -> typed bridge.
   */
  private async getOrganizationId(): Promise<string | null> {
    // 1. Use in-memory cache if available
    if (this.cachedOrganizationId) {
      return this.cachedOrganizationId;
    }

    // 2. Try typed bridge
    const bridge = this.getBridge();
    if (!bridge) {
      return null;
    }

    try {
      const orgId = await bridge.terminalConfig.getOrganizationId();
      if (orgId) {
        this.cachedOrganizationId = orgId;
        return orgId;
      }
    } catch {
      // Ignore - try next method
    }

    try {
      const settingsOrgId = await bridge.terminalConfig.getSetting('terminal', 'organization_id');
      const orgId = (settingsOrgId || '').toString().trim();
      if (orgId) {
        this.cachedOrganizationId = orgId;
        return orgId;
      }
    } catch (error) {
      console.warn('[OrderService] Failed to get organization_id from terminal settings:', error);
    }

    return null;
  }

  // Cache for credentials fetched from IPC
  private cachedTerminalId: string | null = null;
  private cachedApiKey: string | null = null;

  /**
   * Get credentials from in-memory cache, then refresh from main process if needed.
   */
  private async getCredentials(): Promise<{ terminalId: string; apiKey: string }> {
    const cached = getCachedTerminalCredentials();

    // 1. Start with in-memory credential cache
    let terminalId = cached.terminalId || '';
    let apiKey = cached.apiKey || '';

    // 2. If cache is empty, use service cache
    if (!terminalId && this.cachedTerminalId) terminalId = this.cachedTerminalId;
    if (!apiKey && this.cachedApiKey) apiKey = this.cachedApiKey;

    // 3. If still empty, refresh from main process via IPC
    if (!terminalId || !apiKey) {
      try {
        const refreshed = await refreshTerminalCredentialCache();
        const ipcTerminalId = refreshed.terminalId || '';
        const ipcApiKey = refreshed.apiKey || '';

        if (ipcTerminalId && !terminalId) {
          terminalId = ipcTerminalId;
          this.cachedTerminalId = ipcTerminalId;
        }
        if (ipcApiKey && !apiKey) {
          apiKey = ipcApiKey;
          this.cachedApiKey = ipcApiKey;
          updateTerminalCredentialCache({ apiKey: ipcApiKey });
        }
      } catch (err) {
        console.warn('[OrderService] Failed to fetch credentials from IPC:', err);
      }
    }

    // 4. Final fallback for terminal id only; API key must come from paired terminal config
    if (!terminalId) terminalId = environment.TERMINAL_ID || 'terminal-001';

    return { terminalId, apiKey };
  }

  private buildHeadersSync(): Record<string, string> {
    const cachedCredentials = getCachedTerminalCredentials()
    const terminalId = cachedCredentials.terminalId || this.cachedTerminalId || environment.TERMINAL_ID || 'terminal-001'
    const cached = getCachedTerminalCredentials()
    const apiKey = cached.apiKey || this.cachedApiKey || ''
    const headers: Record<string, string> = {
      'Content-Type': 'application/json',
      'Accept': 'application/json',
      // Help CORS allow-list on admin API
      'Origin': environment.ADMIN_DASHBOARD_URL
    }
    if (terminalId) headers['x-terminal-id'] = terminalId
    if (apiKey) headers['x-pos-api-key'] = apiKey

    // Debug logging
    if (!apiKey) {
      console.warn('[OrderService] ⚠️ POS API Key is MISSING! Requests will likely fail (401). Check Terminal Settings.');
    }
    console.log('[OrderService] Building headers:', {
      terminalId: terminalId || 'MISSING',
      apiKeyPresent: !!apiKey,
      hasPosApiKeyHeader: !!headers['x-pos-api-key']
    })

    return headers
  }

  private async buildHeaders(): Promise<Record<string, string>> {
    const { terminalId, apiKey } = await this.getCredentials();

    const headers: Record<string, string> = {
      'Content-Type': 'application/json',
      'Accept': 'application/json',
      // Help CORS allow-list on admin API
      'Origin': environment.ADMIN_DASHBOARD_URL
    }
    if (terminalId) headers['x-terminal-id'] = terminalId
    if (apiKey) headers['x-pos-api-key'] = apiKey

    // Debug logging
    if (!apiKey) {
      console.warn('[OrderService] ⚠️ POS API Key is MISSING! Requests will likely fail (401). Check Terminal Settings.');
    }
    console.log('[OrderService] Building headers:', {
      terminalId: terminalId || 'MISSING',
      apiKeyPresent: !!apiKey,
      hasPosApiKeyHeader: !!headers['x-pos-api-key']
    })

    return headers
  }

  private normalizeOrdersForUi(orders: Record<string, unknown>[]): Order[] {
    return orders.map((order) =>
      normalizeDriverFields({
        ...order,
        status: order?.status ? mapStatusForPOS(order.status as any) : order?.status,
      })
    ) as Order[];
  }

  private extractOrderRecords(raw: unknown): Record<string, unknown>[] {
    if (Array.isArray(raw)) {
      return raw as Record<string, unknown>[];
    }

    const candidate = raw as Record<string, unknown> | null | undefined;
    if (!candidate || typeof candidate !== 'object') {
      return [];
    }

    if (Array.isArray(candidate.orders)) {
      return candidate.orders as Record<string, unknown>[];
    }
    if (Array.isArray(candidate.data)) {
      return candidate.data as Record<string, unknown>[];
    }

    const data = candidate.data as Record<string, unknown> | null | undefined;
    if (data && typeof data === 'object' && Array.isArray(data.orders)) {
      return data.orders as Record<string, unknown>[];
    }

    return [];
  }

  private shouldQueueOrderCreate(error: unknown): boolean {
    if (typeof navigator !== 'undefined' && navigator.onLine === false) {
      return true;
    }

    const message =
      error instanceof Error ? error.message.toLowerCase() : String(error || '').toLowerCase();
    const posError = error as { type?: string; retryable?: boolean } | undefined;

    return (
      posError?.type === 'network' ||
      posError?.retryable === true ||
      message.includes('network') ||
      message.includes('timeout') ||
      message.includes('aborterror') ||
      message.includes('failed to fetch')
    );
  }

  private buildQueuedOrderSnapshot(params: {
    orderData: Partial<Order>;
    queuedOrderId: string;
    orderType: string;
    paymentStatus: string;
    branchId: string | null;
    organizationId: string | null;
    requestId: string;
  }): Order {
    const {
      orderData,
      queuedOrderId,
      orderType,
      paymentStatus,
      branchId,
      organizationId,
      requestId,
    } = params;
    const now = new Date().toISOString();
    const generatedOrderNumber = `OFF-${Date.now().toString(36).toUpperCase()}`;
    const status = mapStatusForPOS((orderData.status || 'pending') as any) as Order['status'];
    const orderNumber =
      (orderData.orderNumber as string | undefined) ||
      orderData.order_number ||
      generatedOrderNumber;
    const tableMetadata = buildOrderServiceTableMetadata(orderData as any);

    return {
      ...(orderData as Order),
      id: queuedOrderId,
      status,
      orderType: (orderData.orderType ?? orderData.order_type ?? orderType) as any,
      order_type: (orderData.order_type ?? orderData.orderType ?? orderType) as any,
      orderNumber,
      order_number: orderNumber,
      totalAmount: (orderData.totalAmount ?? orderData.total_amount ?? 0) as number,
      total_amount: (orderData.total_amount ?? orderData.totalAmount ?? 0) as number,
      paymentStatus: (orderData.paymentStatus ?? orderData.payment_status ?? paymentStatus) as any,
      payment_status: (orderData.payment_status ?? orderData.paymentStatus ?? paymentStatus) as any,
      createdAt: now,
      created_at: now,
      updatedAt: now,
      updated_at: now,
      clientRequestId: requestId as any,
      client_request_id: requestId,
      clientOrderId: requestId as any,
      client_order_id: requestId,
      branch_id: branchId || (orderData as any).branch_id || undefined,
      organization_id: organizationId || (orderData as any).organization_id || undefined,
      ...tableMetadata,
      sync_status: 'pending' as any,
      syncStatus: 'pending' as any,
      savedForRetry: true as any,
    } as Order;
  }

  private async enqueueParityOrderCreate(params: {
    apiPayload: Record<string, unknown>;
    orderData: Partial<Order>;
    requestId: string;
    orderType: string;
    paymentStatus: string;
    branchId: string | null;
    organizationId: string | null;
  }): Promise<Order> {
    const {
      apiPayload,
      orderData,
      requestId,
      orderType,
      paymentStatus,
      branchId,
      organizationId,
    } = params;
    const queuedOrderId = globalThis.crypto?.randomUUID?.() ?? `queued-${Date.now()}`;
    const queuePayload = {
      ...apiPayload,
      id: queuedOrderId,
      client_request_id: requestId,
      status: (orderData.status || 'pending') as string,
    };

    await getSyncQueueBridge().enqueue({
      tableName: 'orders',
      recordId: queuedOrderId,
      operation: 'INSERT',
      data: JSON.stringify(queuePayload),
      organizationId: organizationId || 'pending-org',
      priority:
        paymentStatus === 'paid' || paymentStatus === 'partially_paid' ? 1 : 0,
      moduleType: 'orders',
      conflictStrategy: 'server-wins',
      version: 1,
    });

    return this.buildQueuedOrderSnapshot({
      orderData,
      queuedOrderId,
      orderType,
      paymentStatus,
      branchId,
      organizationId,
      requestId,
    });
  }

  private async persistOrderForRetry(params: {
    normalizedPayload: Record<string, unknown>;
    requestId: string;
  }): Promise<Order> {
    const bridge = this.getBridge();
    if (!bridge) {
      throw ErrorFactory.system('Retry save requires native bridge access');
    }

    const resp: any = await bridge.orders.saveForRetry(params.normalizedPayload as any);
    const orderId =
      resp?.orderId ||
      resp?.data?.orderId ||
      resp?.order?.id;

    if (!resp?.success || !orderId) {
      const retryError = resp?.error || 'Retry save returned unexpected response';
      throw ErrorFactory.system(typeof retryError === 'string' ? retryError : JSON.stringify(retryError));
    }

    try {
      const createdResult: any = await bridge.orders.getById(orderId);
      const created = createdResult?.data ?? createdResult;
      if (created) {
        return {
          ...(created as Order),
          clientRequestId: params.requestId as any,
          client_request_id: params.requestId as any,
          clientOrderId: params.requestId as any,
          client_order_id: params.requestId as any,
          savedForRetry: true as any,
        } as Order;
      }
    } catch (error) {
      debugLogger.warn('Retry save succeeded but follow-up local fetch failed', error, 'OrderService');
    }

    return {
      id: orderId,
      orderNumber: params.requestId,
      status: 'pending',
      items: [],
      total_amount: 0,
      totalAmount: 0,
      orderType: 'pickup',
      created_at: new Date().toISOString(),
      createdAt: new Date().toISOString(),
      updated_at: new Date().toISOString(),
      updatedAt: new Date().toISOString(),
      clientRequestId: params.requestId as any,
      client_request_id: params.requestId,
      clientOrderId: params.requestId as any,
      client_order_id: params.requestId,
      savedForRetry: true as any,
    } as Order;
  }

  // Fetch orders - prefer local (IPC) first, fallback to Admin API
  async fetchOrders(): Promise<Order[]> {
    try {
      // 1) Try local-first via typed bridge (renderer -> main -> SQLite)
      const bridge = this.getBridge();
      if (bridge) {
        try {
          const result: any = await bridge.orders.getAll();
          // Handle response format: { success: true, data: [...] } or direct array
          const orders = result?.data ?? result;
          if (Array.isArray(orders)) {
            const normalized = this.normalizeOrdersForUi(orders as Record<string, unknown>[]);
            debugLogger.info(
              `Fetched ${normalized.length} orders via bridge (local DB)`,
              undefined,
              'OrderService',
            );
            return normalized;
          }
          // Bridge returned non-array
          if (!this.allowAdminApiFallback()) {
            throw ErrorFactory.system('Bridge fetchOrders returned unexpected response');
          }
        } catch (ipcErr) {
          if (!this.allowAdminApiFallback()) {
            const errMsg = (ipcErr as any)?.message || String(ipcErr);
            debugLogger.error('Native bridge fetchOrders failed', ipcErr, 'OrderService');
            throw ErrorFactory.system(errMsg);
          }
          debugLogger.warn('Bridge fetchOrders failed, falling back to Admin API', ipcErr, 'OrderService');
        }
      }

      // 2) Fallback to Admin Dashboard API (ensures Admin /orders stays in sync through Supabase)
      const headers = await this.buildHeaders();
      const organizationId = await this.getOrganizationId();

      // Build URL with organization_id query parameter
      let url = getApiUrl('/pos/orders');
      if (organizationId) {
        url += `?organization_id=${encodeURIComponent(organizationId)}`;
      }

      const abortController = new AbortController();
      const fetchTimer = setTimeout(() => abortController.abort(), 10000);
      let response: Response;
      try {
        response = await fetch(url, { method: 'GET', headers, signal: abortController.signal });
      } finally {
        clearTimeout(fetchTimer);
      }
      if (!response.ok) {
        if (response.status === 401 || response.status === 403) {
          console.error('[OrderService] ❌ 401 Unauthorized. Credentials rejected.');
          throw ErrorFactory.authentication('POS authentication failed: Check Terminal ID and API Key in Settings.');
        }
        throw new Error(`HTTP error! status: ${response.status}`);
      }
      const result = await response.json();
      const orders = this.normalizeOrdersForUi(this.extractOrderRecords(result));
      debugLogger.info(`Fetched ${orders.length} orders from Admin API`, undefined, 'OrderService');
      return orders;
    } catch (error) {
      const posError = ErrorFactory.network('Failed to fetch orders');
      debugLogger.error('Failed to fetch orders', error, 'OrderService');
      throw posError;
    }
  }

  // Update order status - local-first via IPC, fallback to Admin API
  async updateOrderStatus(
    orderId: string,
    status: OrderStatus,
    options?: { cancellationReason?: string; cancelledAt?: string },
  ): Promise<void> {
    // Only meaningful when status === 'cancelled'. The store layer already
    // gates this — but we re-check here so a stray reason on a non-cancel
    // transition is silently dropped.
    const cancellationReason =
      status === 'cancelled' && options?.cancellationReason
        ? options.cancellationReason.trim() || undefined
        : undefined;
    const cancelledAt =
      status === 'cancelled'
        ? options?.cancelledAt || new Date().toISOString()
        : undefined;
    console.log('[RENDERER OrderService] 🔄 updateOrderStatus called', { orderId, status, hasReason: Boolean(cancellationReason), timestamp: new Date().toISOString() });
    try {
      // 1) Try local-first via IPC
      const bridge = this.getBridge();
      if (bridge) {
        try {
          console.log('[RENDERER OrderService] 📤 Invoking bridge orders.updateStatus', { orderId, status, hasReason: Boolean(cancellationReason) });
          const resp: any = await bridge.orders.updateStatus(orderId, status, {
            cancellationReason,
            cancelledAt,
          });
          console.log('[RENDERER OrderService] 📥 Bridge response received', { resp, orderId, status });
          if (resp && resp.success) {
            debugLogger.info(`Order status updated locally via bridge`, { orderId, status }, 'OrderService');
            console.log('[RENDERER OrderService] ✅ Bridge update successful, returning');
            return;
          }
          if (isOrderOpenNoticeRefusal(resp)) throw new Error(orderNoticeRefusalCode(resp));
          // Bridge returned a non-success response
          const paymentIntegrityPayload = extractPaymentIntegrityPayload(resp);
          const ipcError = formatPaymentIntegrityError(
            resp,
            resp?.error || 'Bridge updateStatus returned unexpected response',
          );
          if (paymentIntegrityPayload) {
            const paymentBlockerError = new Error(
              typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError),
            );
            (paymentBlockerError as any).paymentIntegrityPayload =
              paymentIntegrityPayload;
            throw paymentBlockerError;
          }
          if (!this.allowAdminApiFallback()) {
            throw ErrorFactory.system(typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError));
          }
          console.warn('[RENDERER OrderService] ⚠️ Bridge returned error:', ipcError);
          debugLogger.warn('Bridge update-status returned error; will try Admin API', ipcError, 'OrderService');
        } catch (ipcErr) {
          if (isOrderOpenNoticeRefusal(ipcErr)) throw new Error(orderNoticeRefusalCode(ipcErr));
          const paymentIntegrityPayload =
            ((ipcErr as any)?.paymentIntegrityPayload as
              | ReturnType<typeof extractPaymentIntegrityPayload>
              | undefined) ||
            extractPaymentIntegrityPayload((ipcErr as any)?.details) ||
            extractPaymentIntegrityPayload((ipcErr as any)?.cause) ||
            extractPaymentIntegrityPayload((ipcErr as any)?.message) ||
            extractPaymentIntegrityPayload(ipcErr);
          if (paymentIntegrityPayload) {
            const paymentBlockerError = new Error(
              formatPaymentIntegrityError(
                ipcErr,
                (ipcErr as any)?.message ||
                  "Order status update blocked by unsettled payment",
              ),
            );
            (paymentBlockerError as any).paymentIntegrityPayload =
              paymentIntegrityPayload;
            throw paymentBlockerError;
          }
          if (!this.allowAdminApiFallback()) {
            const errMsg = (ipcErr as any)?.message || String(ipcErr);
            debugLogger.error('Native bridge updateOrderStatus failed', ipcErr, 'OrderService');
            throw ErrorFactory.system(errMsg);
          }
          console.error('[RENDERER OrderService] ❌ Bridge call threw error:', ipcErr);
          debugLogger.warn('Bridge update-status failed; will try Admin API', ipcErr, 'OrderService');
        }
      }

      // 2) Fallback to Admin API (propagates to Supabase and back via realtime)
      const headers = await this.buildHeaders();
      // Resolve a server-recognizable identifier: prefer Supabase ID, then order_number, else best-effort
      let idToSend: string = orderId;
      if (bridge) {
        try {
          const orderResult: any = await bridge.orders.getById(orderId);
          const order = orderResult?.data ?? orderResult;
          if (order) {
            // Prefer Supabase ID; otherwise send order_number (server resolves UUID/order_number/client_order_id)
            idToSend = order.supabase_id || order.supabaseId || order.order_number || order.orderNumber || orderId;
          }
        } catch (_) {
          // ignore - continue with heuristics
        }
      }
      // Heuristic: if it looks like a UUID or an order_number (ORD-...), send as-is; otherwise server will also try client_order_id
      const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
      // If it's not a UUID and doesn't look like our POS order_number, leave as-is; server also tries client_order_id.
      debugLogger.info('Updating order via Admin API', { originalId: orderId, idSent: idToSend, status }, 'OrderService');
      const supaStatus = mapStatusForSupabase(status as any);

      // Include organization_id in request body
      const organizationId = await this.getOrganizationId();
      const requestBody: any = { id: idToSend, status: supaStatus };
      if (organizationId) {
        requestBody.organization_id = organizationId;
      }
      if (cancellationReason) {
        requestBody.cancellation_reason = cancellationReason;
        requestBody.cancellationReason = cancellationReason;
      }
      if (cancelledAt) {
        requestBody.cancelled_at = cancelledAt;
      }

      const abortController = new AbortController();
      const fetchTimer = setTimeout(() => abortController.abort(), 10000);
      let response: Response;
      try {
        response = await fetch(getApiUrl('/pos/orders'), {
          method: 'PATCH',
          headers,
          body: JSON.stringify(requestBody),
          signal: abortController.signal,
        });
      } finally {
        clearTimeout(fetchTimer);
      }

      if (!response.ok) {
        let bodyText = ''
        let bodyJson: any = null
        try {
          bodyText = await response.text()
          try { bodyJson = JSON.parse(bodyText) } catch { }
        } catch { }

        const paymentIntegrityPayload = extractPaymentIntegrityPayload(bodyJson)
        if (paymentIntegrityPayload) {
          const paymentBlockerError = new Error(
            formatPaymentIntegrityError(
              bodyJson,
              bodyJson?.error || 'Order status update blocked by unsettled payment',
            ),
          )
          ;(paymentBlockerError as any).paymentIntegrityPayload =
            paymentIntegrityPayload
          throw paymentBlockerError
        }

        const details = bodyJson || bodyText || null
        const statusCode = response.status
        if (statusCode === 400) {
          const message = (bodyJson?.error || 'Validation failed') + (bodyJson?.details ? `: ${JSON.stringify(bodyJson.details)}` : '')
          throw ErrorFactory.validation(message)
        }
        if (statusCode === 401 || statusCode === 403) {
          throw ErrorFactory.authentication('POS authentication failed: check terminal ID and API key')
        }
        if (statusCode === 404) {
          throw ErrorFactory.businessLogic('Order not found or not accessible for this terminal', { details })
        }
        if (statusCode === 429) {
          throw ErrorFactory.system('Rate limit reached. Please wait a moment and try again.')
        }
        throw ErrorFactory.network(`Request failed with status ${statusCode}`)
      }
    } catch (error) {
      debugLogger.error('Failed to update order status', error, 'OrderService');
      throw error;
    }
  }

  // Lightweight connectivity check to Admin POS API
  async testConnection(): Promise<{ ok: boolean; status: number; message?: string }> {
    try {
      const bridge = this.getBridge();
      if (bridge && !this.allowAdminApiFallback()) {
        const result = await bridge.adminApi.fetchFromAdmin('/api/pos/orders?limit=1', {
          method: 'GET',
          headers: {
            Accept: 'application/json',
          },
        });

        if (result?.success) {
          return { ok: true, status: result.status || 200 };
        }

        return {
          ok: false,
          status: result?.status || 0,
          message: result?.error || 'Non-OK response',
        };
      }

      const headers = await this.buildHeaders();
      const url = getApiUrl('/pos/orders?limit=1')
      const response = await fetch(url, { method: 'GET', headers })
      if (response.ok) return { ok: true, status: response.status }

      let msg = ''
      try { msg = await response.text() } catch { }
      return { ok: false, status: response.status, message: msg || 'Non-OK response' }
    } catch (e: any) {
      return { ok: false, status: 0, message: e?.message || 'Network error' }
    }
  }

  // Create new order - local-first via IPC, fallback to Admin API
  async createOrder(orderData: Partial<Order>): Promise<Order> {
    let queuedFallbackContext:
      | {
          apiPayload: Record<string, unknown>;
          normalizedPayload: Record<string, unknown>;
          requestId: string;
          orderType: string;
          paymentStatus: string;
          branchId: string | null;
          organizationId: string | null;
        }
      | null = null;

    try {
      const uuidRegex = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i
      const requestId =
        (orderData as any).clientRequestId ||
        (orderData as any).client_request_id ||
        (globalThis.crypto?.randomUUID?.() ??
          `req-${Date.now()}-${Math.random().toString(16).slice(2)}`)

      const rawItems = orderData.items || []
      const normalizedItems = normalizePosOrderItems(rawItems)
      const hasInvalidMenuItem = normalizedItems.some((item: any) => {
        if (!hasValidSyncedPosMenuItemId(item)) {
          return true
        }
        const menuItemId = item?.menu_item_id
        return (
          typeof menuItemId === 'string' &&
          menuItemId.trim().length > 0 &&
          !uuidRegex.test(menuItemId.trim())
        )
      })
      if (hasInvalidMenuItem) {
        throw ErrorFactory.validation(
          'Cannot create order: one or more cart items are not synced menu items (invalid menu_item_id).'
        )
      }

      const orderDataAny = orderData as any;
      const deliveryPoint = toValidLatLng(undefined,
        orderDataAny.deliveryLatitude ?? orderDataAny.delivery_latitude,
        orderDataAny.deliveryLongitude ?? orderDataAny.delivery_longitude);
      const deliveryAddressId = resolvePersistedCustomerId(orderDataAny.deliveryAddressId, orderDataAny.delivery_address_id);
      const deliveryFingerprint = normalizeOptionalText(orderDataAny.deliveryAddressFingerprint ?? orderDataAny.delivery_address_fingerprint) ?? null;
      const deliveryZoneId = normalizeOptionalText(orderDataAny.deliveryZoneId ?? orderDataAny.delivery_zone_id) ?? null;
      const normalizeText = (value: unknown): string | null => {
        if (typeof value !== 'string') return null;
        const trimmed = value.trim();
        return trimmed.length > 0 ? trimmed : null;
      };
      const splitPackedDeliveryAddress = (raw: string | null): {
        street: string | null;
        city: string | null;
        postalCode: string | null;
        floor: string | null;
      } => {
        if (!raw) {
          return { street: null, city: null, postalCode: null, floor: null };
        }

        const segments = raw
          .split(/[\n|,]+/)
          .map((entry) => entry.trim())
          .filter(Boolean);
        const street = segments[0] || raw.trim() || null;
        let city: string | null = null;
        let postalCode: string | null = null;
        let floor: string | null = null;

        const inferPostal = (value: string): string | null => {
          const compact = value.replace(/\s+/g, '');
          const full = compact.match(/\b\d{5}\b/);
          if (full) return full[0];
          const split = value.match(/\b(\d{3})\s*(\d{2})\b/);
          return split ? `${split[1]}${split[2]}` : null;
        };
        const inferFloor = (value: string): string | null => {
          const match = value.match(/(?:floor|όροφος|οροφος|όρ\.?)\s*:?\s*(\d+)/i);
          return match?.[1] || null;
        };
        const inferCity = (value: string): string | null => {
          if (/(?:floor|όροφος|οροφος|όρ\.?)/i.test(value)) return null;
          const cleaned = value
            .replace(/\d+/g, ' ')
            .replace(/[,:;|_-]/g, ' ')
            .replace(/\s+/g, ' ')
            .trim();
          return cleaned.length > 0 ? cleaned : null;
        };

        for (const segment of segments.slice(1)) {
          if (!postalCode) postalCode = inferPostal(segment);
          if (!floor) floor = inferFloor(segment);
          if (!city) city = inferCity(segment);
        }

        return { street, city, postalCode, floor };
      };

      const rawDeliveryAddress =
        normalizeText(orderDataAny.delivery_address) ||
        normalizeText(orderDataAny.deliveryAddress) ||
        (typeof orderDataAny.address === 'string'
          ? normalizeText(orderDataAny.address)
          : normalizeText(
            orderDataAny.address?.street_address ||
            orderDataAny.address?.street ||
            orderDataAny.address?.address
          ));
      const packedDelivery = splitPackedDeliveryAddress(rawDeliveryAddress);
      const normalizedDeliveryAddress = packedDelivery.street;
      const normalizedDeliveryCity =
        normalizeText(orderDataAny.delivery_city) ||
        normalizeText(orderDataAny.deliveryCity) ||
        normalizeText(orderDataAny.address?.city) ||
        packedDelivery.city;
      const normalizedDeliveryPostalCode =
        normalizeText(orderDataAny.delivery_postal_code) ||
        normalizeText(orderDataAny.deliveryPostalCode) ||
        normalizeText(orderDataAny.address?.postal_code) ||
        normalizeText(orderDataAny.address?.postalCode) ||
        packedDelivery.postalCode;
      const normalizedDeliveryFloor =
        normalizeText(orderDataAny.delivery_floor) ||
        normalizeText(orderDataAny.deliveryFloor) ||
        normalizeText(orderDataAny.address?.floor_number) ||
        normalizeText(orderDataAny.address?.floor) ||
        packedDelivery.floor;
      const normalizedDeliveryNotes =
        normalizeText(orderDataAny.delivery_notes) ||
        normalizeText(orderDataAny.deliveryNotes) ||
        normalizeText(orderDataAny.address?.delivery_notes) ||
        normalizeText(orderDataAny.address?.notes) ||
        null;
      const normalizedNameOnRinger =
        normalizeText(orderDataAny.name_on_ringer) ||
        normalizeText(orderDataAny.nameOnRinger) ||
        normalizeText(orderDataAny.address?.name_on_ringer) ||
        normalizeText(orderDataAny.address?.nameOnRinger) ||
        null;

      // Normalize incoming orderData for main process expectations
      // NOTE: For delivery orders, if deliveryAddress is missing, the backend will attempt
      // to resolve the address from the customer record using customerId. Ensure that:
      // 1. Delivery orders with persisted customers always pass customerId
      // 2. Delivery orders without persisted customers always pass a non-empty deliveryAddress
      const initialPayment =
        (orderData as any).initialPayment ??
        (orderData as any).initial_payment ??
        undefined;
      const normalizedInitialPaymentMethod =
        typeof initialPayment?.payment_method === "string" &&
        initialPayment.payment_method.trim().length > 0
          ? initialPayment.payment_method.trim().toLowerCase()
          : typeof initialPayment?.method === "string" &&
              initialPayment.method.trim().length > 0
            ? initialPayment.method.trim().toLowerCase()
            : typeof initialPayment?.paymentMethod === "string" &&
                initialPayment.paymentMethod.trim().length > 0
              ? initialPayment.paymentMethod.trim().toLowerCase()
              : undefined;
      const normalizedInitialPayment =
        initialPayment &&
        Number(initialPayment.amount || 0) > 0 &&
        typeof normalizedInitialPaymentMethod === "string" &&
        normalizedInitialPaymentMethod.length > 0
          ? {
              ...initialPayment,
              amount: Number(initialPayment.amount),
              method: normalizedInitialPaymentMethod,
              payment_method: normalizedInitialPaymentMethod,
            }
          : undefined;

      const persistedCustomerId = resolvePersistedCustomerId(
        (orderData as any).customerId,
        orderData.customer_id,
      );
      const tableMetadata = buildOrderServiceTableMetadata(orderData as any);
      const normalizedRoomId =
        normalizeText(orderDataAny.room_id) ||
        normalizeText(orderDataAny.roomId) ||
        null;

      const roomChargeCurrency = (normalizedInitialPaymentMethod ?? orderDataAny.payment_method ?? orderDataAny.paymentMethod) === 'room_charge'
        ? freezeRoomChargeCurrency({
          metadata: orderDataAny.ghost_metadata ?? orderDataAny.ghostMetadata,
          currency: initialPayment?.currency ?? orderDataAny.currency,
          // Native deduplicates a retained checkout before applying NEW-order
          // currency admission. Preserve its original proposed unit for that
          // lookup; a fresh mismatch still fails at the native boundary.
          storeCurrency: this.getBridge()
            ? recordedFolioCurrency(initialPayment?.currency ?? orderDataAny.currency) ?? getStoreCurrency()
            : getStoreCurrency(),
          roomId: normalizedRoomId,
          folioId: normalizeText(orderDataAny.folio_id) || normalizeText(orderDataAny.folioId) || null,
        }) : null;

      const frozenOrderCurrency = roomChargeCurrency?.currency ?? orderDataAny.currency ?? normalizedInitialPayment?.currency ?? getStoreCurrency();
      const normalized: any = {
        // Include customerId for backend address fallback resolution
        customerId: persistedCustomerId,
        customer_id: persistedCustomerId,
        clientOrderId: requestId,
        client_order_id: requestId,
        customerName: (orderData as any).customerName ?? orderData.customer_name,
        customerPhone: orderData.customerPhone ?? orderData.customer_phone,
        customerEmail: (orderData as any).customerEmail ?? orderData.customer_email,
        items: normalizedItems,
        totalAmount: (orderData.totalAmount ?? orderData.total_amount) as number,
        clientRequestId: requestId,
        client_request_id: requestId,
        // Discount and fee fields
        subtotal: (orderData as any).subtotal ?? (orderData as any).total ?? null,
        discountAmount: (orderData as any).discountAmount ?? (orderData as any).discount_amount ?? 0,
        discountPercentage: (orderData as any).discountPercentage ?? (orderData as any).discount_percentage ?? 0,
        manualDiscountMode: (orderData as any).manualDiscountMode ?? (orderData as any).manual_discount_mode ?? null,
        manualDiscountValue: (orderData as any).manualDiscountValue ?? (orderData as any).manual_discount_value ?? null,
        coupon_id: (orderData as any).coupon_id ?? (orderData as any).couponId ?? null,
        coupon_code: (orderData as any).coupon_code ?? (orderData as any).couponCode ?? null,
        coupon_discount_amount:
          (orderData as any).coupon_discount_amount ?? (orderData as any).couponDiscountAmount ?? 0,
        deliveryFee: (orderData as any).deliveryFee ?? (orderData as any).delivery_fee ?? 0,
        tipAmount: orderDataAny.tipAmount ?? orderDataAny.tip_amount ?? 0,
        tip_amount: orderDataAny.tip_amount ?? orderDataAny.tipAmount ?? 0,
        is_ghost: (orderData as any).is_ghost ?? (orderData as any).isGhost ?? false,
        skipAutoPrint: orderDataAny.skipAutoPrint ?? orderDataAny.skip_auto_print ?? false,
        skip_auto_print: orderDataAny.skip_auto_print ?? orderDataAny.skipAutoPrint ?? false,
        ghost_source: (orderData as any).ghost_source ?? (orderData as any).ghostSource ?? null,
        currency: frozenOrderCurrency,
        ghost_metadata: roomChargeCurrency?.metadata ??
          (orderData as any).ghost_metadata ?? (orderData as any).ghostMetadata ?? null,
        status: orderData.status,
        orderType: (orderData.orderType ?? orderData.order_type) as any,
        ...tableMetadata,
        deliveryAddress: normalizedDeliveryAddress,
        deliveryAddressId,
        deliveryLatitude: deliveryPoint?.lat ?? null,
        deliveryLongitude: deliveryPoint?.lng ?? null,
        deliveryAddressFingerprint: deliveryFingerprint,
        deliveryZoneId,
        deliveryCity: normalizedDeliveryCity,
        deliveryPostalCode: normalizedDeliveryPostalCode,
        deliveryFloor: normalizedDeliveryFloor,
        delivery_notes: normalizedDeliveryNotes,
        name_on_ringer: normalizedNameOnRinger,
        notes: orderData.notes ?? orderData.special_instructions,
        estimatedTime: orderData.estimatedTime ?? orderData.estimated_time,
        paymentStatus: orderData.paymentStatus ?? orderData.payment_status,
        paymentMethod: orderData.paymentMethod ?? orderData.payment_method,
        roomId: normalizedRoomId,
        folio_id: (roomChargeCurrency?.metadata.room_charge as any)?.folio_id ?? orderDataAny.folio_id ?? null,
        room_id: normalizedRoomId,
        paymentTransactionId: orderData.paymentTransactionId ?? orderData.payment_transaction_id,
        initialPayment: roomChargeCurrency ? undefined : normalizedInitialPayment,
        initial_payment: roomChargeCurrency ? undefined : normalizedInitialPayment,
        // Founder 01/11/2026: a split's first portion saved with its order (native leaves the receipt to the split).
        ...(orderDataAny.checkoutKind === 'split_first_portion' && normalizedInitialPayment
          ? { checkoutKind: 'split_first_portion' }
          : {}),
        staffShiftId: (orderData as any).staffShiftId ?? (orderData as any).staff_shift_id ?? null,
        staffId: (orderData as any).staffId ?? (orderData as any).staff_id ?? null,
      };

      let bridgeCreateError: Error | null = null;
      let bridgeCreateHardFailure = false;
      // Both TWINT modes require the native receipt journal. Never retry via another path.
      const twintCheckout = normalizedInitialPayment?.method === 'twint';
      const shopStickerSelected = twintCheckout && normalizedInitialPayment?.metadata?.qr_mode === 'shop_sticker';

      // 1) Try local-first via IPC (native Rust backend)
      const bridge = this.getBridge();
      if (bridge) {
        try {
          const resp: any = normalized.initialPayment
            ? await bridge.orders.createWithInitialPayment(normalized as any)
            : await bridge.orders.create(normalized as any);
          const ipcPayload = resp?.data ?? resp;
          const roomCharge = ipcPayload?.roomCharge || resp?.roomCharge || resp?.data?.roomCharge || (roomChargeCurrency ? { pending: true } : undefined);
          const orderId =
            ipcPayload?.orderId ||
            resp?.orderId ||
            resp?.data?.orderId ||
            resp?.order?.id ||
            resp?.order?.orderId;
          const isSuccess = resp?.success === true || ipcPayload?.success === true;
          if (isSuccess && orderId) {
            try {
              const createdResult: any = await bridge.orders.getById(orderId);
              const created = createdResult?.data ?? createdResult;
              if (created) {
                debugLogger.info('Created order via bridge', { orderId }, 'OrderService');
                return {
                  ...(created as Order),
                  ...(roomCharge ? { roomCharge } : {}),
                  clientRequestId: requestId as any,
                  client_request_id: requestId as any,
                  clientOrderId: requestId as any,
                  client_order_id: requestId as any,
                } as Order;
              }
            } catch {
              // If fetch-by-id fails after a successful create, still return
              // the created order identity and avoid triggering a second create.
            }
            return {
              ...(resp?.order || {}),
              ...(roomCharge ? { roomCharge } : {}),
              id: orderId,
              clientRequestId: requestId as any,
              client_request_id: requestId as any,
              clientOrderId: requestId as any,
              client_order_id: requestId as any,
            } as Order;
          }
          // Bridge returned a non-success response
          const ipcError = resp?.error || 'Bridge create returned unexpected response';
          const currencyError = ['PAYMENT_NOT_SAVED', 'CHECKOUT_IN_PROGRESS', 'FISCAL_CHECKOUT_NOT_APPROVED'].includes(resp?.errorCode)
            ? null : currencyAdmissionError(ipcError);
          if (currencyError) {
            bridgeCreateHardFailure = true;
            bridgeCreateError = currencyError;
          } else if (resp?.errorCode === 'FISCAL_CHECKOUT_NOT_APPROVED') {
            bridgeCreateHardFailure = true;
            bridgeCreateError = Object.assign(
              ErrorFactory.system(
                typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError),
              ),
              { code: 'FISCAL_CHECKOUT_NOT_APPROVED', retryable: false },
            );
          } else if (resp?.errorCode === 'PAYMENT_NOT_SAVED') {
            // Item E (30/09/2026): the card was charged at checkout and the
            // order write failed. The till holds the order and its payment for
            // "Save payment again". Never an Admin API create or an offline
            // retry record: that would write a second order, and the next
            // checkout a second charge.
            bridgeCreateHardFailure = true;
            bridgeCreateError = Object.assign(
              ErrorFactory.system(
                typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError),
              ),
              {
                code: 'PAYMENT_NOT_SAVED',
                errorCode: 'PAYMENT_NOT_SAVED',
                retryable: false,
                paymentNotSaved: true,
                orderPersisted: false,
                amountCents: resp?.amountCents,
                unsavedPayment: resp?.unsavedPayment,
              },
            );
          } else if (['CHECKOUT_CARD_SALE_UNRECORDED', 'CHECKOUT_CARD_SALE_UNRESOLVED', 'SPLIT_FIRST_PORTION_REFUSED'].includes(resp?.errorCode)) {
            // Founder 01/11/2026: a card SALE of this checkout is not recorded or not known yet, or a split's first
            // portion that may not start its order. Final here: an Admin API create or an offline retry would save
            // the order around the till's guard (a second order, or the card dropped).
            bridgeCreateHardFailure = true;
            bridgeCreateError = Object.assign(
              ErrorFactory.system(
                typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError),
              ),
              {
                code: resp.errorCode,
                errorCode: resp.errorCode,
                retryable: false,
                checkoutCardSale: true,
                amountCents: resp?.amountCents,
                currency: resp?.currency,
              },
            );
          } else if (resp?.errorCode === 'CHECKOUT_IN_PROGRESS') {
            // Fix review 30/09/2026: this same checkout is still waiting on
            // the card terminal. Final here: never an Admin API create or an
            // offline retry record (a second order, or a second charge).
            bridgeCreateHardFailure = true;
            bridgeCreateError = Object.assign(
              ErrorFactory.system(
                typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError),
              ),
              {
                code: 'CHECKOUT_IN_PROGRESS',
                errorCode: 'CHECKOUT_IN_PROGRESS',
                retryable: false,
                checkoutInProgress: true,
              },
            );
          } else if (
            twintCheckout ||
            (typeof resp?.errorCode === 'string' && resp.errorCode.startsWith('TWINT_'))
          ) {
            bridgeCreateHardFailure = true;
            bridgeCreateError = twintCheckoutFailure(
              typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError),
              { ...resp, shopStickerSelected },
            );
          } else if (!this.allowAdminApiFallback()) {
            bridgeCreateError = ErrorFactory.system(
              typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError),
            );
          } else {
            debugLogger.warn('Bridge create returned error; will try Admin API', ipcError, 'OrderService');
          }
        } catch (ipcErr) {
          const currencyError = currencyAdmissionError(ipcErr);
          const ipcMessage = (ipcErr as any)?.message || String(ipcErr);
          if (currencyError) {
            bridgeCreateHardFailure = true;
            bridgeCreateError = currencyError;
          } else if (twintCheckout || TWINT_REFUSAL_CODE.test(ipcMessage)) {
            debugLogger.error('Native TWINT checkout was refused', ipcErr, 'OrderService');
            bridgeCreateHardFailure = true;
            bridgeCreateError = twintCheckoutFailure(ipcMessage, { shopStickerSelected });
          } else if (!this.allowAdminApiFallback()) {
            const errMsg = (ipcErr as any)?.message || String(ipcErr);
            debugLogger.error('Native bridge order create failed', ipcErr, 'OrderService');
            bridgeCreateError = ErrorFactory.system(errMsg);
          } else {
            debugLogger.warn('Bridge create failed; will try Admin API', ipcErr, 'OrderService');
          }
        }
      }

      // A charged checkout held for "Save payment again" is final here: no
      // Admin API payload is built and nothing below may turn it into a retry
      // record or a second create.
      if (bridgeCreateHardFailure && bridgeCreateError) {
        throw bridgeCreateError;
      }

      if (!frozenOrderCurrency) throw new Error('STORE_CURRENCY_UNAVAILABLE');
      // 2) Fallback to Admin API
      // Transform orderData to match Admin API schema
      const latestCreds = await refreshTerminalCredentialCache();
      const branchId = latestCreds.branchId || getCachedTerminalCredentials().branchId || null;
      const organizationId = await this.getOrganizationId();

      // Map order_type: 'takeaway' -> 'pickup', 'dine-in' -> 'dine-in', 'delivery' -> 'delivery'
      let orderType = orderData.order_type || orderDataAny.orderType || 'pickup';
      if (orderType === 'takeaway' || orderType === 'takeout') orderType = 'pickup';

      const normalizedIsGhost =
        orderDataAny.is_ghost === true ||
        orderDataAny.isGhost === true ||
        orderDataAny.ghost === true;
      const normalizedGhostSource =
        orderDataAny.ghost_source ?? orderDataAny.ghostSource ?? null;
      const normalizedGhostMetadata = roomChargeCurrency?.metadata ??
        orderDataAny.ghost_metadata ?? orderDataAny.ghostMetadata ?? null;

      // Map payment_status: 'completed' -> 'paid'
      let paymentStatus = orderData.payment_status || orderDataAny.paymentStatus || 'pending';
      if (paymentStatus === 'completed') paymentStatus = 'paid';
      if (
        !normalizedIsGhost &&
        !normalizedInitialPayment &&
        (paymentStatus === 'paid' || paymentStatus === 'partially_paid')
      ) {
        paymentStatus = 'pending';
      }
      const normalizedPaymentMethod =
        orderType === 'dine-in' && !normalizedInitialPayment
          ? null
          : (orderData.payment_method ?? orderDataAny.paymentMethod ?? 'cash');
      const isRoomChargeOrder = normalizedPaymentMethod === 'room_charge';

      // Try to resolve active cashier shift to attribute revenue properly
      let activeCashierShiftId: string | null = null;
      try {
        if (bridge) {
          const creds = await this.getCredentials();
          const tId = creds.terminalId || environment.TERMINAL_ID || 'terminal-001';
          const shift = await bridge.shifts.getActiveByTerminalLoose(tId);
          if (shift && shift.role_type === 'cashier') {
            activeCashierShiftId = shift.id;
          }
        }
      } catch { }

      const normalizedManualDiscountMode =
        orderDataAny.manual_discount_mode ?? orderDataAny.manualDiscountMode ?? null;
      const normalizedManualDiscountValue =
        orderDataAny.manual_discount_value ?? orderDataAny.manualDiscountValue ?? null;
      const normalizedDiscountPercentage =
        orderDataAny.discount_percentage ??
        orderDataAny.discountPercentage ??
        (normalizedManualDiscountMode === 'percentage' ? (normalizedManualDiscountValue ?? 0) : 0);
      const normalizedDiscountAmount =
        orderDataAny.discount_amount ?? orderDataAny.discountAmount ?? 0;
      const normalizedCouponId = orderDataAny.coupon_id ?? orderDataAny.couponId ?? null;
      const normalizedCouponCode = orderDataAny.coupon_code ?? orderDataAny.couponCode ?? null;
      const normalizedCouponDiscountAmount = Math.max(
        0,
        Number(orderDataAny.coupon_discount_amount ?? orderDataAny.couponDiscountAmount ?? 0)
      );

      const apiPayload: any = {
        // Required fields
        branch_id: branchId || orderDataAny.branch_id,
        organization_id: organizationId || orderDataAny.organization_id,
        items: normalizedItems.map((item: any) => {
          return {
            retail_variant_id: item.retail_variant_id ?? null,
            menu_item_id:
              typeof item.menu_item_id === 'string' && uuidRegex.test(item.menu_item_id.trim())
                ? item.menu_item_id.trim()
                : item.menu_item_id,
            quantity: item.quantity || 1,
            unit_price: item.unitPrice || item.unit_price || item.price || 0,
            total_price:
              item.totalPrice ||
              item.total_price ||
              ((item.unitPrice || item.unit_price || item.price || 0) * (item.quantity || 1)),
            original_unit_price:
              item.originalUnitPrice ||
              item.original_unit_price ||
              item.unitPrice ||
              item.unit_price ||
              item.price ||
              0,
            is_price_overridden:
              item.isPriceOverridden === true ||
              item.is_price_overridden === true ||
              Math.abs(
                (item.unitPrice || item.unit_price || item.price || 0) -
                (item.originalUnitPrice || item.original_unit_price || item.unitPrice || item.unit_price || item.price || 0)
              ) > 0.0001,
            customizations: Array.isArray(item.customizations)
              ? item.customizations.reduce((acc: any, c: any, idx: number) => {
                // Generate a unique key for each customization
                // Priority: customizationId > optionId > name > ingredient.id > ingredient.name > fallback
                // IMPORTANT: Check customizationId/optionId/name FIRST since MenuPage format doesn't have ingredient object
                let key: string;
                if (c.customizationId && typeof c.customizationId === 'string') key = c.customizationId;
                else if (c.optionId && typeof c.optionId === 'string') key = c.optionId;
                else if (c.name && typeof c.name === 'string') key = c.name;
                else if (c.ingredient?.id && typeof c.ingredient.id === 'string') key = c.ingredient.id;
                else if (c.ingredient?.name && typeof c.ingredient.name === 'string') key = c.ingredient.name;
                else key = `item-${idx}`;
                acc[key] = c;
                return acc;
              }, {})
              : (item.customizations || null),
            category_name: item.category_name || item.categoryName || null,
            subcategory_name: item.subcategory_name || item.subcategoryName || item.name || null,
            category_path: item.category_path || item.categoryPath || null,
            name: item.name || item.menu_item_name || null,
            menu_item_name: item.menu_item_name || item.name || null,
            notes:
              (typeof item.notes === 'string' && item.notes.trim()) ||
              null,
            special_instructions:
              (typeof item.special_instructions === 'string' && item.special_instructions.trim()) ||
              (typeof item.specialInstructions === 'string' && item.specialInstructions.trim()) ||
              null,
            instructions:
              (typeof item.instructions === 'string' && item.instructions.trim()) ||
              null,
            is_manual: item.is_manual === true,
            vat_class: item.vat_class || item.vatClass || 'standard',
            vat_category_code: item.vat_category_code || item.vatCategoryCode || null,
            price_includes_vat: item.price_includes_vat ?? item.priceIncludesVat ?? true,
            tax_exemption_reason:
              (typeof item.tax_exemption_reason === 'string' && item.tax_exemption_reason.trim()) ||
              (typeof item.taxExemptionReason === 'string' && item.taxExemptionReason.trim()) ||
              null,
            fiscal_document_profile:
              (typeof item.fiscal_document_profile === 'string' && item.fiscal_document_profile.trim()) ||
              (typeof item.fiscalDocumentProfile === 'string' && item.fiscalDocumentProfile.trim()) ||
              null
          };
        }),
        order_type: orderType,
        payment_method: normalizedPaymentMethod,
        payment_status: paymentStatus,
        total_amount: orderData.total_amount || orderDataAny.totalAmount || 0,
        client_order_id: requestId,
        client_request_id: requestId,
        initialPayment: isRoomChargeOrder ? null : normalizedInitialPayment,
        initial_payment: isRoomChargeOrder ? null : normalizedInitialPayment,
        ...tableMetadata,
        folio_id: isRoomChargeOrder ? (roomChargeCurrency?.metadata.room_charge as any)?.folio_id ?? orderDataAny.folio_id ?? null : null,
        room_id: isRoomChargeOrder ? normalizedRoomId : null,
        currency: frozenOrderCurrency,

        // Optional fields - use ?? for numbers to handle 0 values correctly
        customer_id:
          resolvePersistedCustomerId(
            orderData.customer_id,
            orderDataAny.customerId,
          ) || null,
        customer_name: orderData.customer_name || orderDataAny.customerName || null,
        customer_phone: orderData.customer_phone || orderDataAny.customerPhone || null,
        subtotal: orderDataAny.subtotal ?? 0,
        tax_amount: orderDataAny.tax ?? orderData.taxAmount ?? 0,
        discount_amount: normalizedDiscountAmount,
        discount_percentage: normalizedDiscountPercentage,
        manual_discount_mode: normalizedManualDiscountMode,
        manual_discount_value: normalizedManualDiscountValue,
        coupon_id: normalizedCouponId,
        coupon_code: normalizedCouponCode,
        coupon_discount_amount: normalizedCouponDiscountAmount,
        delivery_fee: orderDataAny.delivery_fee ?? orderData.deliveryFee ?? 0,
        tip_amount: orderDataAny.tip_amount ?? orderDataAny.tipAmount ?? 0,
        is_ghost: normalizedIsGhost,
        ghost_source: normalizedGhostSource,
        ghost_metadata: normalizedGhostMetadata,
        delivery_address: normalizedDeliveryAddress,
        delivery_address_id: deliveryAddressId,
        delivery_latitude: deliveryPoint?.lat ?? null,
        delivery_longitude: deliveryPoint?.lng ?? null,
        delivery_address_fingerprint: deliveryFingerprint,
        delivery_zone_id: deliveryZoneId,
        delivery_city: normalizedDeliveryCity,
        delivery_postal_code: normalizedDeliveryPostalCode,
        delivery_floor: normalizedDeliveryFloor,
        delivery_notes: normalizedDeliveryNotes,
        name_on_ringer: normalizedNameOnRinger,
        notes: orderData.notes || orderData.special_instructions || null,
        staff_shift_id: activeCashierShiftId || null
      };

      queuedFallbackContext = {
        apiPayload,
        normalizedPayload: normalized,
        requestId,
        orderType,
        paymentStatus,
        branchId,
        organizationId,
      };

      // Validate branch_id is present
      if (!apiPayload.branch_id) {
        console.error('[OrderService] Missing branch_id! Please configure terminal in Connection Settings.');
        throw new Error('Branch ID not configured. Please check Connection Settings.');
      }

      // Warn if organization_id could not be resolved
      if (!apiPayload.organization_id) {
        console.warn('[OrderService] organization_id not configured. Order may fail organization validation on the server.');
      }

      // A fiscal cashier decline/timeout is a definitive checkout result.
      // It must never become an Admin API create or an offline retry record,
      // because that would persist an unpaid/unfiscalized order.
      if (bridgeCreateHardFailure && bridgeCreateError) {
        throw bridgeCreateError;
      }
      if (bridgeCreateError && !this.allowAdminApiFallback()) {
        return await this.persistOrderForRetry({
          normalizedPayload: queuedFallbackContext.normalizedPayload,
          requestId,
        });
      }

      console.log('[OrderService] Sending to Admin API:', {
        branch_id: apiPayload.branch_id,
        itemCount: apiPayload.items.length,
        order_type: apiPayload.order_type,
        total_amount: apiPayload.total_amount,
        delivery_address: apiPayload.delivery_address,
        customer_name: apiPayload.customer_name,
        firstItem: apiPayload.items[0] ? {
          menu_item_id: apiPayload.items[0].menu_item_id,
          quantity: apiPayload.items[0].quantity,
          unit_price: apiPayload.items[0].unit_price
        } : null
      });

      const headers = await this.buildHeaders();
      // Abort the fetch after 10s so we don't hang until the outer withTimeout fires
      const abortController = new AbortController();
      const fetchTimer = setTimeout(() => abortController.abort(), 10000);
      let response: Response;
      try {
        response = await fetch(getApiUrl('/pos/orders'), {
          method: 'POST',
          headers,
          body: JSON.stringify(apiPayload),
          signal: abortController.signal,
        });
      } finally {
        clearTimeout(fetchTimer);
      }

      if (!response.ok) {
        const errorText = await response.text();
        console.error('[OrderService] Admin API error:', errorText);
        throw new Error(`HTTP error! status: ${response.status}`);
      }

      const result = await response.json();
      const newOrder = result.data || result;
      if (result.roomCharge) {
        newOrder.roomCharge = result.roomCharge;
      }
      debugLogger.info(`Created order via Admin API: ${newOrder.id}`, 'OrderService');

      // Sync the order to local SQLite so it appears in the POS order list
      if (bridge) {
        try {
          const syncResp = await bridge.orders.saveFromRemote(newOrder);
          if (syncResp?.success) {
            const syncedOrderId = (syncResp as any)?.orderId || (syncResp as any)?.data?.orderId || newOrder?.id;
            debugLogger.info(`Synced remote order to local DB: ${syncedOrderId}`, 'OrderService');
          } else {
            debugLogger.warn('Failed to sync remote order to local DB', syncResp, 'OrderService');
          }
        } catch (syncErr) {
          debugLogger.warn('Error syncing remote order to local DB', syncErr, 'OrderService');
        }
      }

      return newOrder;
    } catch (error) {
      const retained = error as { paymentNotSaved?: boolean; checkoutInProgress?: boolean; twintReceipt?: boolean; checkoutCardSale?: boolean; code?: string } | null;
      if (retained?.paymentNotSaved === true || retained?.checkoutInProgress === true || retained?.twintReceipt === true || retained?.checkoutCardSale === true) throw error;
      const currencyError = currencyAdmissionError(error);
      if (currencyError && retained?.code !== 'FISCAL_CHECKOUT_NOT_APPROVED') throw currencyError;
      if ((error as { code?: string } | null)?.code === 'FISCAL_CHECKOUT_NOT_APPROVED') {
        debugLogger.error('Fiscal checkout rejected order creation', error, 'OrderService');
        throw error;
      }
      if ((error as { paymentNotSaved?: boolean } | null)?.paymentNotSaved === true) {
        debugLogger.error('A charged checkout could not be saved yet', error, 'OrderService');
        throw error;
      }
      if ((error as { checkoutInProgress?: boolean } | null)?.checkoutInProgress === true) {
        debugLogger.warn('The same checkout is still in progress', error, 'OrderService');
        throw error;
      }
      if (queuedFallbackContext && this.shouldQueueOrderCreate(error)) {
        try {
          if (!this.allowAdminApiFallback() && this.getBridge()) {
            return await this.persistOrderForRetry({
              normalizedPayload: queuedFallbackContext.normalizedPayload,
              requestId: queuedFallbackContext.requestId,
            });
          }
          return await this.enqueueParityOrderCreate({
            ...queuedFallbackContext,
            orderData,
          });
        } catch (queueError) {
          debugLogger.error(
            'Failed to enqueue order in parity sync queue',
            queueError,
            'OrderService',
          );
        }
      }

      const posError = ErrorFactory.network('Failed to create order');
      debugLogger.error('Failed to create order', error, 'OrderService');
      throw posError;
    }
  }

  // Delete order - local-first via IPC, fallback to Admin API
  async deleteOrder(orderId: string): Promise<void> {
    try {
      // 1) Try local-first via IPC
      const bridge = this.getBridge();
      if (bridge) {
        try {
          const resp: any = await bridge.orders.delete(orderId);
          if (resp && resp.success) {
            debugLogger.info('Deleted order via bridge', { orderId }, 'OrderService');
            return;
          }
          const ipcError = resp?.error || 'Bridge delete returned unexpected response';
          if (!this.allowAdminApiFallback()) {
            throw ErrorFactory.system(typeof ipcError === 'string' ? ipcError : JSON.stringify(ipcError));
          }
          debugLogger.warn('Bridge delete returned error; will try Admin API', ipcError, 'OrderService');
        } catch (ipcErr) {
          if (!this.allowAdminApiFallback()) {
            const errMsg = (ipcErr as any)?.message || String(ipcErr);
            debugLogger.error('Native bridge deleteOrder failed', ipcErr, 'OrderService');
            throw ErrorFactory.system(errMsg);
          }
          debugLogger.warn('Bridge delete failed; will try Admin API', ipcErr, 'OrderService');
        }
      }

      // 2) Fallback to Admin API
      const headers = await this.buildHeaders();
      const organizationId = await this.getOrganizationId();

      // Build URL with organization_id query parameter
      let url = getApiUrl(`/pos/orders?id=${orderId}`);
      if (organizationId) {
        url += `&organization_id=${encodeURIComponent(organizationId)}`;
      }

      const abortController = new AbortController();
      const fetchTimer = setTimeout(() => abortController.abort(), 10000);
      let response: Response;
      try {
        response = await fetch(url, { method: 'DELETE', headers, signal: abortController.signal });
      } finally {
        clearTimeout(fetchTimer);
      }
      if (!response.ok) throw new Error(`HTTP error! status: ${response.status}`);
    } catch (error) {
      console.error('❌ Failed to delete order:', error);
      throw error;
    }
  }
}
