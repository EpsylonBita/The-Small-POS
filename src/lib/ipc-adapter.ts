/**
 * IPC Abstraction Layer for The Small POS
 *
 * Provides a typed bridge between the React renderer and the native Tauri
 * backend. In desktop runtime this adapter always uses
 * `@tauri-apps/api/core` `invoke`.
 *
 * Architecture:
 *   PlatformBridge (interface)
 *     ├── TauriBridge (native desktop runtime)
 *     └── BrowserStub (non-desktop safety/dev runtime)
 */

import { registerCardPending } from "./payment-integrity";
import { detectPlatform } from "./platform-detect";
import type { UpdateInfo } from "./update-contracts";
import {
  normalizePrintQueueSnapshot,
  type PrintQueueCancelAllOptions,
  type PrintQueueCancelAllResult,
  type PrintQueueCancelJobResult,
  type PrintQueueListOptions,
  type PrintQueuePauseResult,
  type PrintQueueReprintRequest,
  type PrintQueueReprintResult,
  type PrintQueueResumeResult,
  type PrintQueueRetryResult,
  type PrintQueueSnapshot,
  type PrintQueueControlOptions,
} from "../renderer/components/printing/print-queue-contract";
import type { RepairBridge } from "../renderer/features/repairs/contracts";
import type { CustomerMessagingBridge } from "../renderer/features/customer-messaging/contracts";
import type {
  AuthSetupPinRequest,
  GiftCardFiscalDisposition,
  GiftCardFiscalReadinessRequest,
  GiftCardOrderRequest,
  GiftCardReconcileOrderResponse,
  GiftCardRedeemForOrderRequest,
  GiftCardRedeemForOrderResponse,
  PrivilegedActionConfirmRequest,
  PrivilegedActionConfirmResponse,
  ResetStartResponse,
  ResetStatus,
  StaffCheckInPinVerifyRequest,
  StaffCheckInPinVerifyResponse,
  DiagnosticsAboutInfo,
  DiagnosticsExportOptions,
  DiagnosticsExportResponse,
  DiagnosticsOpenExportDirResponse,
  DiagnosticsSystemHealth,
  RemoteIncidentReportResponse,
  EndOfDayStatusResponse,
  UnsettledPaymentBlocker,
  DriverCashForNotice,
  ShiftCloseFigures,
  ShiftSummaryPayload,
  RecoveryActionRequest,
  RecoveryActionResult,
  RecoveryActionLogEntry,
  RecoveryExportResponse,
  RecoveryListResponse,
  RecoveryPoint,
  RecoveryRestoreResponse,
  SettingsConfiguredResponse,
  SettingsCredentialStatus,
  SettingsGetRequest,
  SettingsSetRequest,
  SettingsUpdateLocalRequest,
  SyncFinancialIntegrityResponse,
  SyncFinancialQueueItem,
  SyncFinancialQueueItemsResponse,
  SyncRemoveInvalidOrdersResponse,
  SyncValidatePendingOrdersResponse,
  TerminalConfigGetSettingRequest,
  ShiftFinancialClosingAuthorizeRequest,
  ShiftFinancialClosingAuthorizeResponse,
  ShiftFinancialClosingListPendingRequest,
  ShiftFinancialClosingListPendingResponse,
  ShiftFinancialClosingRetryRequest,
  ShiftFinancialClosingRetryResponse,
  ShiftFinancialClosingStatusRequest,
  ShiftFinancialClosingStatusResponse,
  ShiftFinancialOpeningAuthorizeRequest,
  ShiftFinancialOpeningBeginRequest,
  ShiftFinancialOpeningClearAuthorizationResponse,
  ShiftFinancialOpeningResponse,
  ShiftFinancialOpeningStatusRequest,
  ShiftFinancialOpeningStatusResponse,
  GiftFundingAttemptRequest,
  GiftFundingAttemptResponse,
  GiftFundingAuthorizeManagerRequest,
  GiftFundingAuthorizeManagerResponse,
  GiftFundingAvailabilityRequest,
  GiftFundingAvailabilityResponse,
  GiftFundingCancelRequest,
  GiftReturnAuthorizeRequest,
  GiftReturnAuthorizeResponse,
  GiftReturnBeginRequest,
  GiftReturnRecoverRequest,
  GiftReturnResponse,
  GiftReturnStatusRequest,
  GiftReturnStatusResponse,
  GiftFundingCloseBlockerRequest,
  GiftFundingCloseBlockerResponse,
  GiftFundingCompleteRequest,
  GiftFundingGrantRequest,
  GiftFundingPrepareRequest,
  GiftFundingRefreshDrawerRequest,
  GiftFundingRefreshDrawerResponse,
  GiftFundingStatusRequest,
  GiftFundingStatusResponse,
  TerminalRuntimeConfig,
  ZReportGetResponse,
  ZReportListParams,
  ZReportListResponse,
  ZReportSubmitResponse,
} from "./ipc-contracts";

// ============================================================================
// Payload & Response Types
// ============================================================================

// -- Generic -----------------------------------------------------------------

// -- Z without the server and set-aside rows (offline week, 21/10/2026) ------

/** `recovery_z_gate_set_aside`: list (default), set a row aside, or undo it. */
export interface ZGateSetAsideRequest {
  action: "list" | "set_aside" | "undo";
  queueId?: string;
}

/** What a Z closed on this till still waits for before its window is cleaned. */
export type LocalZWaitsFor =
  | "earlier_z"
  | "window_rows"
  | "server_refusal"
  | "sending"
  | "cleanup";

/** One Z closed on this till that the server has not confirmed (or swept). */
export interface LocalZPending {
  zReportId: string;
  reportDate: string;
  periodStartAt?: string | null;
  cutoffAt?: string | null;
  confirmed: boolean;
  waitsFor: LocalZWaitsFor;
  windowRowsPending: number;
  queueStatus?: string | null;
  errorCode?: string | null;
  serverMessage?: string | null;
  nextRetryAt?: string | null;
}

/** One queue row of a Z gate the server refused for good. */
export interface ZGateRefusedRow {
  queueId: string;
  tableName: string;
  recordId: string;
  status: string;
  errorCode?: string | null;
  serverMessage?: string | null;
  createdAt: string;
  amountCents?: number | null;
  setAside: boolean;
  setAsideAt?: string | null;
  setAsideByStaffId?: string | null;
  setAsideReason?: string | null;
}

export interface ZGateHealth {
  success: boolean;
  localZs: LocalZPending[];
  unconfirmedLocalZs: number;
  refused: ZGateRefusedRow[];
  applied?: "set_aside" | "undo";
  queueId?: string;
}

/**
 * The answer of `orders.notifyPlatformReady` (item D8, 01/10/2026). An order
 * already past Ready answers `alreadyClosed` and an order cancelled or
 * refunded answers `cancelled`; in both cases nothing was written, queued or
 * sent to the platform.
 */
export interface PlatformReadyResult {
  completionRefusal?: string;
  success: boolean;
  status?: string;
  alreadyClosed?: boolean;
  cancelled?: boolean;
  error?: string;
}

/**
 * The answer of `orders.getUnsyncedRetailQuantities` (`retail.block_overselling`,
 * 21/10/2026): retail quantities of this till's local orders that have no
 * server copy yet and were not cancelled or voided. `variantId` is null for
 * the base product.
 */
export interface UnsyncedRetailQuantitiesResult {
  success: boolean;
  quantities?: Array<{ productId: string; variantId: string | null; quantity: number }>;
  error?: string;
}

export interface IpcResult<T = unknown> {
  success: boolean;
  data?: T;
  error?: string;
  errorCode?: string;
  message?: string;
  blockers?: UnsettledPaymentBlocker[];
  /** Enqueue de-duped against an existing pending/printing job: nothing new was sent. */
  duplicate?: boolean;
  /** The action was intentionally skipped (e.g. a disabled print action). */
  skipped?: boolean;
  /** Mutation was accepted locally and queued for remote synchronization. */
  queued?: boolean;
  /** Mutation completed against local state while the remote endpoint was unavailable. */
  offline?: boolean;
  /** Non-fatal transport/synchronization warning returned with a successful local mutation. */
  warning?: string;
}

export interface AdminApiBridgeResponse<T = unknown> extends IpcResult<T> {
  status?: number;
  /** Native provenance: a fallback list cannot prove absence of remote rows. */
  meta?: { source?: string; offlineFallback?: boolean };
  /** The admin application's bounded machine code on a refusal, never its text. */
  code?: string;
}

export interface OrderApprovalResult extends IpcResult {
  /** Native approval persisted the server-acknowledged paid room-charge snapshot. */
  roomChargeConfirmed?: boolean;
}

/**
 * Frozen Task 9C renderer command for the online-only repair branch transfer.
 * Tenant scope and authorization are intentionally absent: native code derives
 * both and requires the attested `repairs.transfer` permission.
 */
export interface RepairTransferBranchCommand {
  command: "transfer_branch";
  payload: {
    destination_branch_id: string;
  };
}

export interface ReceiptSamplePreviewRequest {
  profileDraft?: Record<string, unknown>;
  receiptSettings?: {
    showLogo?: boolean;
    logoSource?: string;
    textScale?: number;
    logoScale?: number;
    layoutDensityScale?: number;
    bodyBoldness?: number;
  };
}

export interface ReceiptSamplePreviewResponse {
  success: boolean;
  kind?: "html" | "image";
  html?: string;
  dataUrl?: string;
  warnings?: string[];
  effectiveTemplate?: "classic" | "modern";
  effectiveRenderMode?: "text" | "raster_exact";
  supportsTextScale?: boolean;
  isExactPreview?: boolean;
  error?: string;
}

export interface ExternalDisplayInfo {
  /** Current enumeration position; not an identity. */
  index: number;
  /** Opaque physical monitor identity (name, position, size, scale). */
  id: string;
  name: string;
  scaleFactor?: number;
  position?: { x: number; y: number };
  size?: { width: number; height: number };
  workArea?: { x: number; y: number; width: number; height: number };
  /** The OS primary monitor. */
  isPrimary?: boolean;
  /** The monitor showing the cashier POS window. */
  hostsPos?: boolean;
  /** Not the cashier's monitor: a valid external screen, including an external OS primary. */
  external?: boolean;
  /** External and not reserved by any projection. */
  available?: boolean;
  /** Content opening, running or closing on this monitor. */
  occupiedBy?: string | null;
}

export interface ExternalDisplayPresentation {
  contentType: "customer_display" | "kitchen_display" | string;
  label?: string;
  /** Reserved monitor; it stays occupied until the window is destroyed. */
  displayId?: string;
  /** Opaque token of the latest successful open of this content. */
  token?: string;
  state?: "opening" | "active" | "closing";
}

export interface ExternalDisplayCapabilities {
  success: boolean;
  supported: boolean;
  displays: ExternalDisplayInfo[];
  activePresentations?: ExternalDisplayPresentation[];
  occupiedDisplayIds?: string[];
  primaryDisplayId?: string | null;
  posDisplayId?: string | null;
  error?: string;
}

export interface ExternalDisplayOpenParams {
  contentType: "customer_display" | "kitchen_display" | string;
  /** Current owned presentation token; omitted only when starting content without a lease. */
  expectedToken?: string;
  /** Opaque id from the capability list; omitted for the first free external screen. */
  displayId?: string;
  /** Legacy explicit index, validated against the monitors connected now. */
  displayIndex?: number;
  display_index?: number;
}

export interface ExternalDisplayOpenResult extends IpcResult {
  supported?: boolean;
  /** Refusal reason, e.g. display_occupied, display_not_found or no_external_display. */
  code?: string;
  /** Presentation token for token-aware cleanup of this open. */
  token?: string;
  displayId?: string;
  activeDisplayId?: string;
  /** The content already ran on this screen; only its token changed. */
  reused?: boolean;
  occupiedBy?: string | null;
  contentType?: string;
  label?: string;
  display?: ExternalDisplayInfo;
}

export interface ExternalDisplayCloseParams {
  contentType: "customer_display" | "kitchen_display" | string;
  /** Closes only this presentation; without it the content stops. */
  token?: string;
}

export interface ExternalDisplayCloseResult extends IpcResult {
  contentType?: string;
  label?: string;
  closed?: boolean;
  /** The token no longer named the running presentation; nothing closed. */
  stale?: boolean;
  activePresentations?: ExternalDisplayPresentation[];
}

// -- Auth / Staff Auth -------------------------------------------------------

export interface AuthLoginPayload {
  pin: string;
}

export interface AuthLoginResponse {
  success: boolean;
  user?: {
    staffId: string;
    databaseStaffId?: string | null;
    staffName: string;
    role: { name: string; permissions?: string[] };
    branchId: string;
    terminalId: string;
    sessionId: string;
    organizationId?: string;
  };
  error?: string;
}

export interface SessionValidationResponse {
  valid: boolean;
  reason?: string;
}

// -- Settings / Terminal Config ----------------------------------------------

/**
 * Terminal settings as observed by the renderer.
 *
 * Field-by-field parity with the Rust side (Wave 8 H28). The Rust admin-API
 * response is a loose JSON bag — there is no Rust struct to mirror — so this
 * interface enumerates every key either side actually reads:
 *   - Top-level admin-API keys extracted in `pos-tauri/src-tauri/src/terminal_helpers.rs`
 *     (`extract_*_from_terminal_settings_response`, lines 79-310).
 *   - Local-only peripheral keys enumerated in the same file's
 *     `is_local_only_terminal_setting` allowlist (lines 171-198).
 *   - Renderer-only convenience keys read by hooks (`useScale`, `useCustomerDisplay`)
 *     and pages (`App.tsx` flat-map / nested fallbacks).
 *
 * The catch-all index signature is `unknown` (NOT `any`) so accessing an
 * undeclared key forces narrowing at the call site instead of silent widening.
 * To extend, add the field here AND update the matching Rust extractor or
 * allowlist in `terminal_helpers.rs`.
 */
export interface TerminalSettings {
  // -- Admin-API top-level keys (Rust extractor coverage) --------------------
  branch_id?: string;
  branchId?: string;
  organization_id?: string;
  organizationId?: string;
  terminal_id?: string;
  terminalId?: string;
  terminal_type?: string;          // Rust: extract_terminal_type_from_terminal_settings_response
  business_type?: string;          // Renderer-side alias for terminal_type
  businessType?: string;
  ghost_mode_feature_enabled?: boolean;
  ghostModeFeatureEnabled?: boolean;
  pos_operating_mode?: string;     // Rust: extract_pos_operating_mode_from_terminal_settings_response
  operating_mode?: string;         // Renderer-side alias
  operatingMode?: string;
  owner_terminal_id?: string;
  owner_terminal_db_id?: string;
  parent_terminal_id?: string;
  source_terminal_id?: string;
  source_terminal_db_id?: string;
  enabled_features?: string[] | Record<string, unknown>;
  enabledFeatures?: string[] | Record<string, unknown>;

  // -- Local-only peripheral keys (Rust allowlist; never synced to admin) ----
  display_brightness?: number;
  screen_timeout?: number;
  touch_sensitivity?: number;
  audio_enabled?: boolean;
  receipt_auto_print?: boolean;
  auto_print_receipts?: boolean;
  cash_drawer_enabled?: boolean;
  cash_drawer_port?: string;
  barcode_scanner_enabled?: boolean;
  barcode_scanner_port?: string;
  scanner_baud_rate?: number;
  customer_display_enabled?: boolean;
  display_connection_type?: string;
  display_port?: string;
  display_baud_rate?: number;
  display_tcp_port?: number;
  card_reader_enabled?: boolean;
  scale_enabled?: boolean;
  scale_port?: string;
  scale_baud_rate?: number;
  scale_protocol?: string;
  loyalty_card_reader?: boolean;
  wifi_ssid?: string;
  ethernet_enabled?: boolean;

  // -- Syncable system keys --------------------------------------------------
  business_day_start_hour?: number;
  business_day_start?: number;

  // -- Nested `terminal` section (App.tsx fallback shape) --------------------
  terminal?: {
    terminal_id?: string;
    branch_id?: string;
    organization_id?: string;
    terminal_type?: string;
    [key: string]: unknown;
  };

  // -- Flat-map dotted keys (App.tsx + terminal-credentials.ts read these) --
  // The admin API sometimes returns terminal identity nested AND sometimes
  // flat-keyed as 'terminal.<field>'. Bracket access on these keys would
  // otherwise fall through to the catch-all index signature and return
  // `unknown`, breaking the `||` fallback chains in App.tsx:283-294.
  'terminal.terminal_id'?: string;
  'terminal.branch_id'?: string;
  'terminal.organization_id'?: string;

  // Escape hatch tightened from `any` to `unknown` (Wave 8 H28). Bracket
  // access for legacy flat-map keys (e.g. `settings['terminal.terminal_id']`,
  // `settings['hardware.scale_port']`) returns `unknown` and must be narrowed
  // at the call site.
  [key: string]: unknown;
}

export interface UpdateTerminalCredentialsPayload {
  terminalId: string;
  apiKey: string;
  adminUrl?: string;
  adminDashboardUrl?: string;
  branchId?: string;
  organizationId?: string;
  supabaseUrl?: string;
  supabaseAnonKey?: string;
}

export interface AppointmentBridgeListParams {
  date?: string;
  date_from?: string;
  date_to?: string;
  staff_id?: string;
  status?: string;
  include_services?: boolean;
  search?: string;
}

export interface ReservationBridgeListParams {
  date?: string;
  date_from?: string;
  date_to?: string;
  room_id?: string;
  kind?: 'all' | 'table' | 'room';
  status?: string;
  search?: string;
  table_id?: string;
}

export interface ServiceBridgeListParams {
  category_id?: string;
  is_active?: boolean | string;
  search?: string;
}

export interface ServiceCategoryBridgeListParams {
  is_active?: boolean | string;
}

export interface ResourceBridgeListParams {
  resource_type?: string;
  is_active?: boolean | string;
}

export interface RoomBridgeListParams {
  status?: string;
  floor?: number | string;
  room_type?: string;
}

export interface TableBridgeListParams {
  status?: string;
  min_capacity?: number | string;
  max_capacity?: number | string;
}

export interface StaffScheduleListParams {
  /** Without a range the answer is the branch staff only, without shifts. */
  start_date?: string;
  end_date?: string;
  branch_id?: string;
  role?: string;
}

export interface StaffScheduleCheckAvailabilityParams {
  start_time: string;
  end_time: string;
  staff_id?: string;
  service_id?: string;
}

export interface StaffScheduleClockPayload {
  staff_id: string;
  action: "clock_in" | "clock_out";
  pin?: string;
  notes?: string;
}

type SettingsGetInput = string | SettingsGetRequest;
type SettingsSetInput = string | SettingsSetRequest;
type SettingsUpdateLocalInput = string | SettingsUpdateLocalRequest;
type TerminalConfigGetSettingInput = string | TerminalConfigGetSettingRequest;
type AuthSetupPinInput = string | AuthSetupPinRequest;

function buildAuthSetupPinArg(input: AuthSetupPinInput): AuthSetupPinRequest {
  if (typeof input === "string") {
    return { staffPin: input };
  }
  return input;
}

/** Normalize a SettingsGetRequest so only canonical fields are sent to Rust. */
function normalizeSettingsGetRequest(
  req: SettingsGetRequest,
  extraKey?: string,
  extraDefault?: unknown,
): SettingsGetRequest {
  const out: SettingsGetRequest = { ...req };
  // Canonicalize key: settingKey -> key
  if (out.settingKey !== undefined && out.key === undefined) {
    out.key = out.settingKey;
  }
  delete out.settingKey;
  // Canonicalize default: default -> defaultValue
  if (out.default !== undefined && out.defaultValue === undefined) {
    out.defaultValue = out.default;
  }
  delete out.default;
  // Merge extra positional args if the object didn't already have them
  if (typeof extraKey === "string" && out.key === undefined) out.key = extraKey;
  if (extraDefault !== undefined && out.defaultValue === undefined)
    out.defaultValue = extraDefault;
  return out;
}

function buildSettingsGetInvoke(
  request?: SettingsGetInput,
  key?: string,
  defaultValue?: unknown,
): { channel: "get-settings" | "settings:get"; args: unknown[] } {
  // No args → fetch all settings
  if (
    request === undefined &&
    key === undefined &&
    defaultValue === undefined
  ) {
    return { channel: "get-settings", args: [] };
  }

  // String shorthand: settings.get('category', 'key', default?)
  if (typeof request === "string") {
    const args: unknown[] = [request];
    if (key !== undefined) args.push(key);
    if (defaultValue !== undefined) args.push(defaultValue);
    return { channel: "settings:get", args };
  }

  // Object form: normalize aliases then send
  const normalized = normalizeSettingsGetRequest(
    request ?? {},
    key,
    defaultValue,
  );
  return {
    channel: "settings:get",
    args: Object.keys(normalized).length ? [normalized] : [],
  };
}

function buildSettingsSetArgs(
  input: SettingsSetInput,
  value?: unknown,
): unknown[] {
  if (typeof input === "string") {
    return [input, value];
  }

  if (
    value !== undefined &&
    input.value === undefined &&
    input.settingValue === undefined
  ) {
    return [{ ...input, value }];
  }

  return [input];
}

function buildSettingsUpdateLocalArgs(
  input: SettingsUpdateLocalInput,
  value?: unknown,
): unknown[] {
  if (typeof input === "string") {
    return [input, value];
  }

  if ("key" in input) {
    return [input.key, input.value];
  }

  if ("category" in input) {
    return [input.category, input.settings];
  }

  return [{ settingType: input.settingType, settings: input.settings }];
}

function buildTerminalConfigGetSettingArgs(
  input: TerminalConfigGetSettingInput,
  key?: string,
): unknown[] {
  if (typeof input === "string") {
    if (typeof key === "string") {
      return [input, key];
    }
    return [input];
  }

  if (
    typeof key === "string" &&
    input.key === undefined &&
    input.settingKey === undefined
  ) {
    return [{ ...input, key }];
  }

  return [input];
}

function buildDiagnosticsExportArgs(
  options?: DiagnosticsExportOptions,
): unknown[] {
  if (!options) {
    return [];
  }

  const payload: Record<string, unknown> = {};
  if (typeof options.includeLogs === "boolean") {
    payload.includeLogs = options.includeLogs;
  }
  if (typeof options.redactSensitive === "boolean") {
    payload.redactSensitive = options.redactSensitive;
  }
  // The Health view snapshot (shared buildHealthView) becomes the bundle's
  // health_view.json. Only an object is a snapshot, as on Android.
  const healthView: unknown = options.healthView;
  if (
    typeof healthView === "object" &&
    healthView !== null &&
    !Array.isArray(healthView)
  ) {
    payload.healthView = healthView;
  }

  return Object.keys(payload).length ? [payload] : [];
}

function buildQueryString(params?: object): string {
  if (!params) {
    return "";
  }

  const search = new URLSearchParams();

  for (const [key, value] of Object.entries(
    params as Record<string, unknown>,
  )) {
    if (value === undefined || value === null) {
      continue;
    }
    if (typeof value === "string") {
      const trimmed = value.trim();
      if (!trimmed) continue;
      search.set(key, trimmed);
      continue;
    }
    if (typeof value === "boolean" || typeof value === "number") {
      search.set(key, String(value));
    }
  }

  const encoded = search.toString();
  return encoded ? `?${encoded}` : "";
}

function toSyncFinancialQueueId(value: unknown): number {
  if (typeof value === "number" && Number.isFinite(value)) {
    return value;
  }
  if (typeof value === "string") {
    const parsed = Number.parseInt(value, 10);
    if (Number.isFinite(parsed)) {
      return parsed;
    }
  }
  return 0;
}

function toSyncFinancialString(value: unknown, fallback = ""): string {
  return typeof value === "string" ? value : fallback;
}

function toSyncFinancialRetryCount(value: unknown): number {
  if (typeof value === "number" && Number.isFinite(value)) {
    return value;
  }
  if (typeof value === "string") {
    const parsed = Number.parseInt(value, 10);
    if (Number.isFinite(parsed)) {
      return parsed;
    }
  }
  return 0;
}

