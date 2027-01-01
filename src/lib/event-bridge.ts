/**
 * Native event bridge for POS Tauri.
 *
 * `onEvent/offEvent` remain stable for renderer consumers while event delivery
 * is now wired directly to Tauri listeners.
 */

import { isTauri } from './platform-detect';

type UnlistenFn = () => void;
/**
 * Wave 11 L: generic over the payload type so call sites can declare
 * what they expect without an `as T` cast at the use site. Defaults
 * to `any` to remain backward-compatible with the prior signature
 * (changing the default to `unknown` would require every existing
 * `(data) => data.foo` site to add a narrow guard).
 */
type EventCallback<T = any> = (data: T) => void;

/**
 * Maps Tauri event names (snake_case) to renderer channel names.
 */
const EVENT_MAP: Record<string, string> = {
  // --- App lifecycle / control ---
  'incident_reporting_update': 'incident-reporting-update',
  'control_command_received': 'control-command-received',
  'app_shutdown_initiated': 'app-shutdown-initiated',
  'app_restart_initiated': 'app-restart-initiated',
  'app_close': 'app-close',
  'terminal_disabled': 'terminal-disabled',
  'terminal_enabled': 'terminal-enabled',
  'terminal_auth_paused': 'terminal-auth-paused',
  'plugin_config_observed': 'plugins:observed',
  'terminal_heartbeat_sent': 'terminal:heartbeat-sent',
  'business_account_changed': 'business-account-changed',

  // --- Auto-updater events ---
  'update_checking': 'update-checking',
  'update_available': 'update-available',
  'update_not_available': 'update-not-available',
  'update_error': 'update-error',
  'download_progress': 'download-progress',
  'update_downloaded': 'update-downloaded',

  // --- Order events ---
  'order_realtime_update': 'order-realtime-update',
  'table_attempt_recovery': 'table_attempt_recovery',
  'order_status_updated': 'order-status-updated',
  'order_created': 'order-created',
  'order_deleted': 'order-deleted',
  'order_payment_updated': 'order-payment-updated',
  // The server's answer to this till's own accept: what the order's platform
  // took (services/platformAcceptNotice.ts tells the cashier).
  'order_platform_ack': 'order-platform-ack',

  // --- Customer events ---
  'customer_created': 'customer-created',
  'customer_updated': 'customer-updated',
  'customer_deleted': 'customer-deleted',
  'customer_realtime_update': 'customer-realtime-update',
  'customer_sync_conflict': 'customer-sync-conflict',
  'customer_conflict_resolved': 'customer-conflict-resolved',

  // --- Conflict and retry events ---
  'order_sync_conflict': 'order-sync-conflict',
  'order_conflict_resolved': 'order-conflict-resolved',
  'sync_retry_scheduled': 'sync-retry-scheduled',
  'orders_cleared': 'orders-cleared',

  // --- Sync events ---
  'sync_status': 'sync:status',
  // Parity-queue capacity early warning (~80% of the fail-closed enqueue
  // cap); payload is the backend `QueueCapacityWarning` struct.
  'sync:queue-capacity-warning': 'sync:queue-capacity-warning',
  'network_status': 'network:status',
  'settings_update': 'settings:update',
  'staff_permission_update': 'staff:permission-update',
  'hardware_config_update': 'hardware-config:update',
  'app_restart_required': 'app:restart-required',
  'sync_error': 'sync:error',
  'sync_complete': 'sync:complete',

  // --- Shift events ---
  'shift_updated': 'shift-updated',
  // The server refused a shift over its person's open shift, or a check-in
  // made without a connection it re-checked (Rust `emit_shift_conflicts`);
  // useAppEvents tells the cashier. Identity-mapped: Rust emits this name.
  'recovery:shift-conflict': 'recovery:shift-conflict',

  // --- Database health ---
  'database_health_update': 'database-health-update',
  'diagnostics_reports_changed': 'diagnostics-reports-changed',

  // --- Terminal settings ---
  'terminal_settings_updated': 'terminal-settings-updated',
  'terminal_credentials_updated': 'terminal-credentials-updated',

  // --- Session management ---
  'session_timeout': 'session-timeout',

  // --- Window state ---
  'window_state_changed': 'window-state-changed',

  // --- Menu management ---
  'menu_sync': 'menu:sync',
  'menu_check_for_updates': 'menu:check-for-updates',
  'menu_version_checked': 'menu:version-checked',

  // --- Module sync events ---
  'modules_sync_complete': 'modules:sync-complete',
  'modules_sync_error': 'modules:sync-error',
  // No native `modules_refresh_needed` since per-store modules: only the
  // native fetch publishes the module cache (it emits modules_sync_complete).
  // The renderer still raises 'modules:refresh-needed' itself (App.tsx).

  // --- Repairs --------------------------------------------------------------
  // Rust already emits these canonical channel names. Identity mappings are
  // required because attachChannelListener fails closed for unknown channels.
  'repairs:cache-changed': 'repairs:cache-changed',
  'repairs:conflict': 'repairs:conflict',
  'repairs:scope-reset': 'repairs:scope-reset',

  // Native serial scanner event used as a SKU lookup signal by Repairs.
  'barcode_scanned_serial': 'barcode_scanned_serial',

  // --- Printer status events ---
  'printer_status_changed': 'printer:status-changed',
  'print_queue_changed': 'printer:queue-changed',
  // Backend emits this hyphenated name from start_print_worker after repeated
  // dispatch failures; identity-mapped so onEvent('print-worker-alert') delivers it.
  'print-worker-alert': 'print-worker-alert',

  // --- Terminal config events ---
  'terminal_config_updated': 'terminal-config-updated',

  // --- Caller ID events ---
  'caller_id_incoming_call': 'callerid:incoming-call',
  'caller_id_validated_local_call': 'callerid:validated-local-call',
  'caller_id_status_changed': 'callerid:status-changed',

  // --- ECR events ---
  'ecr_device_admission_updated': 'ecr:device-admission-updated',
  'ai_receptionist_updated': 'ai-receptionist-updated',
  'ecr_event_device_connected': 'ecr:event:device-connected',
  'ecr_event_device_disconnected': 'ecr:event:device-disconnected',
  'ecr_event_device_status_changed': 'ecr:event:device-status-changed',
  'ecr_event_transaction_started': 'ecr:event:transaction-started',
  'ecr_event_transaction_status': 'ecr:event:transaction-status',
  'ecr_event_transaction_completed': 'ecr:event:transaction-completed',
  'ecr_event_display_message': 'ecr:event:display-message',
  'ecr_event_error': 'ecr:event:error',

  // --- Invoice capture events ---
  // Emitted by `capture::watcher` and `capture::worker` (spec
  // `.claude/specs/invoice-scan-capture/`). Identity-mapped, like
  // `print-worker-alert` above: the backend already emits the hyphenated
  // channel-style name, so there is no snake_case form to translate.
  //
  // Without an entry here `onEvent('capture:...')` silently never fires —
  // `attachChannelListener` bails when `CHANNEL_TO_TAURI_EVENT` has no
  // reverse mapping — which for this feature would mean a scanned invoice
  // arriving with no notification and a queue that never refreshes.
  'capture:document-arrived': 'capture:document-arrived',
  'capture:status-changed': 'capture:status-changed',
  'capture:source-status': 'capture:source-status',
  'capture:needs-render': 'capture:needs-render',
};