function toSyncFinancialPayload(value: unknown): string {
  if (typeof value === "string") {
    return value;
  }
  try {
    return JSON.stringify(value ?? {});
  } catch {
    return "{}";
  }
}

function normalizeFinancialQueueItem(
  raw: unknown,
): SyncFinancialQueueItem | null {
  if (!raw || typeof raw !== "object") {
    return null;
  }

  const item = raw as Record<string, unknown>;
  const queueId = toSyncFinancialQueueId(item.queueId ?? item.id);
  const entityType = toSyncFinancialString(item.entityType ?? item.table_name);
  const entityId = toSyncFinancialString(item.entityId ?? item.record_id);
  const operation = toSyncFinancialString(item.operation, "insert");
  const status = toSyncFinancialString(item.status, "failed");
  const retryCount = toSyncFinancialRetryCount(
    item.retryCount ?? item.attempts,
  );
  const lastErrorValue = item.lastError ?? item.error_message;
  const lastError =
    typeof lastErrorValue === "string"
      ? lastErrorValue
      : lastErrorValue == null
        ? null
        : String(lastErrorValue);
  const createdAt = toSyncFinancialString(
    item.createdAt ?? item.created_at,
    new Date().toISOString(),
  );
  const payload = toSyncFinancialPayload(item.payload ?? item.data);
  const parentShiftId = toSyncFinancialString(item.parentShiftId, "");
  const parentShiftSyncStatus = toSyncFinancialString(
    item.parentShiftSyncStatus,
    "",
  );
  const parentShiftQueueStatus = toSyncFinancialString(
    item.parentShiftQueueStatus,
    "",
  );
  const dependencyBlockReason = toSyncFinancialString(
    item.dependencyBlockReason,
    "",
  );
  const parentShiftQueueIdRaw = item.parentShiftQueueId;
  const parentShiftQueueId =
    typeof parentShiftQueueIdRaw === "number"
      ? parentShiftQueueIdRaw
      : typeof parentShiftQueueIdRaw === "string" &&
          parentShiftQueueIdRaw.trim()
        ? Number.parseInt(parentShiftQueueIdRaw, 10)
        : null;

  if (!queueId || !entityType || !entityId) {
    return null;
  }

  return {
    queueId,
    entityType,
    entityId,
    operation,
    status,
    retryCount,
    lastError,
    createdAt,
    payload,
    parentShiftId: parentShiftId || null,
    parentShiftSyncStatus: parentShiftSyncStatus || null,
    parentShiftQueueId:
      parentShiftQueueId != null && Number.isFinite(parentShiftQueueId)
        ? parentShiftQueueId
        : null,
    parentShiftQueueStatus: parentShiftQueueStatus || null,
    dependencyBlockReason: dependencyBlockReason || null,
  };
}

function normalizeFinancialQueueItems(
  raw: unknown,
): SyncFinancialQueueItemsResponse["items"] {
  const source = Array.isArray(raw)
    ? raw
    : raw &&
        typeof raw === "object" &&
        Array.isArray((raw as SyncFinancialQueueItemsResponse).items)
      ? (raw as SyncFinancialQueueItemsResponse).items
      : [];

  return source
    .map(normalizeFinancialQueueItem)
    .filter((item): item is SyncFinancialQueueItem => item !== null);
}

// -- Orders ------------------------------------------------------------------

export interface OrderItem {
  id: string;
  name: string;
  quantity: number;
  price: number;
  notes?: string;
  modifiers?: Array<{ name: string; price: number }>;
}

export interface Order {
  id: string;
  order_number?: string;
  status: string;
  order_type: string;
  items: OrderItem[];
  total: number;
  subtotal: number;
  tax?: number;
  discount?: number;
  payment_status?: string;
  payment_method?: string;
  customer_id?: string;
  customer_name?: string;
  customer_phone?: string;
  driver_id?: string;
  table_id?: string;
  created_at: string;
  updated_at?: string;
  source?: string;
  branch_id?: string;
  staff_id?: string;
  notes?: string;
  sync_status?: string;
}

export interface CreateOrderPayload {
  items: OrderItem[];
  order_type: string;
  payment_method?: string;
  initialPayment?: CreateOrderInitialPayment;
  room_id?: string | null;
  roomId?: string | null;
  customer_id?: string;
  customer_name?: string;
  customer_phone?: string;
  table_id?: string;
  table_number?: string;
  tableNumber?: string;
  table_session_id?: string;
  tableSessionId?: string;
  guest_count?: number;
  guestCount?: number;
  notes?: string;
  discount?: number;
  staff_id?: string;
  driver_id?: string;
}

export interface CreateOrderInitialPayment {
  method: "cash" | "card" | "other" | "room_charge" | "twint";
  payment_method?: "cash" | "card" | "other" | "room_charge" | "twint";
  idempotencyKey?: string;
  metadata?: { provider: 'twint'; confirmation: 'none'; qr_mode: 'shop_sticker' } | { provider: 'twint'; confirmation: 'cashier'; confirmation_action: 'confirm' | 'skip'; qr_mode: 'static_qr_manual' };
  amount: number;
  currency?: string;
  discountAmount?: number;
  cashReceived?: number;
  changeGiven?: number;
  transactionRef?: string;
  paymentOrigin?:
    | "manual"
    | "terminal"
    | "manual_recovery"
    | "sync_reconstructed";
  terminalApproved?: boolean;
  terminalDeviceId?: string;
  staffId?: string;
  staffShiftId?: string;
}

export interface OrderFinancialsUpdateParams {
  quote?: Record<string, unknown>;
  orderId: string;
  totalAmount: number;
  subtotal?: number;
  discountAmount?: number;
  discountPercentage?: number;
  taxAmount?: number;
  deliveryFee?: number;
  tipAmount?: number;
}

export interface EditSettlementOrderUpdates {
  orderType?: "pickup" | "delivery" | "dine-in";
  customerId?: string | null;
  customerName?: string;
  customerPhone?: string;
  customerEmail?: string | null;
  deliveryAddress?: string | null;
  deliveryAddressId?: string | null;
  deliveryLatitude?: number | null;
  deliveryLongitude?: number | null;
  deliveryAddressFingerprint?: string | null;
  deliveryZoneId?: string | null;
  deliveryCity?: string | null;
  deliveryPostalCode?: string | null;
  deliveryFloor?: string | null;
  deliveryNotes?: string | null;
  nameOnRinger?: string | null;
  tableNumber?: string | null;
  driverId?: string | null;
  driverName?: string | null;
  waiterId?: string | null;
  paymentMethod?: string | null;
}

export interface OrderCustomerInfoUpdateParams {
  orderId: string;
  expectedVersion?: number;
  expectedLocalVersion?: number;
  clientEventId?: string;
  customerId?: string | null;
  customerName?: string;
  customerPhone?: string;
  customerEmail?: string | null;
  deliveryAddress?: string;
  deliveryCity?: string | null;
  deliveryZoneId?: string | null;
  deliveryAddressId?: string | null;
  deliveryPostalCode?: string | null;
  deliveryFloor?: string | null;
  deliveryNotes?: string | null;
  nameOnRinger?: string | null;
  deliveryLatitude?: number | null;
  deliveryLongitude?: number | null;
  deliveryAddressFingerprint?: string | null;
}

export interface PickupToDeliveryConversionParams {
  orderId: string;
  customerId?: string | null;
  customerName: string;
  customerPhone: string;
  customerEmail?: string | null;
  deliveryAddress: string;
  deliveryAddressId?: string | null;
  deliveryCity?: string | null;
  deliveryPostalCode?: string | null;
  deliveryFloor?: string | null;
  deliveryNotes?: string | null;
  nameOnRinger?: string | null;
  deliveryLatitude?: number | null;
  deliveryLongitude?: number | null;
  deliveryAddressFingerprint?: string | null;
  deliveryZoneId?: string | null;
  deliveryFee: number;
  totalAmount: number;
}

// -- Sync --------------------------------------------------------------------

export interface SyncStatus {
  unresolvedRemotePayments?: number;
  unresolvedRemotePaymentsPaused?: number;
  /** Native queue ownership signal; it is not proof that an order is synced. */
  syncInProgress?: boolean;
  isOnline: boolean;
  lastSyncAt: string | null;
  pendingChanges: number;
  syncErrors: number;
  remoteAuthPaused?: boolean;
  remoteAuthCode?: string | null;
  remoteAuthReason?: string | null;
  remoteAuthError?: string | null;
  requestedTerminalId?: string | null;
  canonicalTerminalId?: string | null;
  historicalZReportConflicts?: number;
  lastQueueFailure?: {
    queueId: number;
    entityType: string;
    entityId: string;
    operation: string;
    status: string;
    retryCount: number;
    maxRetries: number;
    nextRetryAt?: string | null;
    lastError: string;
    classification: "backpressure" | "transient" | "permanent" | "unknown";
  } | null;
}

export interface NetworkStatus {
  isOnline: boolean;
  type?: string;
  effectiveType?: string;
}

// -- Customer ----------------------------------------------------------------

export interface Customer {
  id: string;
  name: string;
  phone?: string;
  email?: string;
  addresses?: CustomerAddress[];
  coordinates?:
    | { lat: number; lng: number }
    | { type: "Point"; coordinates: [number, number] };
  latitude?: number | null;
  longitude?: number | null;
  total_orders?: number;
  total_spent?: number;
  is_banned?: boolean;
  notes?: string;
  version?: number;
}

export interface CustomerAddress {
  id: string;
  customer_id?: string;
  address: string;
  street?: string;
  street_address?: string;
  city?: string;
  postal_code?: string;
  floor_number?: string;
  notes?: string;
  delivery_notes?: string;
  address_type?: string;
  name_on_ringer?: string | null;
  lat?: number;
  lng?: number;
  latitude?: number | null;
  longitude?: number | null;
  place_id?: string | null;
  google_place_id?: string | null;
  formatted_address?: string | null;
  resolved_street_number?: string | null;
  address_fingerprint?: string | null;
  coordinates?:
    | { lat: number; lng: number }
    | { type: "Point"; coordinates: [number, number] };
  is_default?: boolean;
  version?: number;
}

// -- Payments ----------------------------------------------------------------

export interface RecordPaymentParams {
  includeOutstandingTip?: boolean;
  orderId: string;
  order_id?: string;
  method: "cash" | "card" | "room_charge" | "twint";
  payment_method?: "cash" | "card" | "room_charge" | "twint";
  /** TWINT's cashier confirmation, or a manual card's admission (founder 01/11/2026). */
  metadata?:
    | { provider: 'twint'; confirmation: 'none'; qr_mode: 'shop_sticker' }
    | { provider: 'twint'; confirmation: 'cashier'; confirmation_action: 'confirm' | 'skip'; qr_mode: 'static_qr_manual' }
    | { admission_basis: 'live' | 'cached'; admission_checked_at: string };
  amount: number;
  amount_cents?: number;
  currency?: string;
  discountAmount?: number;
  cashReceived?: number;
  changeGiven?: number;
  transactionRef?: string;
  paymentOrigin?: "manual" | "terminal";
  terminalApproved?: boolean;
  terminalDeviceId?: string;
  staffId?: string;
  staffShiftId?: string;
  tableCollectorShiftId?: string;
  collectedBy?: "cashier_drawer" | "driver_shift";
  tipAmount?: number;
  tip_amount?: number;
  tip_amount_cents?: number;
  tipRecipientRole?: "waiter" | "cashier" | "driver" | "staff";
  tip_recipient_role?: "waiter" | "cashier" | "driver" | "staff";
  tipRecipientStaffId?: string;
  tip_recipient_staff_id?: string;
  tipRecipientStaffShiftId?: string;
  tip_recipient_staff_shift_id?: string;
  tableSessionId?: string;
  table_session_id?: string;
  seatNumber?: number;
  seat_number?: number;
  /**
   * Stable opaque identifier for one collection request. Required at runtime
   * when collectOutstandingBalance is true; reuse it only for the same retry.
   */
  idempotencyKey?: string;
  idempotency_key?: string;
  /** Native must collect the order's live outstanding balance, ignoring a stale renderer amount. */
  collectOutstandingBalance?: boolean;
  /** Opaque generation from getSettlementSnapshot; required for native outstanding collection. */
  expectedSettlementGeneration?: string;
  items?: Array<{
    itemIndex: number;
    itemName?: string;
    itemQuantity?: number;
    itemAmount: number;
    order_item_id?: string;
    item_name?: string;
    item_quantity?: number;
    item_amount?: number;
    item_amount_cents?: number;
    quantity?: number;
  }>;
}

export interface PaymentSettlementRow {
  id: string;
  orderId: string;
  method: string;
  amount: number;
  currency: string;
  status: "completed";
  cashReceived?: number | null;
  changeGiven?: number | null;
  transactionRef?: string | null;
  discountAmount: number;
  paymentOrigin: string;
  terminalApproved: boolean;
  terminalDeviceId?: string | null;
  staffId?: string | null;
  staffShiftId?: string | null;
  syncStatus: string;
  createdAt: string;
  updatedAt: string;
  refundedAmount: number;
  remainingRefundable: number;
  items: unknown[];
  /** Manual TWINT identity, with no provider transaction reference. */
  idempotencyKey?: string | null;
  metadata?: Record<string, unknown> | null;
}

export interface PaymentSettlementSnapshot {
  success: true;
  orderId: string;
  orderTotal: number;
  netPaid: number;
  outstandingAmount: number;
  completedPayments: PaymentSettlementRow[];
  generation: string;
  /** Native exact-original direct EFT result; false means manual reconciliation. */
  unresolvedDirectSale?: {
    tipAllocation?: TipAllocation;
    tableSessionId?: string;
    tableAllocation?: TableAllocation;
    recoverable: boolean;
    requiresReconciliation?: boolean;
    id?: string;
    deviceId?: string;
    amount?: number;
    amountCents?: number;
    currency?: string;
    status?: string;
    terminalReference?: string | null;
    authorizationCode?: string | null;
    cardType?: string | null;
    cardLastFour?: string | null;
  } | null;
  /**
   * Why the till would refuse to cancel this order (founder rule 30/09 and
   * 01/10/2026), asked before the cancel reason; null when it may be
   * cancelled or the ledger could not be read. Absent on older tills.
   */
  cancelRefusal?: 'ORDER_HAS_PAYMENTS' | 'ORDER_PAYMENT_NOT_RECORDED' | null;
}

export interface RecordPaymentFiscalCheckout {
  success: boolean;
  approved: boolean;
  skipped?: boolean;
  deduplicated?: boolean;
  orphanedLocally?: boolean;
  requiresReconciliation?: boolean;
  error?: string;
  transaction?: Record<string, unknown>;
}

export interface RecordPaymentResult extends IpcResult {
  orderId?: string;
  paymentId?: string;
  method?: "cash" | "card" | "room_charge";
  amount?: number;
  paymentApproved?: boolean;
  paymentPersisted?: boolean;
  requiresReconciliation?: boolean;
  fiscalCheckout?: RecordPaymentFiscalCheckout;
  settlement?: Omit<PaymentSettlementSnapshot, "success" | "orderId">;
  /**
   * `PAYMENT_SET_ASIDE_FOR_REVIEW`: an approved card found the order already
   * covered. It was recorded set aside for a manager to give back and is not
   * counted; it is NOT a collection (fix review 30/09/2026).
   */
  errorCode?: string;
  paymentSetAside?: boolean;
  /** `order_already_covered` or `exceeds_amount_due`. */
  reason?: string;
  /** What was still due when it was set aside (`exceeds_amount_due`). */
  amountDue?: number;
  /**
   * `PAYMENT_NOT_SAVED`: the card was charged but the payment could not be
   * saved on this till yet (kept as `unsavedPayment`, the Z holds, "Save
   * payment again" replays it). `PAYMENT_NOT_SAVED_PENDING`: a new tender was
   * refused because a charged payment of the order is not saved; nothing was
   * charged. Never a generic failure (fix review 30/09/2026).
   */
  paymentNotSaved?: boolean;
  amountCents?: number;
  unsavedPayment?: UnsavedChargedPaymentSummary;
  unsavedPayments?: UnsavedChargedPaymentSummary[];
}

/** A card payment this till charged and could not save yet. */
export interface UnsavedChargedPaymentSummary {
  idempotencyKey: string;
  orderId: string;
  method: string;
  amount: number;
  amountCents: number;
  currency: string;
  transactionRef?: string | null;
  /**
   * `single`, `split_portion`, `collect_outstanding` or `new_order_checkout`
   * (a card charged at new-order checkout whose order is not saved yet; its
   * `orderId` is then the checkout's client request id).
   */
  kind: string;
  manualScope?: string | null;
  manualReceiptConfirmed?: boolean;
  shopStickerSelected?: boolean;
  /** When the terminal approved it (RFC 3339). */
  capturedAt: string;
  attempts: number;
  /** False after a refusal no save can change: a manager resolves it on the Z. */
  canSaveAgain: boolean;
}

export interface ListUnsavedPaymentsResult {
  success: boolean;
  payments: UnsavedChargedPaymentSummary[];
}

export interface SaveUnsavedPaymentsParams {
  orderId?: string;
  idempotencyKey?: string;
}

export interface SaveUnsavedPaymentsResult {
  success: boolean;
  saved: number;
  setAside: RecordPaymentResult[];
  unsaved: UnsavedChargedPaymentSummary[];
  results: RecordPaymentResult[];
}

export interface ResolveUnsavedPaymentParams {
  idempotencyKey: string;
  outcome?: "returned_to_customer";
  /** The staff member confirming it (the checked-in cashier or manager). */
  resolvedBy?: string | null;
}

export interface ResolveUnsavedPaymentResult {
  success: boolean;
  idempotencyKey: string;
  orderId?: string | null;
  outcome: "returned_to_customer";
  /** `saved`: its payment row exists after all, nothing to give back. */
  result: "resolved" | "already_resolved" | "saved" | "not_found";
  resolvedAt: string;
  /** Charged payments not saved left on this till, read after the write. */
  remainingUnsavedPayments: number;
}

export interface ResolveSetAsidePaymentParams {
  paymentId: string;
  outcome?: "returned_to_customer" | "excess_returned" | "repair_checked";
  confirmedDueCents?: number;
  /** The staff member confirming it (the checked-in cashier or manager). */
  resolvedBy?: string | null;
}

export interface ResolveSetAsidePaymentResult {
  success: boolean;
  paymentId: string;
  orderId?: string;
  outcome: "returned_to_customer" | "excess_returned" | "repair_checked";
  alreadyResolved: boolean;
  resolvedAt: string;
  returnedCents?: number;
  keptCents?: number;
  /** Unresolved set-aside payments left on this terminal, read after the write. */
  remainingSetAsidePayments?: number;
}

export interface CancelOrderWithApprovalParams {
  orderId: string;
  /** Why the order is cancelled: required, kept on the order and in the audit entry. */
  reason: string;
  tableSessionId?: string;
  clientEventId?: string;
  /** Transient approval input; never persist or include in a sync queue. */
  managerPin?: string;
  manualCancellation?: { generation: string; returnChannel: "cash_drawer" | "bank" };
}

/**
 * "Change driver" from an order's Edit options (founder request, field incident
 * 26/10/2026): the order, its driver earning and the courier's cash move to
 * the driver who carried it. A correction asks for the void-payments approval
 * (REAUTH_REQUIRED); a refusal names its DRIVER_CHANGE_* code.
 */
export interface ChangeOrderDriverParams {
  orderId: string;
  driverId: string;
}

export interface ResolvePaymentBlockerParams {
  orderId: string;
  method: "cash" | "card";
  staffShiftId?: string;
  staffId?: string;
  /**
   * The outstanding amount the operator confirmed, in cents (30/09/2026).
   * The till keys the record `z-record:<order>:<cents>` and refuses it when
   * the balance changed since. The command needs the cash-drawer approval
   * (cashier or manager shift + fresh PIN); nothing is ever charged.
   */
  amountCents?: number;
}

export interface UpdatePaymentMethodResult {
  orderId: string;
  paymentId: string | null;
  paymentMethod: string;
  paymentStatus: string;
  retriedSync?: boolean;
}

export interface EditSettlementCompletedPayment {
  id: string;
  currency?: string | null;
  method: "cash" | "card" | "other" | string;
  amount: number;
  createdAt: string;
  transactionRef?: string | null;
  staffShiftId?: string | null;
  refundedAmount: number;
  remainingRefundable: number;
  /** The delivery platform's settlement row (shared rule R1): never refunded. */
  platformSettlement?: boolean;
}

export interface OrderEditSettlementPreview {
  quotedFinancials?: Partial<OrderFinancialsUpdateParams>;
  metadataOnly?: boolean;
  canonicalExpectedVersion?: number;
  localExpectedVersion?: number;
  success: boolean;
  orderId: string;
  branchId?: string;
  terminalId?: string;
  orderType: string;
  driverId?: string | null;
  isGhostOrder: boolean;
  originalTotal: number;
  nextTotal: number;
  /** Everything the order proved: local rows plus money its status proved
   * that no local row holds (the collect prompt is measured against it). */
  paidTotal: number;
  /** Money the local payment rows hold. */
  ledgerPaidTotal?: number;
  /** The refund due when `requiredAction` is `refund`: what the local rows
   * hold beyond the new total (never proven-but-missing money). */
  refundAmount?: number;
  /** Exact difference from native; optional for older native replies. */
  requiredCollectCents?: number;
  requiredRefundCents?: number;
  allowedMethods?: Array<"cash" | "card">;
  /** Local savepoint proof refused these tenders before money was confirmed. */
  methodRefusals?: Partial<Record<"cash" | "card", string>>;
  delta: number;
  paymentStatus: string;
  paymentMethod: string;
  requiredAction: "none" | "collect" | "refund";
  completedPayments: EditSettlementCompletedPayment[];
  deliverySettlement?: {
    driverCashOwned: boolean;
    driverEarning?: {
      id: string;
      driverId: string;
      staffShiftId?: string | null;
      cashCollected: number;
      cardAmount: number;
      cashToReturn: number;
    } | null;
  };
  /** Who hands a cash refund back by the till's rule (shared rule R2). */
  cashHandlerByRule?: "cashier_drawer" | "driver_shift";
  driverCashAvailableCents?: number;
}

export interface OrderEditSettlementRefund {
  paymentId: string;
  amount: number;
  reason: string;
  /** The tender the refund names (shared rule R5). */
  refundMethod?: "cash" | "card" | "other";
  /**
   * Ignored by the till: a cash refund's handler is its rule (shared rule
   * R2). Kept so older callers still type-check.
   */
  cashHandler?: "cashier_drawer" | "driver_shift";
  staffId?: string;
  staffShiftId?: string;
}

export type OrderEditSettlementAction =
  | { type: "none" }
  | { type: "mark_partial" }
  | {
      type: "collect";
      payments: Array<RecordPaymentParams>;
    }
  | {
      type: "refund";
      refunds: OrderEditSettlementRefund[];
    };

// -- Shifts ------------------------------------------------------------------

export interface OpenShiftParams {
  staffId: string;
  staffName?: string;
  openingCash?: number;
  // Wave 8 FE-medium (W5 C15 follow-up): `organizationId` is accepted by
  // the Rust side (see `shifts.rs::open_shift` tenant-mismatch guard) but
  // was missing from the TypeScript shape. Callers that DO send it (e.g.
  // `StaffShiftModal`) lose type safety without the declaration.
  branchId: string;
  terminalId: string;
  organizationId?: string;
  roleType?: string;
  startingAmount?: number;
}

export interface CloseShiftParams {
  shiftId: string;
  closingCash: number;
  closedBy?: string;
  paymentAmount?: number;
  expectedDriverKeptTips?: number;
  expectedDriverPayout?: number;
  expectedWaiterKeptTips?: number;
  expectedWaiterPayout?: number;
}

export type ShiftCloseResult = IpcResult<ShiftCloseFigures> & ShiftCloseFigures;
export type ShiftSummaryResult = ShiftSummaryPayload & { data?: ShiftSummaryPayload };

export interface ShiftPrintCheckoutParams {
  shiftId: string;
  roleType?: string;
  terminalName?: string;
  snapshotCheckOutTime?: string;
  expectedAmount?: number;
  closingAmount?: number;
  varianceAmount?: number;
}

export interface ShiftCheckInEligibility {
  requiresCashierFirst: boolean;
  hasCashierForBusinessDay: boolean;
  businessDayStartAt?: string | null;
}

export interface RecordExpenseParams {
  shiftId: string;
  amount: number;
  expenseType: string;
  description?: string;
  receiptNumber?: string;
}

export interface DeleteShiftExpenseParams {
  expenseId: string;
  shiftId: string;
}

export interface ShiftSyncState {
  shiftId: string;
  shiftSyncStatus: string;
  queueStatus: string | null;
  lastError?: string | null;
  retryCount: number;
  nextRetryAt?: string | null;
  queueCreatedAt?: string | null;
  queueUpdatedAt?: string | null;
}

export interface RecordStaffPaymentParams {
  cashierShiftId: string;
  paidToStaffId: string;
  amount: number;
  paymentType: string;
  notes?: string;
}

export interface UpdateStaffPaymentParams {
  paymentId: string;
  cashierShiftId: string;
  paidToStaffId: string;
  amount: number;
  paymentType: string;
  notes?: string;
}

export interface DeleteStaffPaymentParams {
  paymentId: string;
  cashierShiftId: string;
}

// -- Menu --------------------------------------------------------------------

export interface MenuCategory {
  id: string;
  name: string;
  sort_order: number;
  is_active: boolean;
}

export interface MenuUpdatePayload {
  id: string;
  [key: string]: any;
}

// -- Modules -----------------------------------------------------------------

export interface ModuleSyncResponse {
  success: boolean;
  modules: Array<{
    id: string;
    name: string;
    is_enabled: boolean;
    plan_required?: string;
  }>;
  disabled_module_ids: string[];
  sync_timestamp: string;
  is_incremental: boolean;
}

// -- ECR (Payment Terminals) -------------------------------------------------

type TipAllocation = Pick<RecordPaymentParams, "tipAmount" | "tipRecipientRole" | "tipRecipientStaffId" | "tipRecipientStaffShiftId">;

interface TableAllocation {
  seatNumber: number | null;
  items: Array<{ orderItemId: string; quantity: number; amountCents: number }>;
}

export interface EcrPaymentOptions {
  tableAllocation?: TableAllocation;
  tipAllocation?: TipAllocation;
  tableSessionId?: string;
  deviceId?: string;
  orderId?: string;
  /** A split's first portion of a new order: the SALE is bound to its checkout until the order exists. */
  checkoutRequestId?: string;
  tipAmount?: number;
  currency?: string;
  reference?: string;
}

export interface EcrRefundOptions {
  deviceId?: string;
  orderId?: string;
  originalTransactionId?: string;
  currency?: string;
}

export interface EcrDiscoveredDevice {
  name: string;
  deviceType: string;
  connectionType: string;
  connectionDetails: Record<string, unknown>;
  manufacturer?: string;
  model?: string;
  isConfigured: boolean;
  isSupported: boolean;
  unsupportedReason?: string;
  discoverySource?: string;
}

export interface EcrDiscoveryResponse {
  devices: EcrDiscoveredDevice[];
  warnings?: string[];
}

/**
 * `ecr:get-device-admission` (founder rule 08/10/2026). A card terminal is
 * admitted only while a payment plugin is licensed and configured for the
 * branch; a cash register only while MyData is in `fiscal_device` mode with
 * status `connected`. `refresh: true` re-fetches both server answers first
 * (a network failure keeps the last known answer); never fetched = not admitted.
 */
export interface EcrDeviceAdmissionResult {
  success: boolean;
  cardTerminal: {
    admitted: boolean;
    fetchedAt: string | null;
    organizationId: string | null;
    branchId: string | null;
    terminalId: string | null;
  };
  cashRegister: {
    admitted: boolean;
    fetchedAt: string | null;
    mode: string | null;
    status: string | null;
  };
  error?: string;
}

// -- Cap Driver setup assistance ---------------------------------------------

/**
 * The only two operations `ecr:cap-setup` accepts. `status` is a read-only
 * Windows query; `open_installer` downloads the pinned official vendor package
 * and launches the vendor's own installer elevated and visible.
 *
 * No path, URL, or command line crosses this boundary — the renderer picks an
 * action and nothing else. The native side re-validates and rejects anything
 * outside this list.
 */
export const CAP_SETUP_ACTIONS = ["status", "open_installer"] as const;
export type CapSetupAction = (typeof CAP_SETUP_ACTIONS)[number];

export interface CapSetupSettings {
  capturePath?: string;
  outputPath?: string;
  /** Absent when the service INI names a code page the POS does not support. */
  fileEncoding?: "utf-8" | "windows-1253";
}

export interface CapSetupTarget {
  type: "network" | "usb_serial";
  host?: string;
  serial_port?: string;
  baud_rate?: number;
}

export interface CapSetupResult {
  success: boolean;
  platformSupported: boolean;
  serviceInstalled: boolean;
  serviceRunning: boolean;
  /** A launch is never a completed installation. */
  installerLaunched?: boolean;
  code?: string;
  /**
   * Only ever the allow-listed folder/encoding fields read from an installed
   * service's own INI. Device keys, device ids and cashier serial numbers are
   * never read, so they can never appear here.
   */
  settings?: CapSetupSettings;
  target?: CapSetupTarget;
}

export interface CapDiscoveryResult {
  success: boolean;
  candidates: Array<{
    host: string;
    detectedFamily: "rbs_mat";
    label: "MAT ECR";
    verification: "network_only";
  }>;
  code?: string;
}

// -- Window / Update ---------------------------------------------------------

export interface WindowState {
  isMaximized: boolean;
  isFullScreen: boolean;
}

export interface WindowPosition {
  x: number;
  y: number;
}

export interface UpdateState {
  checking: boolean;
  available: boolean;
  downloading: boolean;
  ready: boolean;
  error: string | null;
  progress: number;
  // Wave 5 H: `updateInfo` was typed as `any`, which masked any Rust
  // contract drift at the IPC boundary. It is now bound to the
  // canonical `UpdateInfo` shape from `update-contracts.ts` so TS
  // errors surface when the Rust side changes its payload.
  updateInfo: UpdateInfo | null;
  downloadedVersion?: string | null;
  downloadedArtifactPath?: string | null;
  installPending?: boolean;
  installingVersion?: string | null;
}

// -- Printer -----------------------------------------------------------------

export interface PrinterConfig {
  id: string;
  name: string;
  type: string;
  connectionType: string;
  address?: string;
  port?: number;
  receiptTemplate?: "classic" | "modern";
  fontType?: "a" | "b";
  layoutDensity?: "compact" | "balanced" | "spacious";
  headerEmphasis?: "normal" | "strong";
  isDefault?: boolean;
  roles?: string[];
}

// ============================================================================
// PlatformBridge Interface
// ============================================================================

/**
 * The canonical interface for all backend commands.
 *
 * Each namespace mirrors the IPC channel naming used by the Rust command surface.
 * Implementations convert calls to the native invoke mechanism.
 *
 * Every method required by renderer consumers is represented here.
 */
export type WindowsSettingsSection = 'display' | 'sound' | 'touch' | 'power';

export interface PlatformBridge {
  // -- App lifecycle ---------------------------------------------------------
  app: {
    shutdown(): Promise<void>;
    restart(): Promise<void>;
    getVersion(): Promise<any>;
    getShutdownStatus(): Promise<{ shuttingDown: boolean }>;
  };

  // -- System ----------------------------------------------------------------
  system: {
    getInfo(): Promise<{ platform: string; arch: string; version: string }>;
    openExternalUrl(
      url: string,
    ): Promise<{ success: boolean; host: string; scheme: string }>;
    openSettings(section: WindowsSettingsSection): Promise<{ success: boolean; section: WindowsSettingsSection }>;
  };

  // -- Auth ------------------------------------------------------------------
  auth: {
    login(pin: string): Promise<AuthLoginResponse>;
    logout(): Promise<void>;
    getCurrentSession(): Promise<any>;
    validateSession(): Promise<SessionValidationResponse>;
    hasPermission(permission: string): Promise<boolean>;
    getSessionStats(): Promise<any>;
    setupPin(request: AuthSetupPinInput): Promise<IpcResult>;
    confirmPrivilegedAction(
      request: PrivilegedActionConfirmRequest,
    ): Promise<PrivilegedActionConfirmResponse>;
  };

  // -- Secure session blob (Wave 1 C6) ---------------------------------------
  //
  // Renderer-side authenticated session (user object including sessionId /
  // staffId / branchId / organizationId) persisted through the OS keyring
  // rather than `localStorage`. `get()` returns the raw JSON string or
  // `null` when no session is stored; the caller is responsible for
  // `JSON.parse`ing on read and `JSON.stringify`ing on write.
  secureSession: {
    get(): Promise<string | null>;
    set(payload: string): Promise<void>;
    clear(): Promise<void>;
    /** The stored sign-in did not outlive the last run of the till; not a sign-out. */
    expire(): Promise<void>;
  };

  // -- Staff auth ------------------------------------------------------------
  staffAuth: {
    authenticatePin(pin: string): Promise<IpcResult>;
    verifyCheckInPin(
      request: StaffCheckInPinVerifyRequest,
    ): Promise<StaffCheckInPinVerifyResponse>;
    resolveQr(request: { qrCode: string }): Promise<{
      success: boolean;
      staff?: {
        id: string;
        staff_code?: string | null;
        name?: string | null;
        branch_id?: string | null;
      };
      error?: string;
    }>;
    /**
     * Pull the staff directory (with currentShift busy-elsewhere info)
     * from the admin dashboard and persist it into the local staff auth
     * cache. Safe to call on a poll interval or UI open. If branchId is
     * omitted, the Rust side resolves it from the keyring.
     */
    refreshDirectory(args?: { branchId?: string }): Promise<{
      success: boolean;
      branchId?: string;
      staffCount?: number;
      syncedAt?: string;
      /** Terminal id this POS resolved from the keyring at fetch time. */
      currentTerminalId?: string;
      /**
       * Start of this terminal's CURRENT business day (its last Z). Compare a
       * shift's `checkedInAt` against it to tell today's shift from one left
       * open weeks ago. A boundary, not a wall-clock age limit — a business day
       * may legitimately run for days.
       */
      businessDayStartAt?: string | null;
      /** Full staff payload as returned by the admin endpoint. */
      staff?: Array<{
        id: string;
        name?: string;
        roleId?: string | null;
        roleName?: string | null;
        roleDisplayName?: string | null;
        roleIsCustom?: boolean | null;
        roles?: Array<{
          id: string;
          name: string;
          displayName: string;
          color: string;
          isPrimary: boolean;
          isCustom?: boolean | null;
        }>;
        canLoginPos?: boolean;
        hasPin?: boolean;
        isActive?: boolean;
        currentShift?: {
          shiftId: string;
          terminalId?: string | null;
          /** The parent Main of a satellite till; a shift on our own satellite is not "elsewhere". */
          parentTerminalId?: string | null;
          terminalName?: string;
          role?: string;
          checkedInAt?: string;
          totalOrdersCount?: number | null;
          totalSalesAmount?: number | null;
          openingCashAmount?: number | null;
        } | null;
      }>;
      /** Pre-filtered convenience list: staff IDs busy on another terminal. */
      busyElsewhereStaffIds?: string[];
    }>;
    getSession(): Promise<any>;
    getCurrent(): Promise<any>;
    hasPermission(permission: string): Promise<boolean>;
    hasAnyPermission(permissions: string[]): Promise<boolean>;
    logout(): Promise<void>;
    validateSession(): Promise<SessionValidationResponse>;
    trackActivity(): Promise<void>;
  };

  // -- Orders ----------------------------------------------------------------
  orders: {
    getAll(): Promise<Order[]>;
    getById(orderId: string): Promise<Order | null>;
    getDriverCashForNotice(orderId: string): Promise<DriverCashForNotice | null>;
    getByCustomerPhone(phone: string): Promise<any>;
    create(payload: CreateOrderPayload): Promise<IpcResult<Order>>;
    createWithInitialPayment(
      payload: CreateOrderPayload,
    ): Promise<IpcResult<Order>>;
    updateStatus(
      orderId: string,
      status: string,
      extra?: { cancellationReason?: string; cancelledAt?: string } | string,
    ): Promise<IpcResult>;
    updateItems(orderId: string, items: OrderItem[], context?: { orderNotes?: string; expectedVersion?: number; expectedLocalVersion?: number; tableSessionId?: string; tableId?: string; clientEventId?: string; orderUpdates?: Partial<EditSettlementOrderUpdates>; financials?: Partial<OrderFinancialsUpdateParams> }): Promise<IpcResult>;
    previewEditSettlement(payload: {
      orderId: string;
      client_event_id?: string;
      expected_version?: number;
      expected_local_version?: number;
      expectedLocalVersion?: number;
      items: OrderItem[];
      orderNotes?: string;
      financials?: Partial<OrderFinancialsUpdateParams>;
      orderUpdates?: Partial<EditSettlementOrderUpdates>;
    }): Promise<OrderEditSettlementPreview>;
    applyEditSettlement(payload: {
      orderId: string;
      client_event_id?: string;
      expected_version?: number;
      expected_local_version?: number;
      items: OrderItem[];
      orderNotes?: string;
      financials?: Partial<OrderFinancialsUpdateParams>;
      orderUpdates?: Partial<EditSettlementOrderUpdates>;
      action: OrderEditSettlementAction;
    }, prepareRefund?: boolean): Promise<IpcResult>;
    /**
     * Replace the till's copy of one order with the server's canonical order
     * (the refusal's "Refresh the order"). Refused while something of the
     * order waits to be sent or when the recorded money differs.
     */
    refreshFromServer(orderId: string): Promise<{ success: boolean; orderId?: string; refreshed?: string[] }>;
    /** One fixed-code support event for an edit refusal the renderer decided. */
    reportEditRefusal(payload: { refusal: string; field?: string }): Promise<unknown>;
    updateCustomerInfo(
      payload: OrderCustomerInfoUpdateParams | { updates: OrderCustomerInfoUpdateParams[] },
    ): Promise<IpcResult>;
    convertPickupToDelivery(
      payload: PickupToDeliveryConversionParams,
    ): Promise<IpcResult>;
    updateFinancials(payload: OrderFinancialsUpdateParams): Promise<IpcResult>;
    delete(orderId: string): Promise<IpcResult>;
    saveFromRemote(order: any): Promise<IpcResult>;
    saveForRetry(order: any): Promise<IpcResult>;
    getRetryQueue(): Promise<any[]>;
    processRetryQueue(): Promise<IpcResult>;
    approve(orderId: string, estimatedTime?: number): Promise<OrderApprovalResult>;
    decline(orderId: string, reason: string): Promise<IpcResult>;
    assignDriver(
      orderId: string,
      driverId: string,
      notes?: string,
    ): Promise<IpcResult>;
    /**
     * Cancel an order that still owes money, with a reason (item D1,
     * 30/09/2026): needs the cash-drawer approval (cashier or manager shift
     * + fresh PIN) and writes an audit entry. Nothing is charged.
     */
    /** Change the driver of a delivery order (driver earning and courier cash follow). */
    changeDriver(params: ChangeOrderDriverParams): Promise<IpcResult>;
    cancelWithApproval(params: CancelOrderWithApprovalParams): Promise<IpcResult>;
    resetToActive(orderId: string): Promise<IpcResult>;
    notifyPlatformReady(orderId: string): Promise<PlatformReadyResult>;
    updatePreparation(
      orderId: string,
      stage: string,
      progress: number,
      message?: string,
    ): Promise<IpcResult>;
    updateType(orderId: string, orderType: string): Promise<IpcResult>;
    fetchItemsFromSupabase(orderId: string): Promise<IpcResult>;
    getConflicts(): Promise<any[]>;
    resolveConflict(
      conflictId: string,
      strategy: string,
      data?: any,
    ): Promise<IpcResult>;
    forceSyncRetry(orderId: string): Promise<IpcResult>;
    getRetryInfo(orderId: string): Promise<any>;
    /** This till's retail quantities in orders the server has not received yet. */
    getUnsyncedRetailQuantities(): Promise<UnsyncedRetailQuantitiesResult>;
    clearAll(): Promise<IpcResult>;
  };

  // -- Payments --------------------------------------------------------------
  payments: {
    updatePaymentStatus(
      orderId: string,
      status: string,
      method?: string,
    ): Promise<IpcResult>;
    updatePaymentMethod(
      orderId: string,
      method: "cash" | "card",
      paymentId?: string | null,
    ): Promise<IpcResult<UpdatePaymentMethodResult>>;
    printReceipt(receiptData: any, type?: string): Promise<IpcResult>;
    printKitchenTicket(ticketData: any): Promise<IpcResult>;
    recordPayment(params: RecordPaymentParams): Promise<RecordPaymentResult>;
    voidPayment(
      paymentId: string,
      reason: string,
      voidedBy?: string,
      staffShiftId?: string,
    ): Promise<IpcResult>;
    /**
     * "Money given back to the customer" for a payment set aside as a
     * possible duplicate. Needs the cash-drawer PIN confirmation.
     */
    resolveSetAsidePayment(
      params: ResolveSetAsidePaymentParams,
    ): Promise<ResolveSetAsidePaymentResult>;
    /** Card payments charged on this till and not saved yet (one order, or all). */
    listUnsavedPayments(orderId?: string): Promise<ListUnsavedPaymentsResult>;
    /** "Save payment again": the same writes and keys, no new charge. */
    saveUnsavedPayments(
      params: SaveUnsavedPaymentsParams,
    ): Promise<SaveUnsavedPaymentsResult>;
    /**
     * "Money given back to the customer" for a charged payment not saved.
     * Needs the cash-drawer PIN confirmation.
     */
    resolveUnsavedPayment(
      params: ResolveUnsavedPaymentParams,
    ): Promise<ResolveUnsavedPaymentResult>;
    getOrderPayments(orderId: string): Promise<any[]>;
    getSettlementSnapshot(orderId: string): Promise<PaymentSettlementSnapshot>;
    getReceiptPreview(orderId: string): Promise<IpcResult<{ html: string }>>;
    getPaidItems(orderId: string): Promise<any[]>;
    printSplitReceipt(paymentId: string): Promise<IpcResult>;
  };

  receipt: {
    samplePreview(
      payload?: ReceiptSamplePreviewRequest,
    ): Promise<ReceiptSamplePreviewResponse>;
  };

  // -- Sync ------------------------------------------------------------------
  sync: {
    getStatus(): Promise<SyncStatus>;
    force(): Promise<void>;
    getNetworkStatus(scope?: 'closeout'): Promise<NetworkStatus & { ready?: boolean | null }>;
    getInterTerminalStatus(): Promise<any>;
    clearAll(): Promise<IpcResult>;
    clearFailed(): Promise<IpcResult>;
    clearOldOrders(): Promise<IpcResult>;
    clearAllOrders(): Promise<IpcResult>;
    cleanupDeletedOrders(): Promise<IpcResult>;
    getFinancialStats(): Promise<any>;
    getFailedFinancialItems(limit?: number, orderId?: string): Promise<SyncFinancialQueueItem[]>;
    retryFinancialItem(syncId: number | string): Promise<IpcResult>;
    retryAllFailedFinancial(options?: { incomingOnly?: boolean }): Promise<IpcResult>;
    getUnsyncedFinancialSummary(): Promise<{ totalUnsynced: number; closeoutPending: number }>;
    validateFinancialIntegrity(): Promise<SyncFinancialIntegrityResponse>;
    requeueOrphanedFinancial(): Promise<IpcResult>;
    testParentConnection(): Promise<IpcResult>;
    rediscoverParent(): Promise<IpcResult>;
    validatePendingOrders(): Promise<SyncValidatePendingOrdersResponse>;
    removeInvalidOrders(
      orderIds: string[],
    ): Promise<SyncRemoveInvalidOrdersResponse>;
    fetchSuppliers(): Promise<any>;
    fetchAnalytics(): Promise<any>;
    fetchOrders(options?: any): Promise<any>;
    fetchRooms(options?: any): Promise<any>;
    updateRoomStatus(roomId: string, status: string): Promise<any>;
    fetchDriveThru(options?: any): Promise<any>;
    updateDriveThruOrderStatus(orderId: string, status: string): Promise<any>;
  };

  // -- Customers -------------------------------------------------------------
  customers: {
    invalidateCache(phone: string): Promise<void>;
    getCacheStats(): Promise<any>;
    clearCache(): Promise<void>;
    /**
     * `cacheOnly` reads this terminal's customer cache without any network
     * request (used by Caller ID so a known caller appears offline).
     */
    lookupByPhone(
      phone: string,
      options?: { cacheOnly?: boolean },
    ): Promise<Customer | null>;
    lookupById(customerId: string): Promise<Customer | null>;
    /**
     * `cacheOnly` searches this terminal's customer cache by name, email or
     * phone without any network request (the search modal's offline answer).
     */
    search(query: string, options?: { cacheOnly?: boolean }): Promise<Customer[]>;
    create(data: Partial<Customer>): Promise<IpcResult<Customer>>;
    update(
      customerId: string,
      updates: Partial<Customer>,
      currentVersion: number,
    ): Promise<IpcResult>;
    updateBanStatus(customerId: string, isBanned: boolean): Promise<IpcResult>;
    addAddress(
      customerId: string,
      address: Partial<CustomerAddress>,
    ): Promise<IpcResult>;
    updateAddress(
      addressId: string,
      updates: Partial<CustomerAddress>,
      currentVersion: number,
    ): Promise<IpcResult>;
    deleteAddress(customerId: string, addressId: string): Promise<IpcResult>;
    resolveConflict(
      conflictId: string,
      strategy: string,
      data?: any,
    ): Promise<IpcResult>;
    getConflicts(filters?: any): Promise<any[]>;
  };

  // -- Settings --------------------------------------------------------------
  settings: {
    get(
      request?: SettingsGetInput,
      key?: string,
      defaultValue?: unknown,
    ): Promise<unknown>;
    getLocal(key?: string): Promise<any>;
    updateLocal(
      request: SettingsUpdateLocalInput,
      value?: unknown,
    ): Promise<IpcResult>;
    set(request: SettingsSetInput, value?: unknown): Promise<IpcResult>;
    getDiscountMax(): Promise<number>;
    setDiscountMax(percentage: number): Promise<IpcResult>;
    getTaxRate(): Promise<number>;
    setTaxRate(percentage: number): Promise<IpcResult>;
    getLanguage(): Promise<string>;
    setLanguage(lang: string): Promise<IpcResult>;
    getAdminUrl(): Promise<string | null>;
    getPosApiKey(): Promise<string | null>;
    getCredentialStatus(): Promise<SettingsCredentialStatus>;
    clearConnection(): Promise<IpcResult>;
    updateTerminalCredentials(
      payload: UpdateTerminalCredentialsPayload,
    ): Promise<IpcResult>;
    isConfigured(): Promise<SettingsConfiguredResponse>;
    getResetStatus(): Promise<ResetStatus | null>;
    factoryReset(): Promise<ResetStartResponse>;
  };

  // -- Terminal config -------------------------------------------------------
  terminalConfig: {
    getSettings(): Promise<TerminalSettings>;
    getSetting(
      request: TerminalConfigGetSettingInput,
      key?: string,
    ): Promise<unknown>;
    getBranchId(): Promise<string>;
    getTerminalId(): Promise<string>;
    refresh(): Promise<IpcResult>;
    getOrganizationId(): Promise<string>;
    getBusinessType(): Promise<string>;
    getFullConfig(): Promise<TerminalRuntimeConfig>;
    syncFromAdmin(): Promise<IpcResult<{ config?: TerminalRuntimeConfig }>>;
  };