const CHANNEL_TO_TAURI_EVENT = Object.entries(EVENT_MAP).reduce<Record<string, string>>(
  (acc, [tauriEvent, channel]) => {
    if (!acc[channel]) {
      acc[channel] = tauriEvent;
    }
    return acc;
  },
  {}
);

const listenersByChannel = new Map<string, Set<EventCallback>>();
const unlistenByChannel = new Map<string, UnlistenFn>();
const pendingAttachByChannel = new Map<string, Promise<void>>();

function dispatch(channel: string, payload: any): void {
  const listeners = listenersByChannel.get(channel);
  if (!listeners || listeners.size === 0) return;

  for (const callback of listeners) {
    try {
      callback(payload);
    } catch (error) {
      console.error(`[EventBridge] listener failed for channel "${channel}"`, error);
    }
  }
}

async function attachChannelListener(channel: string): Promise<void> {
  if (!isTauri()) return;
  if (unlistenByChannel.has(channel) || pendingAttachByChannel.has(channel)) return;

  const tauriEvent = CHANNEL_TO_TAURI_EVENT[channel];
  if (!tauriEvent) return;

  const attachPromise = (async () => {
    const { listen } = await import('@tauri-apps/api/event');
    const unlisten = await listen<any>(tauriEvent, (event) => {
      dispatch(channel, event.payload);
    });

    const listeners = listenersByChannel.get(channel);
    if (!listeners || listeners.size === 0) {
      // The only subscriber unsubscribed while we were awaiting listen().
      // Detach cleanly, then check one more time: if a new subscriber
      // arrived during our await (another race), we just threw away their
      // listener. Schedule a re-attach on the next microtask — by then
      // the `finally` below has cleared `pendingAttachByChannel` so the
      // re-attach can proceed normally.
      unlisten();
      const listenersNow = listenersByChannel.get(channel);
      if (listenersNow && listenersNow.size > 0) {
        queueMicrotask(() => {
          attachChannelListener(channel).catch((error) => {
            console.error(
              `[EventBridge] re-attach after cleanup failed for "${channel}"`,
              error,
            );
          });
        });
      }
      return;
    }

    unlistenByChannel.set(channel, unlisten);
  })()
    .catch((error) => {
      console.error(`[EventBridge] failed to attach "${channel}"`, error);
    })
    .finally(() => {
      pendingAttachByChannel.delete(channel);
    });

  pendingAttachByChannel.set(channel, attachPromise);
  await attachPromise;
}