  appointments: {
    list(
      params?: AppointmentBridgeListParams,
    ): Promise<AdminApiBridgeResponse<any>>;
    get(appointmentId: string): Promise<AdminApiBridgeResponse<any>>;
    create(
      payload: Record<string, unknown>,
    ): Promise<AdminApiBridgeResponse<any>>;
    updateStatus(
      appointmentId: string,
      payload: Record<string, unknown>,
    ): Promise<AdminApiBridgeResponse<any>>;
  };

  reservations: {
    list(
      params?: ReservationBridgeListParams,
    ): Promise<AdminApiBridgeResponse<any>>;
    get(reservationId: string): Promise<AdminApiBridgeResponse<any>>;
    create(
      payload: Record<string, unknown>,
    ): Promise<AdminApiBridgeResponse<any>>;
    update(
      reservationId: string,
      payload: Record<string, unknown>,
    ): Promise<AdminApiBridgeResponse<any>>;
  };

  services: {
    list(
      params?: ServiceBridgeListParams,
    ): Promise<AdminApiBridgeResponse<any>>;
    categories(
      params?: ServiceCategoryBridgeListParams,
    ): Promise<AdminApiBridgeResponse<any>>;
  };

  resources: {
    list(
      params?: ResourceBridgeListParams,
    ): Promise<AdminApiBridgeResponse<any>>;
  };

  rooms: {
    list(params?: RoomBridgeListParams): Promise<AdminApiBridgeResponse<any>>;
  };

  tables: {
    list(params?: TableBridgeListParams): Promise<AdminApiBridgeResponse<any>>;
    get(tableId: string): Promise<AdminApiBridgeResponse<any>>;
    floorPlans(): Promise<AdminApiBridgeResponse<any>>;
    updateStatus(
      tableId: string,
      status: string,
      workflow?: Record<string, unknown>,
    ): Promise<AdminApiBridgeResponse<any>>;
  };

  staffSchedule: {
    list(params: StaffScheduleListParams): Promise<AdminApiBridgeResponse<any>>;
    checkAvailability(
      params: StaffScheduleCheckAvailabilityParams,
    ): Promise<AdminApiBridgeResponse<any>>;
    clock(
      payload: StaffScheduleClockPayload,
    ): Promise<AdminApiBridgeResponse<any>>;
  };

  // -- Shifts ----------------------------------------------------------------
  shifts: {
    open(params: OpenShiftParams): Promise<IpcResult>;
    close(params: CloseShiftParams): Promise<ShiftCloseResult>;
    pendingCashReturns(): Promise<any>;
    /** This Main's phone shifts (founder rule 13/10/2026); never cached natively. */
    unitReadiness(since?: string | null): Promise<AdminApiBridgeResponse<unknown>>;
    remoteCheckout(params: {
      shiftId: string;
      action: "preview" | "close";
      sourceRole?: "waiter" | "server";
      countedCash?: number;
      closedBy?: string | null;
    }): Promise<any>;
    recordSatelliteHandover(params: {
      branchId: string;
      terminalId: string;
      satelliteShiftId: string;
      openingCash: number;
      countedCash: number;
      figuresVersion?: 2;
      currency: string;
      closedBy?: string | null;
    }): Promise<any>;
    printCheckout(params: ShiftPrintCheckoutParams): Promise<IpcResult>;
    getActive(staffId: string): Promise<any>;
    getActiveForBranch(branchId: string): Promise<any[]>;
    getById(shiftId: string): Promise<any>;
    canLendAuthority(shiftId: string): Promise<boolean>;
    getSyncState(shiftId: string): Promise<ShiftSyncState>;
    getActiveByTerminal(branchId: string, terminalId: string): Promise<any>;
    getActiveByTerminalLoose(terminalId: string): Promise<any>;
    getActiveCashierByTerminal(
      branchId: string,
      terminalId: string,
    ): Promise<any>;
    getCheckInEligibility(
      branchId: string,
      terminalId: string,
    ): Promise<ShiftCheckInEligibility>;
    getActiveCashierByTerminalLoose(terminalId: string): Promise<any>;
    getSummary(
      shiftId: string,
      options?: { skipBackfill?: boolean },
    ): Promise<ShiftSummaryResult>;
    recordExpense(params: RecordExpenseParams): Promise<IpcResult>;
    deleteExpense(params: DeleteShiftExpenseParams): Promise<IpcResult>;
    getExpenses(shiftId: string): Promise<any[]>;
    recordStaffPayment(params: RecordStaffPaymentParams): Promise<IpcResult>;
    updateStaffPayment(params: UpdateStaffPaymentParams): Promise<IpcResult>;
    deleteStaffPayment(params: DeleteStaffPaymentParams): Promise<IpcResult>;
    getStaffPayments(cashierShiftId: string): Promise<any[]>;
    getStaffPaymentsByStaff(params: any): Promise<any[]>;
    getStaffPaymentTotalForDate(staffId: string, date: string): Promise<any>;
    getScheduledShifts(params: any): Promise<any[]>;
    getTodayScheduledShifts(branchId: string): Promise<any[]>;
    backfillDriverEarnings(params: {
      shiftId?: string;
      date?: string;
    }): Promise<IpcResult>;
  };

  // -- Drivers ---------------------------------------------------------------
  drivers: {
    recordEarning(params: any): Promise<IpcResult>;
    getEarnings(shiftId: string): Promise<any[]>;
    getShiftSummary(shiftId: string): Promise<any>;
    getActive(branchId: string): Promise<any[]>;
  };

  // -- Delivery zones --------------------------------------------------------
  deliveryZones: {
    trackValidation(data: any): Promise<IpcResult>;
    getAnalytics(filters?: any): Promise<any>;
    requestOverride(data: any): Promise<IpcResult>;
    cacheRefresh(payload?: {
      branchId?: string;
      branch_id?: string;
    }): Promise<IpcResult>;
    validateLocal(payload: any): Promise<any>;
  };

  // -- Local address cache ----------------------------------------------------
  address: {
    searchLocal(payload: {
      query: string;
      branchId?: string;
      branch_id?: string;
      limit?: number;
    }): Promise<any>;
    upsertLocalCandidate(payload: Record<string, unknown>): Promise<IpcResult>;
  };

  // -- Reports ---------------------------------------------------------------
  reports: {
    getTodayStatistics(params: { branchId: string }): Promise<any>;
    getSalesTrend(params: { branchId: string; days: number }): Promise<any>;
    getTopItems(params: {
      branchId: string;
      date?: string;
      limit?: number;
    }): Promise<any>;
    getWeeklyTopItems(params: {
      branchId: string;
      limit?: number;
    }): Promise<any>;
    getHourlySales(params: { branchId: string; date?: string }): Promise<any>;
    getPaymentMethodBreakdown(params: {
      branchId: string;
      date?: string;
    }): Promise<any>;
    getOrderTypeBreakdown(params: {
      branchId: string;
      date?: string;
    }): Promise<any>;
    generateZReport(params: { branchId: string; date?: string }): Promise<any>;
    getEndOfDayStatus(params: {
      branchId: string;
    }): Promise<EndOfDayStatusResponse>;
    getDailyStaffPerformance(params: {
      branchId: string;
      date?: string;
    }): Promise<any>;
    printZReport(params: {
      zReportId?: string;
      snapshot?: any;
      terminalName?: string;
    }): Promise<IpcResult>;
    resolvePaymentBlocker(
      params: ResolvePaymentBlockerParams,
    ): Promise<IpcResult>;
    submitZReport(params: {
      branchId: string;
      date?: string;
    }): Promise<ZReportSubmitResponse>;
    /**
     * The stored Zs of this till (`z_reports`), newest first: the last 30
     * days (at most 50) or, with both dates, that business-date range.
     */
    listZReports(params?: ZReportListParams): Promise<ZReportListResponse>;
    /** One stored Z by its `z_reports` id. */
    getZReport(params: { zReportId: string }): Promise<ZReportGetResponse>;
  };

  // -- Menu ------------------------------------------------------------------
  menu: {
    sync(): Promise<any>;
    getCategories(): Promise<MenuCategory[]>;
    getSubcategories(): Promise<any[]>;
    getIngredients(): Promise<any[]>;
    getSubcategoryIngredients(subcategoryId: string): Promise<any[]>;
    getCombos(): Promise<any[]>;
    updateCategory(id: string, updates: any): Promise<IpcResult>;
    updateSubcategory(id: string, updates: any): Promise<IpcResult>;
    updateIngredient(id: string, updates: any): Promise<IpcResult>;
    updateCombo(id: string, updates: any): Promise<IpcResult>;
    triggerCheckForUpdates(): Promise<void>;
  };

  // -- Printer ---------------------------------------------------------------
  printer: {
    listJobs(params?: PrintQueueListOptions): Promise<PrintQueueSnapshot>;
    listSystemPrinters(): Promise<any[]>;
    scanNetwork(): Promise<any[]>;
    scanBluetooth(): Promise<any[]>;
    discover(types?: string[]): Promise<PrinterConfig[]>;
    add(config: Partial<PrinterConfig>): Promise<IpcResult>;
    update(
      printerId: string,
      updates: Partial<PrinterConfig>,
    ): Promise<IpcResult>;
    remove(printerId: string): Promise<IpcResult>;
    getAll(): Promise<PrinterConfig[]>;
    get(printerId: string): Promise<PrinterConfig | null>;
    getStatus(printerId: string): Promise<any>;
    getAllStatuses(): Promise<any>;
    submitJob(job: any): Promise<IpcResult>;
    cancelJob(jobId: string): Promise<PrintQueueCancelJobResult>;
    cancelAllJobs(params?: PrintQueueCancelAllOptions): Promise<PrintQueueCancelAllResult>;
    pauseQueue(params?: PrintQueueControlOptions): Promise<PrintQueuePauseResult>;
    retryJob(jobId: string): Promise<PrintQueueRetryResult>;
    resumeQueue(params?: PrintQueueControlOptions): Promise<PrintQueueResumeResult>;
    test(printerId: string): Promise<IpcResult>;
    testDraft(
      profileDraftOrPayload: any,
      sampleKind?: string,
    ): Promise<IpcResult>;
    testGreekDirect(printerId: string): Promise<IpcResult>;
    getAutoConfig(printerId: string): Promise<any>;
    recommendProfile(payload: {
      name: string;
      type?: string;
      address?: string;
      paperSizeHint?: string;
    }): Promise<any>;
    diagnostics(printerId: string): Promise<any>;
    bluetoothStatus(): Promise<{ available: boolean; error?: string }>;
    openCashDrawer(
      printerId?: string,
      drawerNumber?: 1 | 2,
    ): Promise<IpcResult>;
    // Printer profiles (Tauri-native)
    createProfile(profile: any): Promise<IpcResult>;
    updateProfile(profile: any): Promise<IpcResult>;
    deleteProfile(profileId: string): Promise<IpcResult>;
    listProfiles(): Promise<any>;
    getProfile(profileId: string): Promise<any>;
    setDefaultProfile(profileId: string): Promise<IpcResult>;
    getDefaultProfile(): Promise<any>;
    reprintJob(
      request: PrintQueueReprintRequest | string,
    ): Promise<PrintQueueReprintResult>;
  };

  // -- Hardware --------------------------------------------------------------
  hardware: {
    scaleConnect(params: {
      port: string;
      baud?: number;
      protocol?: string;
    }): Promise<IpcResult>;
    scaleDisconnect(): Promise<IpcResult>;
    scaleReadWeight(): Promise<any>;
    scaleTare(): Promise<IpcResult>;
    displayConnect(params: {
      connectionType: string;
      target: string;
      portNumber?: number;
      baudRate?: number;
    }): Promise<IpcResult>;
    displayDisconnect(): Promise<IpcResult>;
    displayShowLine(line1: string, line2?: string): Promise<IpcResult>;
    displayShowItem(params: {
      name: string;
      price: number;
      qty?: number;
      currency?: string;
    }): Promise<IpcResult>;
    displayShowTotal(params: {
      subtotal: number;
      tax?: number;
      total: number;
      currency?: string;
    }): Promise<IpcResult>;
    displayClear(): Promise<IpcResult>;
    scannerSerialStart(params: {
      port: string;
      baud?: number;
    }): Promise<IpcResult>;
    scannerSerialStop(): Promise<IpcResult>;
    /** Serial/COM ports Windows reports (name, portType, USB vid/pid). Suggestions only. */
    listSerialPorts(): Promise<Array<{ name: string; portType?: string }> | { ports?: Array<{ name: string }> }>;
    loyaltyReaderStart(): Promise<IpcResult>;
    loyaltyReaderStop(): Promise<IpcResult>;
    loyaltyProcessCard(uid: string): Promise<IpcResult>;
    getStatus(): Promise<any>;
    reconnect(deviceType: string): Promise<IpcResult>;
  };

  // -- Shift financial opening -----------------------------------------------
  // Native owns the opening key, the original shift/drawer ids, the queued
  // original and the selected cashier's volatile hosted session. The PIN is a
  // transient request field. Never follow a refusal with the ordinary open.
  shiftFinancialOpening: {
    begin(
      payload: ShiftFinancialOpeningBeginRequest,
    ): Promise<ShiftFinancialOpeningResponse>;
    authorize(
      payload: ShiftFinancialOpeningAuthorizeRequest,
    ): Promise<ShiftFinancialOpeningResponse>;
    status(
      payload?: ShiftFinancialOpeningStatusRequest,
    ): Promise<ShiftFinancialOpeningStatusResponse>;
    /** Clears every dedicated hosted cashier authorization, in-flight too. */
    clearAuthorization(): Promise<ShiftFinancialOpeningClearAuthorizationResponse>;
  };

  // -- Shift financial closing authorization ---------------------------------
  // Original-cashier renewal of one retained pending closing by its key; native
  // selects the cashier from the stored original. Clearing stays on
  // `shiftFinancialOpening.clearAuthorization()`; there is no closing clear.
  shiftFinancialClosing: {
    authorize(
      payload: ShiftFinancialClosingAuthorizeRequest,
    ): Promise<ShiftFinancialClosingAuthorizeResponse>;
    // Nonsecret recovery of the selected original cashier's retained closings.
    // `retry` only reschedules the stored original; confirm with `status`.
    listPending(
      payload: ShiftFinancialClosingListPendingRequest,
    ): Promise<ShiftFinancialClosingListPendingResponse>;
    status(payload: ShiftFinancialClosingStatusRequest): Promise<ShiftFinancialClosingStatusResponse>;
    retry(payload: ShiftFinancialClosingRetryRequest): Promise<ShiftFinancialClosingRetryResponse>;
  };

  // -- Gift card funding (native core, gift_funding_v1) ----------------------
  // Native owns the attempt key, the immutable attempt journal and the hosted
  // cashier/manager sessions; PINs are transient. Funding is stored value,
  // never an order, payment, fiscal receipt or verified capture. Clearing uses
  // the existing `shiftFinancialOpening.clearAuthorization()` (the native clear
  // also drops the manager grant authority); there is intentionally no
  // separate funding clear channel.
  giftFunding: {
    prepare(payload: GiftFundingPrepareRequest): Promise<GiftFundingAttemptResponse>;
    beginCollection(payload: GiftFundingAttemptRequest): Promise<GiftFundingAttemptResponse>;
    complete(payload: GiftFundingCompleteRequest): Promise<GiftFundingAttemptResponse>;
    cancel(payload: GiftFundingCancelRequest): Promise<GiftFundingAttemptResponse>;
    recover(payload: GiftFundingAttemptRequest): Promise<GiftFundingAttemptResponse>;
    authorizeManager(
      payload: GiftFundingAuthorizeManagerRequest,
    ): Promise<GiftFundingAuthorizeManagerResponse>;
    grant(payload: GiftFundingGrantRequest): Promise<GiftFundingAttemptResponse>;
    status(payload?: GiftFundingStatusRequest): Promise<GiftFundingStatusResponse>;
    refreshDrawer(
      payload: GiftFundingRefreshDrawerRequest,
    ): Promise<GiftFundingRefreshDrawerResponse>;
    closeBlocker(
      payload?: GiftFundingCloseBlockerRequest,
    ): Promise<GiftFundingCloseBlockerResponse>;
    availability(
      payload: GiftFundingAvailabilityRequest,
    ): Promise<GiftFundingAvailabilityResponse>;
  };

  // -- Gift card original-card return (native core, atomic_return_v1) -------
  // Authorization is a separate transient-PIN hosted check-in held natively;
  // shiftFinancialOpening.clearAuthorization also drops it. Recovery replays
  // the captured original with its recorded operator, key and body.
  giftReturns: {
    authorize: (payload: GiftReturnAuthorizeRequest) => Promise<GiftReturnAuthorizeResponse>;
    begin: (payload: GiftReturnBeginRequest) => Promise<GiftReturnResponse>;
    recover: (payload: GiftReturnRecoverRequest) => Promise<GiftReturnResponse>;
    status: (payload?: GiftReturnStatusRequest) => Promise<GiftReturnStatusResponse>;
  };

  // -- Gift card checkout ----------------------------------------------------
  // Native imports and books the canonical gift payment and owns the
  // idempotency key and both durable journals. Never follow a gift result
  // with recordPayment, an EFT charge or a management redeem.
  giftCardCheckout: {
    redeemForOrder(
      payload: GiftCardRedeemForOrderRequest,
    ): Promise<GiftCardRedeemForOrderResponse>;
    reconcileOrder(
      payload: GiftCardOrderRequest,
    ): Promise<GiftCardReconcileOrderResponse>;
    fiscalReadiness(
      payload?: GiftCardFiscalReadinessRequest,
    ): Promise<GiftCardFiscalDisposition>;
    fiscalFinalize(
      payload: GiftCardOrderRequest,
    ): Promise<GiftCardFiscalDisposition>;
    fiscalReconcile(
      payload: GiftCardOrderRequest,
    ): Promise<GiftCardFiscalDisposition>;
  };

  // -- ECR (Payment Terminal) ------------------------------------------------
  ecr: {
    discoverDevices(
      connectionTypes?: string[],
      timeout?: number,
    ): Promise<EcrDiscoveryResponse>;
    getDevices(): Promise<any[]>;
    getDevice(deviceId: string): Promise<any>;
    addDevice(config: any): Promise<IpcResult>;
    updateDevice(deviceId: string, updates: any): Promise<IpcResult>;
    removeDevice(deviceId: string): Promise<IpcResult>;
    getDefaultTerminal(): Promise<any>;
    getDeviceAdmission(options?: { refresh?: boolean }): Promise<EcrDeviceAdmissionResult>;
    connectDevice(deviceId: string): Promise<IpcResult>;
    disconnectDevice(deviceId: string): Promise<IpcResult>;
    getDeviceStatus(deviceId: string): Promise<any>;
    getAllStatuses(): Promise<any>;
    processPayment(
      amount: number,
      options?: EcrPaymentOptions,
    ): Promise<IpcResult>;
    processRefund(
      amount: number,
      options?: EcrRefundOptions,
    ): Promise<IpcResult>;
    voidTransaction(
      transactionId: string,
      deviceId?: string,
    ): Promise<IpcResult>;
    cancelTransaction(deviceId: string): Promise<IpcResult>;
    settlement(deviceId?: string): Promise<IpcResult>;
    getRecentTransactions(limit?: number): Promise<any[]>;
    queryTransactions(filters: any): Promise<any[]>;
    getTransactionStats(filters?: any): Promise<any>;
    getTransactionForOrder(orderId: string): Promise<any>;
    /** The card SALE of a new-order checkout: none, the approved original to record, or one to reconcile. */
    checkoutDirectSale(checkoutRequestId: string): Promise<any>;
    testConnection(deviceId: string): Promise<IpcResult>;
    testPrint(deviceId: string): Promise<IpcResult>;
    fiscalPrint(orderId: string): Promise<IpcResult>;
    capSetup(action: CapSetupAction): Promise<CapSetupResult>;
    capDiscover(): Promise<CapDiscoveryResult>;
  };

  // -- Caller ID (VoIP/SIP) --------------------------------------------------
  callerid: {
    start(): Promise<{ status: string }>;
    stop(): Promise<{ status: string }>;
    getStatus(): Promise<any>;
    /** The till's local call record, newest first: `{ retentionDays, calls }`. */
    recentCalls(options?: { limit?: number }): Promise<any>;
    /** Marks one recorded call as having led to an order: `{ recorded }`. */
    recordCallAction(action: {
      callId?: string;
      number?: string;
      occurredAt?: string;
      customerId?: string;
    }): Promise<any>;
    saveConfig(config: any): Promise<{ success: boolean }>;
    getConfig(): Promise<any>;
    testConnection(config?: any): Promise<{ success: boolean; message: string; reasonCode?: string }>;
    getFirewallStatus(): Promise<any>;
    enableFirewall(): Promise<any>;
    removeFirewall(): Promise<any>;
  };

  // -- Loyalty ---------------------------------------------------------------
  loyalty: {
    getSettings(): Promise<IpcResult>;
    syncSettings(): Promise<IpcResult>;
    syncCustomers(options?: { force?: boolean }): Promise<IpcResult>;
    getCustomers(opts?: { search?: string }): Promise<IpcResult>;
    getCustomerBalance(customerId: string): Promise<IpcResult>;
    lookupByPhone(phone: string): Promise<IpcResult>;
    lookupByCard(uid: string): Promise<IpcResult>;
    earnPoints(opts: {
      customerId: string;
      orderId?: string;
      amount: number;
    }): Promise<IpcResult>;
    redeemPoints(opts: {
      customerId: string;
      points: number;
      orderId?: string;
      checkoutReservation?: boolean;
    }): Promise<IpcResult>;
    releaseRedemption(opts: { orderId: string }): Promise<IpcResult>;
    getTransactions(customerId: string): Promise<IpcResult>;
  };

  // -- Modules ---------------------------------------------------------------
  modules: {
    fetchFromAdmin(): Promise<IpcResult>;
    getCached(): Promise<IpcResult>;
    saveCache(modules: any[]): Promise<IpcResult>;
  };

  branchData: {
    getTables(
      params?: TableBridgeListParams,
    ): Promise<AdminApiBridgeResponse<any>>;
    getStaffSchedule(
      params: StaffScheduleListParams,
    ): Promise<AdminApiBridgeResponse<any>>;
    getDeliveryZones(params?: {
      branchId?: string;
      branch_id?: string;
    }): Promise<AdminApiBridgeResponse<any>>;
    getCatalogOffers(params?: {
      branchId?: string;
      branch_id?: string;
      catalogType?: string;
      catalog_type?: string;
      includeInactive?: boolean;
      include_inactive?: boolean;
    }): Promise<AdminApiBridgeResponse<any>>;
    validateCoupon(params: {
      code: string;
      order_total?: number;
      orderTotal?: number;
      branchId?: string;
      branch_id?: string;
    }): Promise<AdminApiBridgeResponse<any>>;
    getBundleStatus(params?: {
      branchId?: string;
      branch_id?: string;
    }): Promise<AdminApiBridgeResponse<any>>;
  };

  // -- Updates ---------------------------------------------------------------
  updates: {
    check(): Promise<void>;
    download(): Promise<void>;
    cancelDownload(): Promise<void>;
    install(): Promise<void>;
    scheduleInstall(): Promise<void>;
    getState(): Promise<Partial<UpdateState>>;
    setChannel(channel: "stable" | "beta"): Promise<IpcResult>;
  };

  // -- Window ----------------------------------------------------------------
  window: {
    startDrag(): Promise<void>;
    getPosition(): Promise<WindowPosition>;
    setPosition(position: WindowPosition): Promise<void>;
    minimize(): Promise<void>;
    maximize(): Promise<void>;
    close(): Promise<void>;
    toggleFullscreen(): Promise<void>;
    getState(): Promise<WindowState>;
    reload(): Promise<void>;
    forceReload(): Promise<void>;
    toggleDevtools(): Promise<void>;
    zoomIn(): Promise<void>;
    zoomOut(): Promise<void>;
    zoomReset(): Promise<void>;
  };

  externalDisplay: {
    getCapabilities(): Promise<ExternalDisplayCapabilities>;
    open(params: ExternalDisplayOpenParams): Promise<ExternalDisplayOpenResult>;
    close(params: ExternalDisplayCloseParams): Promise<ExternalDisplayCloseResult>;
  };

  // -- Admin API (generic authenticated fetch) -------------------------------
  adminApi: {
    fetchFromAdmin(
      path: string,
      options?: {
        method?: string;
        /** Local proof of a fresh startup or manual integration read. */
        receptionistSession?: string;
        body?: any;
        headers?: Record<string, string>;
      },
    ): Promise<AdminApiBridgeResponse<any>>;
  };

  // -- Database --------------------------------------------------------------
  database: {
    healthCheck(): Promise<IpcResult>;
    getStats(): Promise<any>;
    reset(): Promise<IpcResult>;
    clearOperationalData(): Promise<IpcResult>;
  };

  // -- Clipboard -------------------------------------------------------------
  clipboard: {
    readText(): Promise<string>;
    writeText(text: string): Promise<void>;
  };

  // -- Notifications ---------------------------------------------------------
  notifications: {
    show(data: any): Promise<void>;
  };

  // -- Labels ----------------------------------------------------------------
  labels: {
    print(request: any, printerId?: string): Promise<IpcResult>;
    printBatch(
      items: any[],
      labelType?: string,
      printerId?: string,
    ): Promise<IpcResult>;
  };

  // -- Refunds / Adjustments -------------------------------------------------
  refunds: {
    refundPayment(params: {
      paymentId: string;
      amount: number;
      reason: string;
      staffId?: string;
      staffShiftId?: string;
      orderId?: string;
      /** The tender the refund names (shared rule R5). */
      refundMethod?: "cash" | "card" | "other";
      /** Ignored by the till: the rule decides (shared rule R2). */
      cashHandler?: "cashier_drawer" | "driver_shift";
      adjustmentContext?: "manual" | "edit_settlement";
    }): Promise<IpcResult>;
    /**
     * Wave 5 H: `refund_void_payment` is a registered Tauri command
     * but previously had no typed bridge method — callers had to use
     * the untyped `bridge.invoke()` escape hatch. Voids a captured
     * payment and records an offsetting adjustment so the audit trail
     * reflects both sides of the transaction.
     */
    voidPayment(params: {
      paymentId: string;
      reason: string;
      staffId?: string;
      staffShiftId?: string;
    }): Promise<IpcResult>;
    listOrderAdjustments(orderId: string): Promise<any[]>;
    getPaymentBalance(paymentId: string): Promise<{
      originalAmount: number;
      totalRefunds: number;
      remaining: number;
    }>;
  };

  // -- Diagnostics -----------------------------------------------------------
  diagnostics: {
    getAbout(): Promise<DiagnosticsAboutInfo>;
    /** `localOnly` reads this till without asking the server whether it is online. */
    getSystemHealth(options?: { localOnly?: boolean }): Promise<DiagnosticsSystemHealth>;
    export(
      options?: DiagnosticsExportOptions,
    ): Promise<DiagnosticsExportResponse>;
    openExportDir(path: string): Promise<DiagnosticsOpenExportDirResponse>;
    sendRemoteIncident(options?: DiagnosticsExportOptions): Promise<RemoteIncidentReportResponse>;
    listReports(): Promise<RemoteIncidentReportResponse[]>;
    checkDeliveredOrders(): Promise<any>;
    fixMissingDriverIds(driverId: string): Promise<any>;
  };

  recovery: {
    listPoints(): Promise<RecoveryListResponse>;
    createSnapshot(): Promise<RecoveryPoint>;
    createPreActionSnapshot(): Promise<RecoveryPoint>;
    exportCurrent(): Promise<RecoveryExportResponse>;
    exportPoint(pointId: string): Promise<RecoveryExportResponse>;
    restorePoint(pointId: string): Promise<RecoveryRestoreResponse>;
    openDir(path?: string): Promise<{ success: boolean; path: string }>;
    executeAction(request: RecoveryActionRequest): Promise<RecoveryActionResult>;
    recordActionLog(entry: RecoveryActionLogEntry): Promise<RecoveryActionLogEntry>;
    listActionLog(limit?: number): Promise<RecoveryActionLogEntry[]>;
    /**
     * Offline week (founder 21/10/2026): the Zs closed on this till still
     * waiting for the server, and the rows the server refused for good that
     * hold a Z gate (`list`); `set_aside` / `undo` one row with the
     * void-payments approval (`recovery_z_gate_set_aside`).
     */
    zGateSetAside(request?: ZGateSetAsideRequest): Promise<ZGateHealth>;
  };

  tableAttemptRecovery: {
    confirmOriginal(input: { clientEventId: string }): Promise<{ state: string }>;
  };

  // -- Repairs ---------------------------------------------------------------
  repairs: RepairBridge;
  customerMessaging: CustomerMessagingBridge;

  /**
   * Raw invoke for channels not yet typed.
   *
   * @deprecated Wave 5 L: use a typed namespace method instead. The
   * positional-args shape (`...args: any[]`) bypasses compile-time
   * contract checking and masks Rust-side renames or payload-shape
   * drift. Every channel that has a long-lived caller should be
   * promoted to a typed method on the appropriate namespace; the
   * remaining untyped call-sites are considered tech debt.
   */
  invoke(channel: string, ...args: any[]): Promise<any>;
}

// ============================================================================
// Complete Channel -> Bridge method mapping
// ============================================================================

/**
 * Maps every supported IPC channel to its PlatformBridge path.
 * Used by typed runtime adapters and parity checks.
 */
export const CHANNEL_MAP: Record<string, string> = {
  // App
  "app:shutdown": "app.shutdown",
  "app:restart": "app.restart",
  "app:get-version": "app.getVersion",
  "app:get-shutdown-status": "app.getShutdownStatus",

  // System
  "system:get-info": "system.getInfo",
  "system:open-external-url": "system.openExternalUrl",
  "system:open-settings": "system.openSettings",

  // Auth
  "auth:login": "auth.login",
  "auth:logout": "auth.logout",
  "auth:get-current-session": "auth.getCurrentSession",
  "auth:validate-session": "auth.validateSession",
  "auth:has-permission": "auth.hasPermission",
  "auth:get-session-stats": "auth.getSessionStats",
  "auth:setup-pin": "auth.setupPin",
  "auth:confirm-privileged-action": "auth.confirmPrivilegedAction",
  // Wave 11 L: `auth:secure-session-*` channels were invoked from the
  // `secureSession.get/set/clear` typed bridge (lines ~2475–2479) but
  // were missing from CHANNEL_MAP. `check-parity-contract.mjs` walks the
  // map to verify every renderer-used channel has a Rust command; the
  // missing entries would surface as "unmapped channels" in any future
  // tooling that walks the map, even though the Rust commands exist.
  "auth:secure-session-get": "auth.secureSession.get",
  "auth:secure-session-set": "auth.secureSession.set",
  "auth:secure-session-clear": "auth.secureSession.clear",
  "auth:secure-session-expire": "auth.secureSession.expire",

  // Staff auth
  "staff-auth:authenticate-pin": "staffAuth.authenticatePin",
  "staff-auth:get-session": "staffAuth.getSession",
  "staff-auth:get-current": "staffAuth.getCurrent",
  "staff-auth:has-permission": "staffAuth.hasPermission",
  "staff-auth:has-any-permission": "staffAuth.hasAnyPermission",
  "staff-auth:logout": "staffAuth.logout",
  "staff-auth:validate-session": "staffAuth.validateSession",
  "staff-auth:track-activity": "staffAuth.trackActivity",
  "staff-auth:verify-check-in-pin": "staffAuth.verifyCheckInPin",
  "staff-auth:refresh-directory": "staffAuth.refreshDirectory",

  // Repairs. These map to strict named Rust commands whose sole renderer
  // argument is `{ input }`, not the legacy positional `{ arg0 }` envelope.
  "repairs:list": "repairs.list",
  "repairs:workspace": "repairs.workspace",
  "repairs:settings": "repairs.settings",
  "repairs:money-request": "repairs.moneyRequest",
  "repairs:search-customers": "repairs.searchCustomers",
  "repairs:customer-devices": "repairs.customerDevices",
  "repairs:create-customer-device": "repairs.createCustomerDevice",
  "repairs:execute-command": "repairs.executeCommand",
  "repairs:stage-attachment": "repairs.stageAttachment",
  "repairs:list-attachments": "repairs.listAttachments",
  "repairs:open-attachment": "repairs.openAttachment",
  "repairs:list-conflicts": "repairs.listConflicts",
  "repairs:resolve-conflict": "repairs.resolveConflict",
  "repairs:print-projection": "repairs.printProjection",
  "repairs:enqueue-print": "repairs.enqueuePrint",

  // Orders
  "order:get-all": "orders.getAll",
  "order:get-by-id": "orders.getById",
  "order:create": "orders.create",
  "order:create-with-initial-payment": "orders.createWithInitialPayment",
  "order:update-status": "orders.updateStatus",
  "order:update-items": "orders.updateItems",
  "order:update-customer-info": "orders.updateCustomerInfo",
  "order:convert-pickup-to-delivery": "orders.convertPickupToDelivery",
  "order:update-financials": "orders.updateFinancials",
  "order:delete": "orders.delete",
  "order:save-from-remote": "orders.saveFromRemote",
  "order:save-for-retry": "orders.saveForRetry",
  "order:get-retry-queue": "orders.getRetryQueue",
  "order:process-retry-queue": "orders.processRetryQueue",
  "order:approve": "orders.approve",
  "order:decline": "orders.decline",
  "order:assign-driver": "orders.assignDriver",
  "order:change-driver": "orders.changeDriver",
  "order:cancel-with-approval": "orders.cancelWithApproval",
  "order:reset-to-active": "orders.resetToActive",
  "order:notify-platform-ready": "orders.notifyPlatformReady",
  "order:update-preparation": "orders.updatePreparation",
  "order:update-type": "orders.updateType",
  "order:get-by-customer-phone": "orders.getByCustomerPhone",
  "order:fetch-items-from-supabase": "orders.fetchItemsFromSupabase",
  "orders:get-conflicts": "orders.getConflicts",
  "orders:resolve-conflict": "orders.resolveConflict",
  "orders:force-sync-retry": "orders.forceSyncRetry",
  "orders:get-retry-info": "orders.getRetryInfo",
  "orders:get-unsynced-retail-quantities": "orders.getUnsyncedRetailQuantities",
  "orders:clear-all": "orders.clearAll",
  "orders:preview-edit-settlement": "orders.previewEditSettlement",
  "orders:apply-edit-settlement": "orders.applyEditSettlement",
  "orders:refresh-from-server": "orders.refreshFromServer",
  "orders:report-edit-refusal": "orders.reportEditRefusal",

  // Payments
  "payment:update-payment-status": "payments.updatePaymentStatus",
  "payment:update-payment-method": "payments.updatePaymentMethod",
  "payment:print-receipt": "payments.printReceipt",
  "kitchen:print-ticket": "payments.printKitchenTicket",
  "payment:record": "payments.recordPayment",
  "payment:void": "payments.voidPayment",
  "payment:resolve-set-aside": "payments.resolveSetAsidePayment",
  "payment:list-unsaved": "payments.listUnsavedPayments",
  "payment:save-unsaved": "payments.saveUnsavedPayments",
  "payment:resolve-unsaved": "payments.resolveUnsavedPayment",
  "payment:get-order-payments": "payments.getOrderPayments",
  "payment:get-settlement-snapshot": "payments.getSettlementSnapshot",
  "payment:get-receipt-preview": "payments.getReceiptPreview",
  "payment:get-paid-items": "payments.getPaidItems",
  "payment:print-split-receipt": "payments.printSplitReceipt",
  "receipt:sample-preview": "receipt.samplePreview",

  // Sync
  "sync:get-status": "sync.getStatus",
  "sync:force": "sync.force",
  "sync:get-network-status": "sync.getNetworkStatus",
  "sync:get-inter-terminal-status": "sync.getInterTerminalStatus",
  "sync:clear-all": "sync.clearAll",
  "sync:clear-failed": "sync.clearFailed",
  "sync:clear-old-orders": "sync.clearOldOrders",
  "sync:clear-all-orders": "sync.clearAllOrders",
  "sync:cleanup-deleted-orders": "sync.cleanupDeletedOrders",
  "sync:get-financial-stats": "sync.getFinancialStats",
  "sync:get-failed-financial-items": "sync.getFailedFinancialItems",
  "sync:retry-financial-item": "sync.retryFinancialItem",
  "sync:retry-all-failed-financial": "sync.retryAllFailedFinancial",
  "sync:get-unsynced-financial-summary": "sync.getUnsyncedFinancialSummary",
  "sync:validate-financial-integrity": "sync.validateFinancialIntegrity",
  "sync:requeue-orphaned-financial": "sync.requeueOrphanedFinancial",
  "sync:test-parent-connection": "sync.testParentConnection",
  "sync:rediscover-parent": "sync.rediscoverParent",
  "sync:validate-pending-orders": "sync.validatePendingOrders",
  "sync:remove-invalid-orders": "sync.removeInvalidOrders",
  "sync:fetch-suppliers": "sync.fetchSuppliers",
  "sync:fetch-analytics": "sync.fetchAnalytics",
  "sync:fetch-orders": "sync.fetchOrders",
  "sync:fetch-rooms": "sync.fetchRooms",
  "sync:update-room-status": "sync.updateRoomStatus",
  "sync:fetch-drive-thru": "sync.fetchDriveThru",
  "sync:update-drive-thru-order-status": "sync.updateDriveThruOrderStatus",

  // Customers
  "customer:invalidate-cache": "customers.invalidateCache",
  "customer:get-cache-stats": "customers.getCacheStats",
  "customer:clear-cache": "customers.clearCache",
  "customer:lookup-by-phone": "customers.lookupByPhone",
  "customer:lookup-by-id": "customers.lookupById",
  "customer:search": "customers.search",
  "customer:create": "customers.create",
  "customer:update": "customers.update",
  "customer:update-ban-status": "customers.updateBanStatus",
  "customer:add-address": "customers.addAddress",
  "customer:update-address": "customers.updateAddress",
  "customer:delete-address": "customers.deleteAddress",
  "customer:resolve-conflict": "customers.resolveConflict",
  "customer:get-conflicts": "customers.getConflicts",

  // Settings
  "get-settings": "settings.get",
  "update-settings": "settings.set",
  "settings:get": "settings.get",
  "settings:get-local": "settings.getLocal",
  "settings:update-local": "settings.updateLocal",
  "settings:set": "settings.set",
  "settings:get-discount-max": "settings.getDiscountMax",
  "settings:set-discount-max": "settings.setDiscountMax",
  "settings:get-tax-rate": "settings.getTaxRate",
  "settings:set-tax-rate": "settings.setTaxRate",
  "settings:get-language": "settings.getLanguage",
  "settings:set-language": "settings.setLanguage",
  "settings:get-admin-url": "settings.getAdminUrl",
  "settings:get-pos-api-key": "settings.getPosApiKey",
  "settings:get-credential-status": "settings.getCredentialStatus",
  "settings:get-reset-status": "settings.getResetStatus",
  "settings:clear-connection": "settings.clearConnection",
  "settings:update-terminal-credentials": "settings.updateTerminalCredentials",
  "settings:is-configured": "settings.isConfigured",
  "settings:factory-reset": "settings.factoryReset",

  // Terminal config
  "terminal-config:get-settings": "terminalConfig.getSettings",
  "terminal-config:get-setting": "terminalConfig.getSetting",
  "terminal-config:get-branch-id": "terminalConfig.getBranchId",
  "terminal-config:get-terminal-id": "terminalConfig.getTerminalId",
  "terminal-config:refresh": "terminalConfig.refresh",
  "terminal-config:get-organization-id": "terminalConfig.getOrganizationId",
  "terminal-config:get-business-type": "terminalConfig.getBusinessType",
  "terminal-config:get-full-config": "terminalConfig.getFullConfig",
  "terminal-config:sync-from-admin": "terminalConfig.syncFromAdmin",

  // Shifts
  "shift:open": "shifts.open",
  "shift:close": "shifts.close",
  "shift:record-satellite-handover": "shifts.recordSatelliteHandover",
  "shift:get-active": "shifts.getActive",
  "shift:get-active-for-branch": "shifts.getActiveForBranch",
  "shift:get-by-id": "shifts.getById",
  "shift:can-lend-authority": "shifts.canLendAuthority",
  "shift:get-sync-state": "shifts.getSyncState",
  "shift:get-active-by-terminal": "shifts.getActiveByTerminal",
  "shift:get-active-by-terminal-loose": "shifts.getActiveByTerminalLoose",
  "shift:get-active-cashier-by-terminal": "shifts.getActiveCashierByTerminal",
  "shift:get-check-in-eligibility": "shifts.getCheckInEligibility",
  "shift:get-active-cashier-by-terminal-loose":
    "shifts.getActiveCashierByTerminalLoose",
  "shift:get-summary": "shifts.getSummary",
  "shift:record-expense": "shifts.recordExpense",
  "shift:delete-expense": "shifts.deleteExpense",
  "shift:get-expenses": "shifts.getExpenses",
  "shift:record-staff-payment": "shifts.recordStaffPayment",
  "shift:update-staff-payment": "shifts.updateStaffPayment",
  "shift:delete-staff-payment": "shifts.deleteStaffPayment",
  "shift:get-staff-payments": "shifts.getStaffPayments",
  "shift:get-staff-payments-by-staff": "shifts.getStaffPaymentsByStaff",
  "shift:get-staff-payment-total-for-date":
    "shifts.getStaffPaymentTotalForDate",
  "shift:get-scheduled-shifts": "shifts.getScheduledShifts",
  "shift:get-today-scheduled-shifts": "shifts.getTodayScheduledShifts",
  "shift:backfill-driver-earnings": "shifts.backfillDriverEarnings",
  "shift:print-checkout": "shifts.printCheckout",

  // Drivers
  "driver:record-earning": "drivers.recordEarning",
  "driver:get-earnings": "drivers.getEarnings",
  "driver:get-shift-summary": "drivers.getShiftSummary",
  "driver:get-active": "drivers.getActive",

  // Delivery zones
  "delivery-zone:track-validation": "deliveryZones.trackValidation",
  "delivery-zone:get-analytics": "deliveryZones.getAnalytics",
  "delivery-zone:request-override": "deliveryZones.requestOverride",

  // Reports
  "report:get-today-statistics": "reports.getTodayStatistics",
  "report:get-sales-trend": "reports.getSalesTrend",
  "report:get-top-items": "reports.getTopItems",
  "report:get-weekly-top-items": "reports.getWeeklyTopItems",
  "report:get-hourly-sales": "reports.getHourlySales",
  "report:get-payment-method-breakdown": "reports.getPaymentMethodBreakdown",
  "report:get-order-type-breakdown": "reports.getOrderTypeBreakdown",
  "report:generate-z-report": "reports.generateZReport",
  "report:get-end-of-day-status": "reports.getEndOfDayStatus",
  "report:get-daily-staff-performance": "reports.getDailyStaffPerformance",
  "report:print-z-report": "reports.printZReport",
  "report:submit-z-report": "reports.submitZReport",
  "report:resolve-payment-blocker": "reports.resolvePaymentBlocker",
  // Stored Zs (`z_reports`): every Z export reads one of these, never the
  // live preview (founder, 14/10/2026).
  "zreport:list": "reports.listZReports",
  "zreport:get": "reports.getZReport",

  // Product dashboard metrics
  // Direct-invoke channels (no bridge method). See comment above
  // "rooms:get-availability" for why the values are descriptive-only.
  "inventory:get-stock-metrics": "inventory.getStockMetrics",
  "products:get-catalog-count": "products.getCatalogCount",

  // WebView2 memory trim (direct-invoke). The renderer asks the Rust side
  // to dip the webview to the Low memory-usage target after known
  // Blink-garbage cliffs like the check-in modal closing.
  "memory:trim-webview": "memory.trimWebview",

  // Menu
  "menu:get-categories": "menu.getCategories",
  "menu:get-subcategories": "menu.getSubcategories",
  "menu:get-ingredients": "menu.getIngredients",
  "menu:get-subcategory-ingredients": "menu.getSubcategoryIngredients",
  "menu:get-combos": "menu.getCombos",
  "menu:sync": "menu.sync",
  "menu:update-category": "menu.updateCategory",
  "menu:update-subcategory": "menu.updateSubcategory",
  "menu:update-ingredient": "menu.updateIngredient",
  "menu:update-combo": "menu.updateCombo",
  "menu:trigger-check-for-updates": "menu.triggerCheckForUpdates",

  // Printer
  "printer:list-system-printers": "printer.listSystemPrinters",
  "printer:scan-network": "printer.scanNetwork",
  "printer:scan-bluetooth": "printer.scanBluetooth",
  "printer:discover": "printer.discover",
  "printer:add": "printer.add",
  "printer:update": "printer.update",
  "printer:remove": "printer.remove",
  "printer:get-all": "printer.getAll",
  "printer:get": "printer.get",
  "printer:get-status": "printer.getStatus",
  "printer:get-all-statuses": "printer.getAllStatuses",
  "printer:list-jobs": "printer.listJobs",
  "printer:submit-job": "printer.submitJob",
  "printer:cancel-all-jobs": "printer.cancelAllJobs",
  "printer:cancel-job": "printer.cancelJob",
  "printer:pause-queue": "printer.pauseQueue",
  "printer:retry-job": "printer.retryJob",
  "printer:resume-queue": "printer.resumeQueue",
  "printer:test": "printer.test",
  "printer:test-draft": "printer.testDraft",
  "printer:test-greek-direct": "printer.testGreekDirect",
  "printer:get-auto-config": "printer.getAutoConfig",
  "printer:recommend-profile": "printer.recommendProfile",
  "printer:diagnostics": "printer.diagnostics",
  "printer:bluetooth-status": "printer.bluetoothStatus",
  "printer:open-cash-drawer": "printer.openCashDrawer",

  // Printer profiles (Tauri-native)
  "printer:create-profile": "printer.createProfile",
  "printer:update-profile": "printer.updateProfile",
  "printer:delete-profile": "printer.deleteProfile",
  "printer:list-profiles": "printer.listProfiles",
  "printer:get-profile": "printer.getProfile",
  "printer:set-default-profile": "printer.setDefaultProfile",
  "printer:get-default-profile": "printer.getDefaultProfile",
  "print:reprint-job": "printer.reprintJob",

  // Hardware
  "scale_connect": "hardware.scaleConnect",
  "scale_disconnect": "hardware.scaleDisconnect",
  "scale_read_weight": "hardware.scaleReadWeight",
  "scale_tare": "hardware.scaleTare",
  "display_connect": "hardware.displayConnect",
  "display_disconnect": "hardware.displayDisconnect",
  "display_show_line": "hardware.displayShowLine",
  "display_show_item": "hardware.displayShowItem",
  "display_show_total": "hardware.displayShowTotal",
  "display_clear": "hardware.displayClear",
  "scanner_serial_start": "hardware.scannerSerialStart",
  "scanner_serial_stop": "hardware.scannerSerialStop",
  "loyalty_reader_start": "hardware.loyaltyReaderStart",
  "loyalty_reader_stop": "hardware.loyaltyReaderStop",
  "loyalty_process_card": "hardware.loyaltyProcessCard",
  "hardware:get-status": "hardware.getStatus",
  "hardware:reconnect": "hardware.reconnect",

  // ECR
  "ecr:discover-devices": "ecr.discoverDevices",
  "ecr:get-devices": "ecr.getDevices",
  "ecr:get-device": "ecr.getDevice",
  "ecr:add-device": "ecr.addDevice",
  "ecr:update-device": "ecr.updateDevice",
  "ecr:remove-device": "ecr.removeDevice",
  "ecr:get-default-terminal": "ecr.getDefaultTerminal",
  "ecr:get-device-admission": "ecr.getDeviceAdmission",
  "ecr:connect-device": "ecr.connectDevice",
  "ecr:disconnect-device": "ecr.disconnectDevice",
  "ecr:get-device-status": "ecr.getDeviceStatus",
  "ecr:get-all-statuses": "ecr.getAllStatuses",
  "ecr:process-payment": "ecr.processPayment",
  "ecr:process-refund": "ecr.processRefund",
  "ecr:void-transaction": "ecr.voidTransaction",
  "ecr:cancel-transaction": "ecr.cancelTransaction",
  "ecr:settlement": "ecr.settlement",
  "ecr:get-recent-transactions": "ecr.getRecentTransactions",
  "ecr:query-transactions": "ecr.queryTransactions",
  "ecr:get-transaction-stats": "ecr.getTransactionStats",
  "ecr:get-transaction-for-order": "ecr.getTransactionForOrder",
  "ecr:checkout-direct-sale": "ecr.checkoutDirectSale",
  "ecr:test-connection": "ecr.testConnection",
  "ecr:test-print": "ecr.testPrint",
  "ecr:fiscal-print": "ecr.fiscalPrint",
  "ecr:cap-setup": "ecr.capSetup",
  "ecr:cap-discover": "ecr.capDiscover",

  // Caller ID / VoIP
  "callerid:start": "callerid.start",
  "callerid:stop": "callerid.stop",
  "callerid:get-status": "callerid.getStatus",
  "callerid:recent-calls": "callerid.recentCalls",
  "callerid:record-call-action": "callerid.recordCallAction",
  "callerid:save-config": "callerid.saveConfig",
  "callerid:get-config": "callerid.getConfig",
  "callerid:test": "callerid.testConnection",
  "callerid:firewall-status": "callerid.getFirewallStatus",
  "callerid:firewall-enable": "callerid.enableFirewall",
  "callerid:firewall-remove": "callerid.removeFirewall",

  // Loyalty
  "loyalty:get-settings": "loyalty.getSettings",
  "loyalty:sync-settings": "loyalty.syncSettings",
  "loyalty:sync-customers": "loyalty.syncCustomers",
  "loyalty:get-customers": "loyalty.getCustomers",
  "loyalty:get-balance": "loyalty.getCustomerBalance",
  "loyalty:lookup-phone": "loyalty.lookupByPhone",
  "loyalty:lookup-card": "loyalty.lookupByCard",
  "loyalty:earn": "loyalty.earnPoints",
  "loyalty:redeem": "loyalty.redeemPoints",
  "loyalty:release-redemption": "loyalty.releaseRedemption",
  "loyalty:transactions": "loyalty.getTransactions",

  // Gift card checkout
  "gift-card:redeem-for-order": "giftCardCheckout.redeemForOrder",
  "gift-card:reconcile-order": "giftCardCheckout.reconcileOrder",
  "gift-card:fiscal-readiness": "giftCardCheckout.fiscalReadiness",
  "gift-card:fiscal-finalize": "giftCardCheckout.fiscalFinalize",
  "gift-card:fiscal-reconcile": "giftCardCheckout.fiscalReconcile",

  // Shift financial opening
  "shift:financial-opening-begin": "shiftFinancialOpening.begin",
  "shift:financial-opening-authorize": "shiftFinancialOpening.authorize",
  "shift:financial-opening-status": "shiftFinancialOpening.status",
  "shift:financial-opening-clear-authorization": "shiftFinancialOpening.clearAuthorization",
  "shift:financial-closing-authorize": "shiftFinancialClosing.authorize",
  "shift:financial-closing-list-pending": "shiftFinancialClosing.listPending",
  "shift:financial-closing-status": "shiftFinancialClosing.status",
  "shift:financial-closing-retry": "shiftFinancialClosing.retry",

  // Gift card funding (native core, gift_funding_v1). No separate clear
  // channel: shift:financial-opening-clear-authorization also drops it.
  "gift-funding:prepare": "giftFunding.prepare",
  "gift-funding:begin-collection": "giftFunding.beginCollection",
  "gift-funding:complete": "giftFunding.complete",
  "gift-funding:cancel": "giftFunding.cancel",
  "gift-funding:recover": "giftFunding.recover",
  "gift-funding:authorize-manager": "giftFunding.authorizeManager",
  "gift-funding:grant": "giftFunding.grant",
  "gift-funding:status": "giftFunding.status",
  "gift-funding:refresh-drawer": "giftFunding.refreshDrawer",
  "gift-funding:close-blocker": "giftFunding.closeBlocker",
  "gift-funding:availability": "giftFunding.availability",

  // Gift card original-card return (atomic_return_v1)
  "gift-return:authorize": "giftReturns.authorize",
  "gift-return:begin": "giftReturns.begin",
  "gift-return:recover": "giftReturns.recover",
  "gift-return:status": "giftReturns.status",

  // Modules
  "modules:fetch-from-admin": "modules.fetchFromAdmin",
  "modules:get-cached": "modules.getCached",
  "modules:save-cache": "modules.saveCache",
  "branch-data:get-bundle-status": "branchData.getBundleStatus",
  "branch-data:get-catalog-offers": "branchData.getCatalogOffers",
  "branch-data:get-delivery-zones": "branchData.getDeliveryZones",
  "branch-data:get-staff-schedule": "branchData.getStaffSchedule",
  "branch-data:get-tables": "branchData.getTables",
  "branch-data:update-table-status": "tables.updateStatus",
  "branch-data:validate-coupon": "branchData.validateCoupon",

  // Updates
  "update:check": "updates.check",
  "update:download": "updates.download",
  "update:cancel-download": "updates.cancelDownload",
  "update:install": "updates.install",
  "update:schedule-install": "updates.scheduleInstall",
  "update:get-state": "updates.getState",
  "update:set-channel": "updates.setChannel",

  // Window
  "window-start-drag": "window.startDrag",
  "window-get-position": "window.getPosition",
  "window-set-position": "window.setPosition",
  "window-minimize": "window.minimize",
  "window-maximize": "window.maximize",
  "window-close": "window.close",
  "window-toggle-fullscreen": "window.toggleFullscreen",
  "window-get-state": "window.getState",
  "window-reload": "window.reload",
  "window-force-reload": "window.forceReload",
  "window-toggle-devtools": "window.toggleDevtools",
  "window-zoom-in": "window.zoomIn",
  "window-zoom-out": "window.zoomOut",
  "window-zoom-reset": "window.zoomReset",

  // External monitor / TV display windows
  "display:list-monitors": "externalDisplay.getCapabilities",
  "display:open-window": "externalDisplay.open",
  "display:close-window": "externalDisplay.close",

  // Admin API
  "api:fetch-from-admin": "adminApi.fetchFromAdmin",

  // Database
  "database:health-check": "database.healthCheck",
  "database:get-stats": "database.getStats",
  "database:reset": "database.reset",
  "database:clear-operational-data": "database.clearOperationalData",

  // Clipboard
  "clipboard:read-text": "clipboard.readText",
  "clipboard:write-text": "clipboard.writeText",

  // Notifications
  "show-notification": "notifications.show",

  // Refunds / Adjustments
  "refund:payment": "refunds.refundPayment",
  "refund:void-payment": "refunds.voidPayment", // W8 H26: was missing — the method existed on the typed bridge (this.inv at line ~3166) but the `CHANNEL_MAP` entry was not there, so `check-parity-contract.mjs` and any tooling that walks the map missed this channel.
  "refund:list-order-adjustments": "refunds.listOrderAdjustments",
  "refund:get-payment-balance": "refunds.getPaymentBalance",

  // Diagnostics
  "diagnostics:get-about": "diagnostics.getAbout",
  "diagnostics:get-system-health": "diagnostics.getSystemHealth",
  "diagnostics:export": "diagnostics.export",
  "diagnostics:open-export-dir": "diagnostics.openExportDir",
  "diagnostics:send-remote-incident": "diagnostics.sendRemoteIncident",
  "diagnostics:list-reports": "diagnostics.listReports",
  "diagnostic:check-delivered-orders": "diagnostics.checkDeliveredOrders",
  "diagnostic:fix-missing-driver-ids": "diagnostics.fixMissingDriverIds",
  "recovery:list-points": "recovery.listPoints",
  "recovery:create-snapshot": "recovery.createSnapshot",
  "recovery:create-pre-action-snapshot": "recovery.createPreActionSnapshot",
  "recovery:export-current": "recovery.exportCurrent",
  "recovery:export-point": "recovery.exportPoint",
  "recovery:restore-point": "recovery.restorePoint",
  "recovery:open-dir": "recovery.openDir",
  "recovery:execute-action": "recovery.executeAction",
  "recovery:record-action-log": "recovery.recordActionLog",
  "recovery:list-action-log": "recovery.listActionLog",
  "recovery:z-gate-set-aside": "recovery.zGateSetAside",

  // Service dashboard metrics. Invoked directly via `invoke(channel)` from
  // ServiceDashboard.tsx; no matching bridge method exists (the dotted value
  // below is aspirational/descriptive only — CHANNEL_MAP values are not
  // consumed at dispatch time, `TauriBridge.inv()` derives the Rust command
  // from the key via `toCmd`).
  "rooms:get-availability": "rooms.getAvailability",
  "appointments:get-today-metrics": "appointments.getTodayMetrics",

  // Labels
  "label:print": "labels.print",
  "label:print-batch": "labels.printBatch",
  // Offline address + delivery cache
  "delivery-zone:cache-refresh": "deliveryZones.cacheRefresh",
  "delivery-zone:validate-local": "deliveryZones.validateLocal",
  "address:search-local": "address.searchLocal",
  "address:upsert-local-candidate": "address.upsertLocalCandidate",
};