function detachChannelListener(channel: string): void {
  const unlisten = unlistenByChannel.get(channel);
  if (!unlisten) return;
  unlisten();
  unlistenByChannel.delete(channel);
}

/**
 * Deprecated compatibility shim.
 *
 * Legacy startup code used this to start a bus forwarding layer. In the
 * native-only runtime, `onEvent` subscribes lazily per channel.
 */
export async function startEventBridge(): Promise<void> {
  if (!isTauri()) return;
}

/**
 * Removes all active Tauri listener bindings.
 * Renderer channel subscriptions remain registered.
 */
export function stopEventBridge(): void {
  for (const unlisten of unlistenByChannel.values()) {
    unlisten();
  }
  unlistenByChannel.clear();
  pendingAttachByChannel.clear();
}

/**
 * Wave 11 L: generic so callers can declare the payload type:
 *
 *     onEvent<{ orderId: string }>('order-created', ({ orderId }) => …)
 *
 * Defaults to `any` so existing call sites compile unchanged. The
 * underlying listener storage is type-erased — the generic is
 * compile-time only and the cast at the dispatch boundary
 * (`callback as EventCallback`) is the price of that flexibility.
 */
export function onEvent<T = any>(
  channel: string,
  callback: EventCallback<T>,
): void {
  let listeners = listenersByChannel.get(channel);
  if (!listeners) {
    listeners = new Set<EventCallback>();
    listenersByChannel.set(channel, listeners);
  }

  listeners.add(callback as EventCallback);
  void attachChannelListener(channel);
}

export function offEvent<T = any>(
  channel: string,
  callback: EventCallback<T>,
): void {
  const listeners = listenersByChannel.get(channel);
  if (!listeners) return;

  listeners.delete(callback as EventCallback);
  if (listeners.size > 0) return;

  listenersByChannel.delete(channel);
  detachChannelListener(channel);
}

export function emitCompatEvent(channel: string, data: any): void {
  dispatch(channel, data);
}