// ============================================================================
// TauriBridge Implementation
// ============================================================================

export type SupportIpcCommand =
  | "support_banner_state" | "support_request_code" | "support_cancel_code"
  | "support_end" | "support_end_open" | "support_extend" | "support_doorbell"
  | "support_payment_open" | "support_payment_closed"
  | "support_consent_fetch" | "support_consent_accept" | "support_consent_decline"
  | "support_actors" | "support_staff_renew";

/** Native support owns policy, identity, transport and offline notices; arg0 is the IPC payload. */
export function supportIpc(command: SupportIpcCommand, payload?: Record<string, unknown>): Promise<unknown> {
  if (command === 'support_banner_state') {
    return getBridge().invoke(command, { ...payload, page_started_at: Math.round(performance.timeOrigin) });
  }
  return payload === undefined ? getBridge().invoke(command) : getBridge().invoke(command, payload);
}

/**
 * Tauri implementation of PlatformBridge.
 *
 * Maps each typed method to a Tauri `invoke()` call. The Rust command names
 * use snake_case by convention, derived from IPC channel names.
 *
 * Example: `auth:login` -> `auth_login`
 */
export class TauriBridge implements PlatformBridge {
  private tauriInvoke: (
    cmd: string,
    args?: Record<string, unknown>,
  ) => Promise<any>;

  constructor() {
    this.tauriInvoke = async (cmd: string, args?: Record<string, unknown>) => {
      const { invoke } = await import("@tauri-apps/api/core");
      return invoke(cmd, args);
    };
  }

  private static readonly COMMAND_OVERRIDES: Record<string, string> = {
    "terminal-config:sync-from-admin": "terminal_config_sync_from_admin",
    "printer:list-jobs": "print_list_jobs",
    "loyalty:get-balance": "loyalty_get_customer_balance",
    "loyalty:lookup-phone": "loyalty_lookup_by_phone",
    "loyalty:lookup-card": "loyalty_lookup_by_card",
    "loyalty:earn": "loyalty_earn_points",
    "loyalty:redeem": "loyalty_redeem_points",
    "loyalty:release-redemption": "loyalty_release_redemption",
    "loyalty:transactions": "loyalty_get_transactions",
    "callerid:test": "callerid_test_connection",
  };

  /**
   * Convert a renderer-side channel name to its Rust command name.
   *
   * Wave 11 L: documented restriction. The regex `[:\-]` accepts the two
   * separator characters this codebase actually uses on the renderer
   * side: `:` (e.g. `auth:login`) and `-` (e.g. `terminal-config:get-settings`).
   * Both map to `_` so the result is a valid Rust function identifier
   * (`auth_login`, `terminal_config_get_settings`).
   *
   * Dot-notation (`'orders.create'`) is intentionally NOT accepted — a
   * `.` would survive the replace and produce an invalid Rust command
   * name. Verified at the time of writing: no `bridge.invoke('x.y')`
   * call sites exist anywhere under `src/renderer/`. If a future caller
   * needs dot-notation, EITHER:
   *   - extend the regex to `[:\-.]` (and add a unit test exercising
   *     the new form), OR
   *   - add an entry to `COMMAND_OVERRIDES` for the specific channel.
   * Don't reach for dot-notation just because it looks tidier — the
   * typed `bridge.<namespace>.<method>()` form is the canonical
   * replacement for raw dotted invokes.
   */
  private toCmd(channel: string): string {
    return (
      TauriBridge.COMMAND_OVERRIDES[channel] ?? channel.replace(/[:\-]/g, "_")
    );
  }

  // Raw invoke -- packs positional args into { arg0, arg1, ... } to match
  // the Rust command signatures which use arg0: Option<Value>, arg1: Option<Value>, etc.
  //
  // Trailing `undefined` args are filtered out so they are not serialized
  // as JSON `null` over the IPC boundary. Rust sees `arg1: None` instead
  // of `arg1: Some(Value::Null)`, matching the "not provided" semantics
  // callers intend when they pass positional options like
  // `orders.approve(id, undefined)`.
  async invoke(channel: string, ...args: any[]): Promise<any> {
    const cmd = this.toCmd(channel);
    if (args.length === 0) return this.tauriInvoke(cmd);
    const payload: Record<string, unknown> = {};
    for (let i = 0; i < args.length; i++) {
      if (args[i] !== undefined) {
        payload[`arg${i}`] = args[i];
      }
    }
    if (Object.keys(payload).length === 0) return this.tauriInvoke(cmd);
    return this.tauriInvoke(cmd, payload);
  }

  private async paymentWrite(channel: string, payload: RecordPaymentParams | CreateOrderPayload) {
    const result = await this.inv(channel, payload);
    if (registerCardPending(result)) {
      window.dispatchEvent(new Event("register-card-pending"));
    }
    return result;
  }

  // Shorthand for namespaced invoke
  private inv(channel: string, ...args: any[]) {
    return this.invoke(channel, ...args);
  }

  /**
   * Frozen repair IPC commands use a strict named `input` object. Keeping this
   * separate from `inv()` prevents the legacy positional `arg0` envelope from
   * crossing the repair trust boundary.
   */
  private repairInvoke<TInput extends object, TOutput>(
    command: string,
    input: TInput,
  ): Promise<TOutput> {
    return this.tauriInvoke(command, { input }) as Promise<TOutput>;
  }

  private async adminFetch<T = unknown>(
    path: string,
    opts?: {
      method?: string;
      body?: unknown;
      headers?: Record<string, string>;
    },
  ): Promise<AdminApiBridgeResponse<T>> {
    const result = await this.inv("api:fetch-from-admin", path, opts);
    if (!result?.success) {
      return {
        success: false,
        error: result?.error || "Failed to fetch from admin API",
        status: result?.status,
        ...(typeof result?.code === "string" ? { code: result.code } : {}),
      };
    }

    return {
      success: true,
      data: (result?.data ?? result) as T,
      status: result?.status,
      ...(result?.meta && typeof result.meta === 'object' ? { meta: result.meta } : {}),
    };
  }

  app = {
    shutdown: () => this.inv("app:shutdown"),
    restart: () => this.inv("app:restart"),
    getVersion: () => this.inv("app:get-version"),
    getShutdownStatus: () => this.inv("app:get-shutdown-status"),
  };

  system = {
    getInfo: () => this.inv("system:get-info"),
    openExternalUrl: (url: string) =>
      this.inv("system:open-external-url", { url }),
    openSettings: (section: WindowsSettingsSection) =>
      this.inv("system:open-settings", { section }),
  };

  auth = {
    login: (pin: string) => this.inv("auth:login", pin),
    logout: () => this.inv("auth:logout"),
    getCurrentSession: () => this.inv("auth:get-current-session"),
    validateSession: () => this.inv("auth:validate-session"),
    hasPermission: (p: string) => this.inv("auth:has-permission", p),
    getSessionStats: () => this.inv("auth:get-session-stats"),
    setupPin: (request: AuthSetupPinInput) =>
      this.inv("auth:setup-pin", buildAuthSetupPinArg(request)),
    confirmPrivilegedAction: (request: PrivilegedActionConfirmRequest) =>
      this.inv("auth:confirm-privileged-action", request),
  };

  secureSession = {
    get: (): Promise<string | null> =>
      this.inv("auth:secure-session-get") as Promise<string | null>,
    set: (payload: string): Promise<void> =>
      this.inv("auth:secure-session-set", payload) as Promise<void>,
    clear: (): Promise<void> =>
      this.inv("auth:secure-session-clear") as Promise<void>,
    expire: (): Promise<void> =>
      this.inv("auth:secure-session-expire") as Promise<void>,
  };

  staffAuth = {
    authenticatePin: (pin: string) =>
      this.inv("staff-auth:authenticate-pin", pin),
    verifyCheckInPin: (request: StaffCheckInPinVerifyRequest) =>
      this.inv("staff-auth:verify-check-in-pin", request),
    resolveQr: (request: { qrCode: string }) =>
      this.adminFetch("/api/pos/staff/qr/resolve", {
        method: "POST",
        body: { qr_code: request.qrCode },
      }),
    refreshDirectory: (args?: { branchId?: string }) =>
      this.inv("staff-auth:refresh-directory", args ?? {}),
    getSession: () => this.inv("staff-auth:get-session"),
    getCurrent: () => this.inv("staff-auth:get-current"),
    hasPermission: (p: string) => this.inv("staff-auth:has-permission", p),
    hasAnyPermission: (ps: string[]) =>
      this.inv("staff-auth:has-any-permission", ps),
    logout: () => this.inv("staff-auth:logout"),
    validateSession: () => this.inv("staff-auth:validate-session"),
    trackActivity: () => this.inv("staff-auth:track-activity"),
  };

  // This native command takes a named event identity, not positional arg0.
  // The retained request and approval are selected exclusively by native.
  tableAttemptRecovery = {
    confirmOriginal: (input: { clientEventId: string }): Promise<{ state: string }> =>
      this.tauriInvoke('table_attempt_recovery_confirm_original', {
        clientEventId: input.clientEventId,
      }),
  };

  repairs: RepairBridge = {
    ensureRight: (input) => this.repairInvoke("repairs_ensure_right", input),
    list: (input) => this.repairInvoke("repairs_list", input),
    workspace: (input) => this.repairInvoke("repairs_workspace", input),
    settings: (input) => this.repairInvoke("repairs_settings", input),
    moneyRequest: (input) => this.repairInvoke("repairs_money_request", input),
    searchCustomers: (input) =>
      this.repairInvoke("repairs_search_customers", input),
    customerDevices: (input) =>
      this.repairInvoke("repairs_customer_devices", input),
    createCustomerDevice: (input) =>
      this.repairInvoke("repairs_create_customer_device", input),
    executeCommand: (input) =>
      this.repairInvoke("repairs_execute_command", input),
    stageAttachment: (input) =>
      this.repairInvoke("repairs_stage_attachment", input),
    listAttachments: (input) =>
      this.repairInvoke("repairs_list_attachments", input),
    openAttachment: (input) =>
      this.repairInvoke("repairs_open_attachment", input),
    listConflicts: (input) =>
      this.repairInvoke("repairs_list_conflicts", input),
    resolveConflict: (input) =>
      this.repairInvoke("repairs_resolve_conflict", input),
    printProjection: (input) =>
      this.repairInvoke("repairs_print_projection", input),
    enqueuePrint: (input) =>
      this.repairInvoke("repairs_enqueue_print", input),
    publishShiftActor: (input) =>
      this.repairInvoke("repairs_publish_shift_actor", input),
  };

  customerMessaging: CustomerMessagingBridge = {
    interests: ({ staffSessionId, shiftStaffId, customerId }) => this.repairInvoke("customer_messaging_request", {
      staffSessionId, shiftStaffId,
      path: `/api/pos/customer-messaging/interests?customer_id=${encodeURIComponent(customerId)}&limit=100`,
      method: "GET",
    }),
    catalog: ({ staffSessionId, shiftStaffId, eventType, query, page }) => this.repairInvoke("customer_messaging_request", {
      staffSessionId, shiftStaffId,
      path: `/api/pos/customer-messaging/interests/catalog?event_type=${encodeURIComponent(eventType)}&q=${encodeURIComponent(query)}&page=${page}`,
      method: "GET",
    }),
    registerInterest: ({ staffSessionId, shiftStaffId, customerId, eventType, sourceEntityId, explicitRequest }) =>
      this.repairInvoke("customer_messaging_request", {
        staffSessionId, shiftStaffId,
        path: "/api/pos/customer-messaging/interests",
        method: "POST",
        body: { customerId, eventType, sourceEntityId, explicitRequest },
      }),
    revokeInterest: ({ staffSessionId, shiftStaffId, customerId, interestId }) => this.repairInvoke("customer_messaging_request", {
      staffSessionId, shiftStaffId,
      path: `/api/pos/customer-messaging/interests?customer_id=${encodeURIComponent(customerId)}&interest_id=${encodeURIComponent(interestId)}`,
      method: "DELETE",
    }),
    history: (input) => this.repairInvoke("customer_messaging_request", {
      staffSessionId: input.staffSessionId,
      shiftStaffId: input.shiftStaffId,
      path: `/api/pos/customer-messaging?customer_id=${encodeURIComponent(input.customerId)}&limit=${input.limit}${input.before ? `&before=${encodeURIComponent(input.before)}` : ''}`,
      method: "GET",
    }),
    preference: (input) => this.repairInvoke("customer_messaging_request", {
      staffSessionId: input.staffSessionId,
      shiftStaffId: input.shiftStaffId,
      path: "/api/pos/customer-messaging",
      method: "POST",
      body: {
        customer_id: input.customerId,
        decision: input.decision,
        channel: input.channel,
        connection_id: input.connectionId,
        purpose: "transactional",
      },
    }),
    send: (input) => this.repairInvoke("customer_messaging_request", {
      staffSessionId: input.staffSessionId,
      shiftStaffId: input.shiftStaffId,
      path: "/api/pos/customer-messaging/messages/send",
      method: "POST",
      body: {
        customer_id: input.customerId,
        repair_id: input.repairId,
        repair_version: input.repairVersion,
        idempotency_key: input.idempotencyKey,
      },
    }),
    retry: (input) => this.repairInvoke("customer_messaging_request", {
      staffSessionId: input.staffSessionId,
      shiftStaffId: input.shiftStaffId,
      path: `/api/pos/customer-messaging/messages/${encodeURIComponent(input.messageId)}/retry`,
      method: "POST",
      body: { idempotency_key: input.idempotencyKey },
    }),
    link: async (input) => {
      const result = await this.repairInvoke<Record<string, unknown>, {
        session_id: string; deep_link: string; expires_at: string
      }>("customer_messaging_request", {
        staffSessionId: input.staffSessionId,
        shiftStaffId: input.shiftStaffId,
        path: "/api/pos/customer-messaging/link-sessions",
        method: "POST",
        body: {
          customer_id: input.customerId,
          connection_id: input.connectionId,
          ttl_seconds: input.expiresInSeconds,
        },
      });
      return { sessionId: result.session_id, deepLink: result.deep_link, expiresAt: result.expires_at };
    },
  };

  orders = {
    getAll: () => this.inv("order:get-all"),
    getById: (id: string) => this.inv("order:get-by-id", id),
    getDriverCashForNotice: (orderId: string): Promise<DriverCashForNotice | null> =>
      this.tauriInvoke("order_driver_cash_for_notice", { orderId }),
    getByCustomerPhone: (phone: string) =>
      this.inv("order:get-by-customer-phone", phone),
    create: (p: CreateOrderPayload) => this.inv("order:create", p),
    createWithInitialPayment: (p: CreateOrderPayload) =>
      this.paymentWrite("order:create-with-initial-payment", p),
    updateStatus: (
      id: string,
      s: string,
      extra?: { cancellationReason?: string; cancelledAt?: string } | string,
    ) => {
      const payload =
        typeof extra === 'string' ? { cancellationReason: extra } : extra;
      // The Rust `order_update_status` command accepts either a 2-arg
      // (orderId, status) form or a single-object form. When we have a
      // cancellation reason / timestamp, send the object form so the
      // extra fields make it through.
      return payload && (payload.cancellationReason || payload.cancelledAt)
        ? this.inv("order:update-status", {
            orderId: id,
            status: s,
            ...(payload.cancellationReason
              ? { cancellationReason: payload.cancellationReason }
              : {}),
            ...(payload.cancelledAt ? { cancelledAt: payload.cancelledAt } : {}),
          })
        : this.inv("order:update-status", id, s);
    },
    updateItems: (id: string, items: OrderItem[], context?: { orderNotes?: string; expectedVersion?: number; expectedLocalVersion?: number; tableSessionId?: string; tableId?: string; clientEventId?: string; orderUpdates?: Partial<EditSettlementOrderUpdates>; financials?: Partial<OrderFinancialsUpdateParams> }) =>
      context
        ? this.inv("order:update-items", { orderId: id, items, ...context })
        : this.inv("order:update-items", id, items),
    previewEditSettlement: (payload: {
      orderId: string;
      client_event_id?: string;
      expected_version?: number;
      expected_local_version?: number;
      expectedLocalVersion?: number;
      items: OrderItem[];
      orderNotes?: string;
      financials?: Partial<OrderFinancialsUpdateParams>;
      orderUpdates?: Partial<EditSettlementOrderUpdates>;
    }) => this.inv("orders:preview-edit-settlement", payload),
    applyEditSettlement: (payload: {
      orderId: string;
      client_event_id?: string;
      expected_version?: number;
      expected_local_version?: number;
      items: OrderItem[];
      orderNotes?: string;
      financials?: Partial<OrderFinancialsUpdateParams>;
      orderUpdates?: Partial<EditSettlementOrderUpdates>;
      action: OrderEditSettlementAction;
    }, prepareRefund?: boolean) => prepareRefund
      ? this.inv("orders:apply-edit-settlement", payload, true)
      : this.inv("orders:apply-edit-settlement", payload),
    refreshFromServer: (orderId: string) =>
      this.inv("orders:refresh-from-server", { orderId }),
    reportEditRefusal: (payload: { refusal: string; field?: string }) =>
      this.inv("orders:report-edit-refusal", payload),
    updateCustomerInfo: (payload: OrderCustomerInfoUpdateParams | { updates: OrderCustomerInfoUpdateParams[] }) =>
      this.inv("order:update-customer-info", payload),
    convertPickupToDelivery: (payload: PickupToDeliveryConversionParams) =>
      this.inv("order:convert-pickup-to-delivery", payload),
    updateFinancials: (payload: OrderFinancialsUpdateParams) =>
      this.inv("order:update-financials", payload),
    delete: (id: string) => this.inv("order:delete", id),
    saveFromRemote: (o: any) => this.inv("order:save-from-remote", o),
    saveForRetry: (o: any) => this.inv("order:save-for-retry", o),
    getRetryQueue: () => this.inv("order:get-retry-queue"),
    processRetryQueue: () => this.inv("order:process-retry-queue"),
    approve: (id: string, t?: number) => this.inv("order:approve", id, t),
    decline: (id: string, r: string) => this.inv("order:decline", id, r),
    assignDriver: (id: string, d: string, n?: string) =>
      this.inv("order:assign-driver", id, d, n),
    changeDriver: (params: ChangeOrderDriverParams) =>
      this.inv("order:change-driver", params),
    cancelWithApproval: (params: CancelOrderWithApprovalParams) =>
      this.inv("order:cancel-with-approval", params),
    resetToActive: (id: string) => this.inv("order:reset-to-active", id),
    notifyPlatformReady: (id: string) =>
      this.inv("order:notify-platform-ready", id),
    updatePreparation: (id: string, s: string, p: number, m?: string) =>
      this.inv("order:update-preparation", id, s, p, m),
    updateType: (id: string, t: string) => this.inv("order:update-type", id, t),
    fetchItemsFromSupabase: (id: string) =>
      this.inv("order:fetch-items-from-supabase", id),
    getConflicts: () => this.inv("orders:get-conflicts"),
    resolveConflict: (cid: string, s: string, d?: any) =>
      this.inv("orders:resolve-conflict", cid, s, d),
    forceSyncRetry: (id: string) => this.inv("orders:force-sync-retry", id),
    getRetryInfo: (id: string) => this.inv("orders:get-retry-info", id),
    getUnsyncedRetailQuantities: () =>
      this.inv("orders:get-unsynced-retail-quantities"),
    clearAll: () => this.inv("orders:clear-all"),
  };

  payments = {
    updatePaymentStatus: (id: string, s: string, m?: string) =>
      this.inv("payment:update-payment-status", id, s, m),
    updatePaymentMethod: (
      orderId: string,
      paymentMethod: "cash" | "card",
      paymentId?: string | null,
    ) =>
      this.inv("payment:update-payment-method", {
        orderId,
        paymentId,
        paymentMethod,
      }),
    printReceipt: (data: any, type?: string) =>
      this.inv("payment:print-receipt", data, type),
    printKitchenTicket: (data: any) => this.inv("kitchen:print-ticket", data),
    recordPayment: (p: RecordPaymentParams) => this.paymentWrite("payment:record", p),
    voidPayment: (
      id: string,
      reason: string,
      by?: string,
      staffShiftId?: string,
    ) =>
      this.inv("payment:void", {
        paymentId: id,
        reason,
        voidedBy: by,
        staffShiftId,
      }),
    resolveSetAsidePayment: (params: ResolveSetAsidePaymentParams) =>
      this.inv("payment:resolve-set-aside", params),
    listUnsavedPayments: (orderId?: string) =>
      this.inv("payment:list-unsaved", orderId ? { orderId } : {}),
    saveUnsavedPayments: (params: SaveUnsavedPaymentsParams) =>
      this.inv("payment:save-unsaved", params),
    resolveUnsavedPayment: (params: ResolveUnsavedPaymentParams) =>
      this.inv("payment:resolve-unsaved", params),
    getOrderPayments: (orderId: string) =>
      this.inv("payment:get-order-payments", orderId),
    getSettlementSnapshot: (orderId: string) =>
      this.inv("payment:get-settlement-snapshot", orderId),
    getReceiptPreview: (orderId: string) =>
      this.inv("payment:get-receipt-preview", orderId),
    getPaidItems: (orderId: string) =>
      this.inv("payment:get-paid-items", orderId),
    printSplitReceipt: (paymentId: string) =>
      this.inv("payment:print-split-receipt", paymentId),
  };

  receipt = {
    samplePreview: (payload?: ReceiptSamplePreviewRequest) =>
      this.inv("receipt:sample-preview", payload),
  };

  sync = {
    getStatus: () => this.inv("sync:get-status"),
    force: () => this.inv("sync:force"),
    getNetworkStatus: (scope?: 'closeout') => this.inv("sync:get-network-status", scope),
    getInterTerminalStatus: () => this.inv("sync:get-inter-terminal-status"),
    clearAll: () => this.inv("sync:clear-all"),
    clearFailed: () => this.inv("sync:clear-failed"),
    clearOldOrders: () => this.inv("sync:clear-old-orders"),
    clearAllOrders: () => this.inv("sync:clear-all-orders"),
    cleanupDeletedOrders: () => this.inv("sync:cleanup-deleted-orders"),
    getFinancialStats: () => this.inv("sync:get-financial-stats"),
    getFailedFinancialItems: async (limit?: number, orderId?: string) =>
      normalizeFinancialQueueItems(
        await this.inv("sync:get-failed-financial-items", orderId ? { limit, orderId } : limit),
      ),
    retryFinancialItem: (id: number | string) =>
      this.inv("sync:retry-financial-item", id),
    retryAllFailedFinancial: (options?: { incomingOnly?: boolean }) => this.inv("sync:retry-all-failed-financial", options),
    getUnsyncedFinancialSummary: () =>
      this.inv("sync:get-unsynced-financial-summary"),
    validateFinancialIntegrity: () =>
      this.inv("sync:validate-financial-integrity"),
    requeueOrphanedFinancial: () => this.inv("sync:requeue-orphaned-financial"),
    testParentConnection: () => this.inv("sync:test-parent-connection"),
    rediscoverParent: () => this.inv("sync:rediscover-parent"),
    validatePendingOrders: () => this.inv("sync:validate-pending-orders"),
    removeInvalidOrders: (orderIds: string[]) =>
      this.inv("sync:remove-invalid-orders", orderIds),
    fetchSuppliers: () => this.inv("sync:fetch-suppliers"),
    fetchAnalytics: () => this.inv("sync:fetch-analytics"),
    fetchOrders: (opts?: any) =>
      opts === undefined
        ? this.inv("sync:fetch-orders")
        : this.inv("sync:fetch-orders", opts),
    fetchRooms: (opts?: any) => this.inv("sync:fetch-rooms", opts),
    updateRoomStatus: (roomId: string, status: string) =>
      this.inv("sync:update-room-status", roomId, status),
    fetchDriveThru: (opts?: any) => this.inv("sync:fetch-drive-thru", opts),
    updateDriveThruOrderStatus: (id: string, status: string) =>
      this.inv("sync:update-drive-thru-order-status", id, status),
  };

  customers = {
    invalidateCache: (phone: string) =>
      this.inv("customer:invalidate-cache", phone),
    getCacheStats: () => this.inv("customer:get-cache-stats"),
    clearCache: () => this.inv("customer:clear-cache"),
    lookupByPhone: (phone: string, options?: { cacheOnly?: boolean }) =>
      options?.cacheOnly
        ? this.inv("customer:lookup-by-phone", { phone, cacheOnly: true })
        : this.inv("customer:lookup-by-phone", phone),
    lookupById: (id: string) => this.inv("customer:lookup-by-id", id),
    search: (q: string, options?: { cacheOnly?: boolean }) =>
      options?.cacheOnly
        ? this.inv("customer:search", { query: q, cacheOnly: true })
        : this.inv("customer:search", q),
    create: (d: Partial<Customer>) => this.inv("customer:create", d),
    update: (id: string, u: Partial<Customer>, v: number) =>
      this.inv("customer:update", id, u, v),
    updateBanStatus: (id: string, b: boolean) =>
      this.inv("customer:update-ban-status", id, b),
    addAddress: (id: string, a: Partial<CustomerAddress>) =>
      this.inv("customer:add-address", id, a),
    updateAddress: (id: string, u: Partial<CustomerAddress>, v: number) =>
      this.inv("customer:update-address", id, u, v),
    deleteAddress: (customerId: string, addressId: string) =>
      this.inv("customer:delete-address", customerId, addressId),
    resolveConflict: (cid: string, s: string, d?: any) =>
      this.inv("customer:resolve-conflict", cid, s, d),
    getConflicts: (f?: any) => this.inv("customer:get-conflicts", f),
  };

  settings = {
    get: (request?: SettingsGetInput, key?: string, defaultValue?: unknown) => {
      const target = buildSettingsGetInvoke(request, key, defaultValue);
      return this.inv(target.channel, ...target.args);
    },
    getLocal: (k?: string) =>
      k ? this.inv("settings:get-local", k) : this.inv("settings:get-local"),
    updateLocal: (request: SettingsUpdateLocalInput, value?: unknown) =>
      this.inv(
        "settings:update-local",
        ...buildSettingsUpdateLocalArgs(request, value),
      ),
    set: (request: SettingsSetInput, value?: unknown) =>
      this.inv("settings:set", ...buildSettingsSetArgs(request, value)),
    getDiscountMax: () => this.inv("settings:get-discount-max"),
    setDiscountMax: (p: number) => this.inv("settings:set-discount-max", p),
    getTaxRate: () => this.inv("settings:get-tax-rate"),
    setTaxRate: (p: number) => this.inv("settings:set-tax-rate", p),
    getLanguage: () => this.inv("settings:get-language"),
    setLanguage: (l: string) => this.inv("settings:set-language", l),
    getAdminUrl: () => this.inv("settings:get-admin-url"),
    getPosApiKey: () => this.inv("settings:get-pos-api-key"),
    getCredentialStatus: () => this.inv("settings:get-credential-status"),
    clearConnection: () => this.inv("settings:clear-connection"),
    updateTerminalCredentials: (p: UpdateTerminalCredentialsPayload) =>
      this.inv("settings:update-terminal-credentials", p),
    isConfigured: () => this.inv("settings:is-configured"),
    getResetStatus: () => this.inv("settings:get-reset-status"),
    factoryReset: () => this.inv("settings:factory-reset"),
  };

  terminalConfig = {
    getSettings: () => this.inv("terminal-config:get-settings"),
    getSetting: (request: TerminalConfigGetSettingInput, key?: string) =>
      this.inv(
        "terminal-config:get-setting",
        ...buildTerminalConfigGetSettingArgs(request, key),
      ),
    getBranchId: () => this.inv("terminal-config:get-branch-id"),
    getTerminalId: () => this.inv("terminal-config:get-terminal-id"),
    refresh: () => this.inv("terminal-config:refresh"),
    getOrganizationId: () => this.inv("terminal-config:get-organization-id"),
    getBusinessType: () => this.inv("terminal-config:get-business-type"),
    getFullConfig: () => this.inv("terminal-config:get-full-config"),
    syncFromAdmin: () => this.inv("terminal-config:sync-from-admin"),
  };

  appointments = {
    list: (params?: AppointmentBridgeListParams) =>
      this.adminFetch(`/api/pos/appointments${buildQueryString(params)}`),
    get: (appointmentId: string) =>
      this.adminFetch(`/api/pos/appointments/${appointmentId}`),
    create: (payload: Record<string, unknown>) =>
      this.adminFetch("/api/pos/appointments", {
        method: "POST",
        body: payload,
      }),
    updateStatus: (appointmentId: string, payload: Record<string, unknown>) =>
      this.adminFetch(`/api/pos/appointments/${appointmentId}/status`, {
        method: "PATCH",
        body: payload,
      }),
  };

  reservations = {
    list: (params?: ReservationBridgeListParams) =>
      this.adminFetch(`/api/pos/reservations${buildQueryString(params)}`),
    get: (reservationId: string) =>
      this.adminFetch(`/api/pos/reservations/${reservationId}`),
    create: (payload: Record<string, unknown>) =>
      this.invoke('offline:reservation-create', payload),
    update: (reservationId: string, payload: Record<string, unknown>) =>
      payload.status === 'seated'
        ? this.adminFetch(`/api/pos/reservations/${reservationId}`, { method: 'PATCH', body: payload })
        : this.invoke('offline:reservation-update', { ...payload, reservationId }),

  };

  services = {
    list: (params?: ServiceBridgeListParams) =>
      this.adminFetch(`/api/pos/services${buildQueryString(params)}`),
    categories: (params?: ServiceCategoryBridgeListParams) =>
      this.adminFetch(`/api/pos/service-categories${buildQueryString(params)}`),
  };

  resources = {
    list: (params?: ResourceBridgeListParams) =>
      this.adminFetch(`/api/pos/resources${buildQueryString(params)}`),
  };

  rooms = {
    list: (params?: RoomBridgeListParams) =>
      this.adminFetch(`/api/pos/rooms${buildQueryString(params)}`),
  };

  tables = {
    list: (params?: TableBridgeListParams) =>
      this.inv("branch-data:get-tables", params || {}),
    get: (tableId: string) => this.adminFetch(`/api/pos/tables/${tableId}`),
    floorPlans: () => this.adminFetch(`/api/pos/floor-plans`),
    updateStatus: (
      tableId: string,
      status: string,
      workflow?: Record<string, unknown>,
    ) => {
      const hasWorkflow =
        workflow &&
        Object.keys(workflow).some((key) => workflow[key] !== undefined);
      return hasWorkflow
        ? this.adminFetch(`/api/pos/tables/${encodeURIComponent(tableId)}`, {
            method: "PATCH",
            body: { status, ...workflow },
          })
        : this.inv("branch-data:update-table-status", { tableId, status });
    },
  };

  staffSchedule = {
    list: (params: StaffScheduleListParams) =>
      this.inv("branch-data:get-staff-schedule", params),
    checkAvailability: (params: StaffScheduleCheckAvailabilityParams) =>
      this.adminFetch(
        `/api/pos/staff-schedule/check${buildQueryString(params)}`,
      ),
    clock: (payload: StaffScheduleClockPayload) =>
      this.adminFetch("/api/pos/staff-schedule/clock", {
        method: "POST",
        body: payload,
      }),
  };

  shifts = {
    open: (p: OpenShiftParams) => this.inv("shift:open", p),
    close: (p: CloseShiftParams): Promise<ShiftCloseResult> => this.inv("shift:close", p),
    pendingCashReturns: () => this.adminFetch("/api/pos/shifts/remote-checkout"),
    // Phones hand over to the Main (founder rule 13/10/2026): this Main's
    // open, closed and unreceived phone shifts. Never cached natively.
    unitReadiness: (since?: string | null) =>
      this.adminFetch(
        `/api/pos/shifts/unit-readiness${since ? `?since=${encodeURIComponent(since)}` : ""}`,
      ),
    // Satellite remote checkout (v1.4.84): server close via admin API, then
    // the local drawer credit so the received cash enters day math here.
    remoteCheckout: async (p: {
      shiftId: string;
      action: "preview" | "close";
      sourceRole?: "waiter" | "server";
      countedCash?: number;
      closedBy?: string | null;
    }) => {
      const waiter = p.sourceRole === "waiter" || p.sourceRole === "server";
      const captured = waiter
        ? await this.inv("shift:satellite-handover-recovery", {
            action: "figures_version",
            satelliteShiftId: p.shiftId,
          })
        : null;
      return this.adminFetch<{
        success: boolean;
        already_closed?: boolean;
        figures?: {
          version?: number;
          payoutCents?: number;
          keptTips?: import("../renderer/utils/kept-tips").KeptTips | null;
          currency: string | null;
          total_orders_count: number;
          total_sales_amount: number;
          total_cash_sales: number;
          total_card_sales: number;
          opening_cash_amount: number;
          expected_cash_amount: number;
        };
        handover?: {
          currency: string | null;
          opening_cash_amount: number;
          counted_cash: number;
          expected_cash_amount: number;
          cash_variance: number;
        };
        error?: string;
      }>("/api/pos/shifts/remote-checkout", {
        method: "POST",
        body: {
          shift_id: p.shiftId,
          action: p.action,
          ...(waiter && captured?.figuresVersion !== 1 ? { figuresVersion: 2 } : {}),
          ...(p.countedCash !== undefined ? { counted_cash: p.countedCash } : {}),
          ...(p.closedBy ? { closed_by: p.closedBy } : {}),
        },
      });
    },
    recordSatelliteHandover: (p: {
      branchId: string;
      terminalId: string;
      satelliteShiftId: string;
      openingCash: number;
      countedCash: number;
      figuresVersion?: 2;
      currency: string;
      closedBy?: string | null;
    }) => this.inv("shift:record-satellite-handover", p),
    printCheckout: (p: ShiftPrintCheckoutParams) =>
      this.inv("shift:print-checkout", p),
    getActive: (staffId: string) => this.inv("shift:get-active", staffId),
    getActiveForBranch: (branchId: string) =>
      this.inv("shift:get-active-for-branch", branchId),
    getById: (shiftId: string) => this.inv("shift:get-by-id", shiftId),
    canLendAuthority: (shiftId: string) => this.inv("shift:can-lend-authority", shiftId),
    getSyncState: (shiftId: string) =>
      this.inv("shift:get-sync-state", shiftId) as Promise<ShiftSyncState>,
    getActiveByTerminal: (b: string, t: string) =>
      this.inv("shift:get-active-by-terminal", b, t),
    getActiveByTerminalLoose: (t: string) =>
      this.inv("shift:get-active-by-terminal-loose", t),
    getActiveCashierByTerminal: (b: string, t: string) =>
      this.inv("shift:get-active-cashier-by-terminal", b, t),
    getCheckInEligibility: (b: string, t: string) =>
      this.inv(
        "shift:get-check-in-eligibility",
        b,
        t,
      ) as Promise<ShiftCheckInEligibility>,
    getActiveCashierByTerminalLoose: (t: string) =>
      this.inv("shift:get-active-cashier-by-terminal-loose", t),
    getSummary: (id: string, opts?: { skipBackfill?: boolean }): Promise<ShiftSummaryResult> =>
      this.inv("shift:get-summary", id, opts),
    recordExpense: (p: RecordExpenseParams) =>
      this.inv("shift:record-expense", p),
    deleteExpense: (p: DeleteShiftExpenseParams) =>
      this.inv("shift:delete-expense", p),
    getExpenses: (id: string) => this.inv("shift:get-expenses", id),
    recordStaffPayment: (p: RecordStaffPaymentParams) =>
      this.inv("shift:record-staff-payment", p),
    updateStaffPayment: (p: UpdateStaffPaymentParams) =>
      this.inv("shift:update-staff-payment", p),
    deleteStaffPayment: (p: DeleteStaffPaymentParams) =>
      this.inv("shift:delete-staff-payment", p),
    getStaffPayments: (id: string) => this.inv("shift:get-staff-payments", id),
    getStaffPaymentsByStaff: (params: any) =>
      this.inv("shift:get-staff-payments-by-staff", params),
    getStaffPaymentTotalForDate: (staffId: string, date: string) =>
      this.inv("shift:get-staff-payment-total-for-date", staffId, date),
    getScheduledShifts: (params: any) =>
      this.inv("shift:get-scheduled-shifts", params),
    getTodayScheduledShifts: (branchId: string) =>
      this.inv("shift:get-today-scheduled-shifts", branchId),
    backfillDriverEarnings: (p: { shiftId?: string; date?: string }) =>
      this.inv("shift:backfill-driver-earnings", p),
  };

  drivers = {
    recordEarning: (p: any) => this.inv("driver:record-earning", p),
    getEarnings: (id: string) => this.inv("driver:get-earnings", id),
    getShiftSummary: (id: string) => this.inv("driver:get-shift-summary", id),
    getActive: (branchId: string) => this.inv("driver:get-active", branchId),
  };

  deliveryZones = {
    trackValidation: (d: any) => this.inv("delivery-zone:track-validation", d),
    getAnalytics: (f?: any) => this.inv("delivery-zone:get-analytics", f),
    requestOverride: (d: any) => this.inv("delivery-zone:request-override", d),
    cacheRefresh: (payload?: { branchId?: string; branch_id?: string }) =>
      this.inv("delivery-zone:cache-refresh", payload || {}),
    validateLocal: (payload: any) =>
      this.inv("delivery-zone:validate-local", payload),
  };

  address = {
    searchLocal: (payload: {
      query: string;
      branchId?: string;
      branch_id?: string;
      limit?: number;
    }) => this.inv("address:search-local", payload),
    upsertLocalCandidate: (payload: Record<string, unknown>) =>
      this.inv("address:upsert-local-candidate", payload),
  };

  reports = {
    getTodayStatistics: (p: { branchId: string }) =>
      this.inv("report:get-today-statistics", p),
    getSalesTrend: (p: { branchId: string; days: number }) =>
      this.inv("report:get-sales-trend", p),
    getTopItems: (p: { branchId: string; date?: string; limit?: number }) =>
      this.inv("report:get-top-items", p),
    getWeeklyTopItems: (p: { branchId: string; limit?: number }) =>
      this.inv("report:get-weekly-top-items", p),
    getHourlySales: (p: { branchId: string; date?: string }) =>
      this.inv("report:get-hourly-sales", p),
    getPaymentMethodBreakdown: (p: { branchId: string; date?: string }) =>
      this.inv("report:get-payment-method-breakdown", p),
    getOrderTypeBreakdown: (p: { branchId: string; date?: string }) =>
      this.inv("report:get-order-type-breakdown", p),
    generateZReport: (p: { branchId: string; date?: string }) =>
      this.inv("report:generate-z-report", p),
    getEndOfDayStatus: (p: { branchId: string }) =>
      this.inv("report:get-end-of-day-status", p),
    getDailyStaffPerformance: (p: { branchId: string; date?: string }) =>
      this.inv("report:get-daily-staff-performance", p),
    printZReport: (p: {
      zReportId?: string;
      snapshot?: any;
      terminalName?: string;
    }) => this.inv("report:print-z-report", p),
    resolvePaymentBlocker: (p: ResolvePaymentBlockerParams) =>
      this.inv("report:resolve-payment-blocker", p),
    submitZReport: (p: { branchId: string; date?: string }) =>
      this.inv("report:submit-z-report", p),
    listZReports: (p?: ZReportListParams) => this.inv("zreport:list", p),
    getZReport: (p: { zReportId: string }) => this.inv("zreport:get", p),
  };

  menu = {
    sync: () => this.inv("menu:sync"),
    getCategories: () => this.inv("menu:get-categories"),
    getSubcategories: () => this.inv("menu:get-subcategories"),
    getIngredients: () => this.inv("menu:get-ingredients"),
    getSubcategoryIngredients: (id: string) =>
      this.inv("menu:get-subcategory-ingredients", id),
    getCombos: () => this.inv("menu:get-combos"),
    updateCategory: (id: string, u: any) =>
      this.inv("menu:update-category", id, u),
    updateSubcategory: (id: string, u: any) =>
      this.inv("menu:update-subcategory", id, u),
    updateIngredient: (id: string, u: any) =>
      this.inv("menu:update-ingredient", id, u),
    updateCombo: (id: string, u: any) => this.inv("menu:update-combo", id, u),
    triggerCheckForUpdates: () => this.inv("menu:trigger-check-for-updates"),
  };

  printer = {
    listJobs: async (params?: PrintQueueListOptions) =>
      normalizePrintQueueSnapshot(
        await this.inv("printer:list-jobs", params || {}),
      ),
    listSystemPrinters: () => this.inv("printer:list-system-printers"),
    scanNetwork: () => this.inv("printer:scan-network"),
    scanBluetooth: () => this.inv("printer:scan-bluetooth"),
    discover: (types?: string[]) => this.inv("printer:discover", types),
    add: (c: Partial<PrinterConfig>) => this.inv("printer:add", c),
    update: (id: string, u: Partial<PrinterConfig>) =>
      this.inv("printer:update", id, u),
    remove: (id: string) => this.inv("printer:remove", id),
    getAll: () => this.inv("printer:get-all"),
    get: (id: string) => this.inv("printer:get", id),
    getStatus: (id: string) => this.inv("printer:get-status", id),
    getAllStatuses: () => this.inv("printer:get-all-statuses"),
    submitJob: (j: any) => this.inv("printer:submit-job", j),
    cancelAllJobs: (params?: PrintQueueCancelAllOptions) =>
      this.inv("printer:cancel-all-jobs", params || {}) as Promise<PrintQueueCancelAllResult>,
    cancelJob: (id: string) =>
      this.inv("printer:cancel-job", id) as Promise<PrintQueueCancelJobResult>,
    pauseQueue: (params?: PrintQueueControlOptions) =>
      this.inv("printer:pause-queue", params || {}) as Promise<PrintQueuePauseResult>,
    retryJob: (id: string) =>
      this.inv("printer:retry-job", id) as Promise<PrintQueueRetryResult>,
    resumeQueue: (params?: PrintQueueControlOptions) =>
      this.inv("printer:resume-queue", params || {}) as Promise<PrintQueueResumeResult>,
    test: (id: string) => this.inv("printer:test", id),
    testDraft: (profileDraftOrPayload: any, sampleKind?: string) => {
      const payload =
        sampleKind !== undefined ||
        !profileDraftOrPayload ||
        typeof profileDraftOrPayload !== "object" ||
        Array.isArray(profileDraftOrPayload) ||
        !(
          "profileDraft" in profileDraftOrPayload ||
          "draft" in profileDraftOrPayload ||
          "printer" in profileDraftOrPayload ||
          "sampleKind" in profileDraftOrPayload
        )
          ? {
              profileDraft: profileDraftOrPayload,
              ...(sampleKind ? { sampleKind } : {}),
            }
          : profileDraftOrPayload;
      return this.inv("printer:test-draft", payload);
    },
    testGreekDirect: (id: string) => this.inv("printer:test-greek-direct", id),
    getAutoConfig: (id: string) => this.inv("printer:get-auto-config", id),
    recommendProfile: (payload: {
      name: string;
      type?: string;
      address?: string;
      paperSizeHint?: string;
    }) => this.inv("printer:recommend-profile", payload),
    diagnostics: (id: string) => this.inv("printer:diagnostics", id),
    bluetoothStatus: () => this.inv("printer:bluetooth-status"),
    openCashDrawer: (id?: string, drawer?: 1 | 2) =>
      this.inv("printer:open-cash-drawer", id, drawer),
    createProfile: (p: any) => this.inv("printer:create-profile", p),
    updateProfile: (p: any) => this.inv("printer:update-profile", p),
    deleteProfile: (id: string) => this.inv("printer:delete-profile", id),
    listProfiles: () => this.inv("printer:list-profiles"),
    getProfile: (id: string) => this.inv("printer:get-profile", id),
    setDefaultProfile: (id: string) =>
      this.inv("printer:set-default-profile", id),
    getDefaultProfile: () => this.inv("printer:get-default-profile"),
    reprintJob: (request: PrintQueueReprintRequest | string) =>
      this.inv("print:reprint-job", request) as Promise<PrintQueueReprintResult>,
  };

  // Wave 5 H: hardware.* channel names were the only namespace using
  // raw `snake_case` (e.g. `scale_connect`). `inv()` pipes the channel
  // through `toCmd()` which replaces `:` and `-` with `_` — so
  // `scale-connect` and `scale_connect` happened to collide at the
  // Rust side. The inconsistency was invisible at runtime but would
  // silently break any future Rust rename that followed the standard
  // kebab-case convention. Every hardware channel is now kebab-case,
  // matching the rest of this file.
  hardware = {
    scaleConnect: (p: { port: string; baud?: number; protocol?: string }) =>
      this.inv("scale-connect", p),
    scaleDisconnect: () => this.inv("scale-disconnect"),
    scaleReadWeight: () => this.inv("scale-read-weight"),
    scaleTare: () => this.inv("scale-tare"),
    displayConnect: (p: {
      connectionType: string;
      target: string;
      portNumber?: number;
      baudRate?: number;
    }) => this.inv("display-connect", p),
    displayDisconnect: () => this.inv("display-disconnect"),
    displayShowLine: (line1: string, line2?: string) =>
      this.inv("display-show-line", line1, line2),
    displayShowItem: (p: {
      name: string;
      price: number;
      qty?: number;
      currency?: string;
    }) => this.inv("display-show-item", p),
    displayShowTotal: (p: {
      subtotal: number;
      tax?: number;
      total: number;
      currency?: string;
    }) => this.inv("display-show-total", p),
    displayClear: () => this.inv("display-clear"),
    scannerSerialStart: (p: { port: string; baud?: number }) =>
      this.inv("scanner-serial-start", p),
    scannerSerialStop: () => this.inv("scanner-serial-stop"),
    listSerialPorts: () => this.inv("serial:list-ports"),
    loyaltyReaderStart: () => this.inv("loyalty-reader-start"),
    loyaltyReaderStop: () => this.inv("loyalty-reader-stop"),
    loyaltyProcessCard: (uid: string) => this.inv("loyalty-process-card", uid),
    getStatus: () => this.inv("hardware:get-status"),
    reconnect: (deviceType: string) =>
      this.inv("hardware:reconnect", deviceType),
  };

  giftCardCheckout = {
    redeemForOrder: (payload: GiftCardRedeemForOrderRequest) =>
      this.inv("gift-card:redeem-for-order", payload),
    reconcileOrder: (payload: GiftCardOrderRequest) =>
      this.inv("gift-card:reconcile-order", payload),
    fiscalReadiness: (payload?: GiftCardFiscalReadinessRequest) =>
      this.inv("gift-card:fiscal-readiness", payload ?? {}),
    fiscalFinalize: (payload: GiftCardOrderRequest) =>
      this.inv("gift-card:fiscal-finalize", payload),
    fiscalReconcile: (payload: GiftCardOrderRequest) =>
      this.inv("gift-card:fiscal-reconcile", payload),
  };

  shiftFinancialOpening = {
    begin: (payload: ShiftFinancialOpeningBeginRequest) =>
      this.inv("shift:financial-opening-begin", payload),
    authorize: (payload: ShiftFinancialOpeningAuthorizeRequest) =>
      this.inv("shift:financial-opening-authorize", payload),
    status: (payload?: ShiftFinancialOpeningStatusRequest) =>
      this.inv("shift:financial-opening-status", payload ?? {}),
    clearAuthorization: () =>
      this.inv("shift:financial-opening-clear-authorization", {}),
  };

  shiftFinancialClosing = {
    authorize: (payload: ShiftFinancialClosingAuthorizeRequest) =>
      this.inv("shift:financial-closing-authorize", payload),
    listPending: (payload: ShiftFinancialClosingListPendingRequest) =>
      this.inv("shift:financial-closing-list-pending", payload),
    status: (payload: ShiftFinancialClosingStatusRequest) =>
      this.inv("shift:financial-closing-status", payload),
    retry: (payload: ShiftFinancialClosingRetryRequest) =>
      this.inv("shift:financial-closing-retry", payload),
  };

  giftFunding = {
    prepare: (payload: GiftFundingPrepareRequest) =>
      this.inv("gift-funding:prepare", payload),
    beginCollection: (payload: GiftFundingAttemptRequest) =>
      this.inv("gift-funding:begin-collection", payload),
    complete: (payload: GiftFundingCompleteRequest) =>
      this.inv("gift-funding:complete", payload),
    cancel: (payload: GiftFundingCancelRequest) =>
      this.inv("gift-funding:cancel", payload),
    recover: (payload: GiftFundingAttemptRequest) =>
      this.inv("gift-funding:recover", payload),
    authorizeManager: (payload: GiftFundingAuthorizeManagerRequest) =>
      this.inv("gift-funding:authorize-manager", payload),
    grant: (payload: GiftFundingGrantRequest) =>
      this.inv("gift-funding:grant", payload),
    status: (payload?: GiftFundingStatusRequest) =>
      this.inv("gift-funding:status", payload ?? {}),
    refreshDrawer: (payload: GiftFundingRefreshDrawerRequest) =>
      this.inv("gift-funding:refresh-drawer", payload),
    closeBlocker: (payload?: GiftFundingCloseBlockerRequest) =>
      this.inv("gift-funding:close-blocker", payload ?? {}),
    availability: (payload: GiftFundingAvailabilityRequest) =>
      this.inv("gift-funding:availability", payload),
  };

  giftReturns = {
    authorize: (payload: GiftReturnAuthorizeRequest) =>
      this.inv("gift-return:authorize", payload),
    begin: (payload: GiftReturnBeginRequest) => this.inv("gift-return:begin", payload),
    recover: (payload: GiftReturnRecoverRequest) => this.inv("gift-return:recover", payload),
    status: (payload?: GiftReturnStatusRequest) =>
      this.inv("gift-return:status", payload ?? {}),
  };

  ecr = {
    discoverDevices: (types?: string[], timeout?: number) =>
      this.inv("ecr:discover-devices", types, timeout),
    getDevices: () => this.inv("ecr:get-devices"),
    getDevice: (id: string) => this.inv("ecr:get-device", id),
    addDevice: (c: any) => this.inv("ecr:add-device", c),
    updateDevice: (id: string, u: any) => this.inv("ecr:update-device", id, u),
    removeDevice: (id: string) => this.inv("ecr:remove-device", id),
    getDefaultTerminal: () => this.inv("ecr:get-default-terminal"),
    getDeviceAdmission: (options?: { refresh?: boolean }) =>
      this.inv("ecr:get-device-admission", options),
    connectDevice: (id: string) => this.inv("ecr:connect-device", id),
    disconnectDevice: (id: string) => this.inv("ecr:disconnect-device", id),
    getDeviceStatus: (id: string) => this.inv("ecr:get-device-status", id),
    getAllStatuses: () => this.inv("ecr:get-all-statuses"),
    processPayment: (amt: number, o?: EcrPaymentOptions) =>
      this.inv("ecr:process-payment", amt, o),
    processRefund: (amt: number, o?: EcrRefundOptions) =>
      this.inv("ecr:process-refund", amt, o),
    voidTransaction: (tid: string, did?: string) =>
      this.inv("ecr:void-transaction", tid, did),
    cancelTransaction: (did: string) => this.inv("ecr:cancel-transaction", did),
    settlement: (did?: string) => this.inv("ecr:settlement", did),
    getRecentTransactions: (limit?: number) =>
      this.inv("ecr:get-recent-transactions", limit),
    queryTransactions: (f: any) => this.inv("ecr:query-transactions", f),
    getTransactionStats: (f?: any) => this.inv("ecr:get-transaction-stats", f),
    getTransactionForOrder: (oid: string) =>
      this.inv("ecr:get-transaction-for-order", oid),
    checkoutDirectSale: (checkoutRequestId: string) =>
      this.inv("ecr:checkout-direct-sale", checkoutRequestId),
    testConnection: (did: string) => this.inv("ecr:test-connection", did),
    testPrint: (did: string) => this.inv("ecr:test-print", did),
    fiscalPrint: (oid: string) => this.inv("ecr:fiscal-print", oid),
    // Runtime allow-list, not just a type: a caller that passes anything other
    // than the two fixed actions never reaches the native command at all.
    capSetup: (action: CapSetupAction): Promise<CapSetupResult> =>
      (CAP_SETUP_ACTIONS as readonly string[]).includes(action)
        ? this.inv("ecr:cap-setup", action)
        : Promise.reject(new Error("CAP_SETUP_UNKNOWN_ACTION")),
    capDiscover: (): Promise<CapDiscoveryResult> => this.inv("ecr:cap-discover"),
  };

  callerid = {
    start: () => this.inv("callerid:start"),
    stop: () => this.inv("callerid:stop"),
    getStatus: () => this.inv("callerid:get-status"),
    recentCalls: (options?: { limit?: number }) =>
      this.inv("callerid:recent-calls", options),
    recordCallAction: (action: {
      callId?: string;
      number?: string;
      occurredAt?: string;
      customerId?: string;
    }) => this.inv("callerid:record-call-action", action),
    saveConfig: (config: any) => this.inv("callerid:save-config", config),
    getConfig: () => this.inv("callerid:get-config"),
    testConnection: (config?: any) => this.inv("callerid:test", config),
    getFirewallStatus: () => this.inv("callerid:firewall-status"),
    enableFirewall: () => this.inv("callerid:firewall-enable"),
    removeFirewall: () => this.inv("callerid:firewall-remove"),
  };

  loyalty = {
    getSettings: () => this.inv("loyalty:get-settings"),
    syncSettings: () => this.inv("loyalty:sync-settings"),
    syncCustomers: (options?: { force?: boolean }) => this.inv("loyalty:sync-customers", options),
    getCustomers: (opts?: { search?: string }) =>
      this.inv("loyalty:get-customers", opts),
    getCustomerBalance: (customerId: string) =>
      this.inv("loyalty:get-balance", { customerId }),
    lookupByPhone: (phone: string) =>
      this.inv("loyalty:lookup-phone", { phone }),
    lookupByCard: (uid: string) => this.inv("loyalty:lookup-card", { uid }),
    earnPoints: (opts: {
      customerId: string;
      orderId?: string;
      amount: number;
    }) => this.inv("loyalty:earn", opts),
    redeemPoints: (opts: {
      customerId: string;
      points: number;
      orderId?: string;
      checkoutReservation?: boolean;
    }) => this.inv("loyalty:redeem", opts),
    releaseRedemption: (opts: { orderId: string }) => this.inv("loyalty:release-redemption", opts),
    getTransactions: (customerId: string) =>
      this.inv("loyalty:transactions", { customerId }),
  };

  modules = {
    fetchFromAdmin: () => this.inv("modules:fetch-from-admin"),
    getCached: () => this.inv("modules:get-cached"),
    saveCache: (m: any[]) => this.inv("modules:save-cache", m),
  };

  branchData = {
    getTables: (params?: TableBridgeListParams) =>
      this.inv("branch-data:get-tables", params || {}),
    getStaffSchedule: (params: StaffScheduleListParams) =>
      this.inv("branch-data:get-staff-schedule", params),
    getDeliveryZones: (params?: { branchId?: string; branch_id?: string }) =>
      this.inv("branch-data:get-delivery-zones", params || {}),
    getCatalogOffers: (params?: {
      branchId?: string;
      branch_id?: string;
      catalogType?: string;
      catalog_type?: string;
      includeInactive?: boolean;
      include_inactive?: boolean;
    }) => this.inv("branch-data:get-catalog-offers", params || {}),
    validateCoupon: (params: {
      code: string;
      order_total?: number;
      orderTotal?: number;
      branchId?: string;
      branch_id?: string;
    }) => this.inv("branch-data:validate-coupon", params),
    getBundleStatus: (params?: { branchId?: string; branch_id?: string }) =>
      this.inv("branch-data:get-bundle-status", params || {}),
  };

  updates = {
    check: () => this.inv("update:check"),
    download: () => this.inv("update:download"),
    cancelDownload: () => this.inv("update:cancel-download"),
    install: () => this.inv("update:install"),
    scheduleInstall: () => this.inv("update:schedule-install"),
    getState: () => this.inv("update:get-state"),
    setChannel: (ch: "stable" | "beta") => this.inv("update:set-channel", ch),
  };

  window = {
    startDrag: () => this.inv("window-start-drag"),
    getPosition: () => this.inv("window-get-position"),
    setPosition: (position: WindowPosition) =>
      this.inv("window-set-position", position),
    minimize: () => this.inv("window-minimize"),
    maximize: () => this.inv("window-maximize"),
    close: () => this.inv("window-close"),
    toggleFullscreen: () => this.inv("window-toggle-fullscreen"),
    getState: () => this.inv("window-get-state"),
    reload: async () => {
      globalThis.location.reload();
    },
    forceReload: async () => {
      globalThis.location.reload();
    },
    toggleDevtools: () => this.inv("window-toggle-devtools"),
    zoomIn: () => this.inv("window-zoom-in"),
    zoomOut: () => this.inv("window-zoom-out"),
    zoomReset: () => this.inv("window-zoom-reset"),
  };

  externalDisplay = {
    getCapabilities: () => this.inv("display:list-monitors"),
    open: (params: ExternalDisplayOpenParams) =>
      this.inv("display:open-window", params),
    close: (params: ExternalDisplayCloseParams) =>
      this.inv("display:close-window", params),
  };

  adminApi = {
    fetchFromAdmin: (path: string, opts?: any) =>
      this.inv("api:fetch-from-admin", path, opts),
  };

  database = {
    healthCheck: () => this.inv("database:health-check"),
    getStats: () => this.inv("database:get-stats"),
    reset: () => this.inv("database:reset"),
    clearOperationalData: () => this.inv("database:clear-operational-data"),
  };

  clipboard = {
    readText: () => this.inv("clipboard:read-text"),
    writeText: (text: string) => this.inv("clipboard:write-text", text),
  };

  notifications = {
    show: (data: any) => this.inv("show-notification", data),
  };

  labels = {
    print: (req: any, pid?: string) => this.inv("label:print", req, pid),
    printBatch: (items: any[], lt?: string, pid?: string) =>
      this.inv("label:print-batch", items, lt, pid),
  };

  refunds = {
    refundPayment: (params: {
      paymentId: string;
      amount: number;
      reason: string;
      staffId?: string;
      staffShiftId?: string;
      orderId?: string;
      refundMethod?: "cash" | "card" | "other";
      cashHandler?: "cashier_drawer" | "driver_shift";
      adjustmentContext?: "manual" | "edit_settlement";
    }) => this.inv("refund:payment", params),
    voidPayment: (params: {
      paymentId: string;
      reason: string;
      staffId?: string;
      staffShiftId?: string;
    }) => this.inv("refund:void-payment", params),
    listOrderAdjustments: (orderId: string) =>
      this.inv("refund:list-order-adjustments", orderId),
    getPaymentBalance: (paymentId: string) =>
      this.inv("refund:get-payment-balance", paymentId),
  };

  diagnostics = {
    getAbout: () => this.inv("diagnostics:get-about"),
    getSystemHealth: (options?: { localOnly?: boolean }) =>
      this.inv("diagnostics:get-system-health", ...(options ? [options] : [])),
    export: (options?: DiagnosticsExportOptions) =>
      this.inv("diagnostics:export", ...buildDiagnosticsExportArgs(options)),
    openExportDir: (path: string) =>
      this.inv("diagnostics:open-export-dir", { path }),
    sendRemoteIncident: (options?: DiagnosticsExportOptions) => this.inv("diagnostics:send-remote-incident", ...buildDiagnosticsExportArgs(options)),
    listReports: () => this.inv("diagnostics:list-reports"),
    checkDeliveredOrders: () => this.inv("diagnostic:check-delivered-orders"),
    fixMissingDriverIds: (driverId: string) =>
      this.inv("diagnostic:fix-missing-driver-ids", driverId),
  };

  recovery = {
    listPoints: () => this.inv("recovery:list-points"),
    createSnapshot: () => this.inv("recovery:create-snapshot"),
    createPreActionSnapshot: () =>
      this.inv("recovery:create-pre-action-snapshot"),
    exportCurrent: () => this.inv("recovery:export-current"),
    exportPoint: (pointId: string) =>
      this.inv("recovery:export-point", { pointId }),
    restorePoint: (pointId: string) =>
      this.inv("recovery:restore-point", { pointId }),
    openDir: (path?: string) =>
      path
        ? this.inv("recovery:open-dir", { path })
        : this.inv("recovery:open-dir"),
    executeAction: (request: RecoveryActionRequest) =>
      this.inv("recovery:execute-action", request),
    recordActionLog: (entry: RecoveryActionLogEntry) =>
      this.inv("recovery:record-action-log", entry),
    listActionLog: (limit?: number) =>
      this.inv("recovery:list-action-log", limit ? { limit } : undefined),
    zGateSetAside: (request?: ZGateSetAsideRequest) =>
      this.inv("recovery:z-gate-set-aside", request ?? { action: "list" }),
  };
}

// ============================================================================
// Bridge Singleton
// ============================================================================

let _bridge: PlatformBridge | null = null;

/**
 * Get the platform bridge singleton.
 * Automatically selects the native Tauri bridge for desktop runtime.
 */
export function getBridge(): PlatformBridge {
  if (_bridge) return _bridge;

  const platform = detectPlatform();

  switch (platform) {
    case "tauri":
      _bridge = new TauriBridge();
      break;
    case "browser":
      // In browser mode, create a proxy stub that logs warnings
      _bridge = createBrowserStub();
      break;
  }

  return _bridge;
}

/** Alias for getBridge() to match the requested API. */
export function createBridge(): PlatformBridge {
  return getBridge();
}

/**
 * Override the bridge singleton (useful for testing).
 */
export function setBridge(bridge: PlatformBridge): void {
  _bridge = bridge;
}

/**
 * Reset the cached bridge (useful for testing).
 */
export function resetBridge(): void {
  _bridge = null;
}

/**
 * Creates a Proxy-based stub where every call rejects with a descriptive error.
 * Useful for running the UI in a plain browser during development.
 */
function createBrowserStub(): PlatformBridge {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const handler: ProxyHandler<any> = {
    get(_target, prop) {
      if (prop === "invoke") {
        return (...args: unknown[]) => {
          console.warn(
            `[BrowserStub] IPC invoke not available in browser:`,
            args,
          );
          return Promise.reject(
            new Error("IPC not available in browser environment"),
          );
        };
      }
      return new Proxy(
        {},
        {
          get(_t, method) {
            return (...args: unknown[]) => {
              console.warn(
                `[BrowserStub] ${String(prop)}.${String(method)} not available in browser`,
                args,
              );
              return Promise.reject(
                new Error(
                  `${String(prop)}.${String(method)} is not available in browser environment`,
                ),
              );
            };
          },
        },
      );
    },
  };

  return new Proxy({}, handler) as PlatformBridge;
}
