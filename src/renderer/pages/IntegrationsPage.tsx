/**
 * IntegrationsPage - Plugin integrations management for Desktop POS
 *
 * Features:
 * - Available integrations list with module-based filtering
 * - Connection status indicators
 * - Enable/disable toggles
 * - Configuration panels per integration
 * - Sync status display
 *
 * @since 2.4.0
 */

import { useSupportSession } from '../hooks/useSupportSession';
import React, { useState, useEffect, useMemo, useCallback, memo, useRef } from 'react';
import { motion } from 'framer-motion';
import { useTranslation } from 'react-i18next';
import { toast } from 'react-hot-toast';
import { useTheme } from '../contexts/theme-context';
import { useAcquiredModules, MODULE_IDS } from '../hooks/useAcquiredModules';
import { LiquidGlassModal, POSGlassButton, POSGlassInput } from '../components/ui/pos-glass-components';
import { formatTime } from '../utils/format';
import {
  callerIdGetServerConfig,
  callerIdGetStatus,
  type CallerIdServerConfig,
  type CallerIdStatus,
} from '../services/CallerIdService';
import {
  Plug,
  CheckCircle,
  XCircle,
  AlertCircle,
  HelpCircle,
  Info,
  RefreshCw,
  Settings,
  Truck,
  Building2,
  FileText,
  Wifi,
  WifiOff,
  Loader2,
  ChevronDown,
  ChevronUp,
  Pizza,
  Bike,
  Package,
  Home,
  Plane,
  Receipt,
  Lock,
  CreditCard,
  BarChart3,
  ShoppingCart,
  Phone,
  ExternalLink,
} from 'lucide-react';
import { posApiGet, posApiPost } from '../utils/api-helpers';
import { openExternalUrl } from '../utils/external-url';
import { normalizeAdminDashboardUrl } from '../utils/connection-code';
import { useTerminalSettings } from '../hooks/useTerminalSettings';
import { getOfflineActionState } from '../services/offline-page-capabilities';
import { getPluginLogo } from '../utils/plugin-icons';
import { pageMotionContainer, pageMotionItem } from '../components/ui/page-motion';
import { getBridge } from '../../lib';
import { pluginReadScope, rememberStorePlugins } from '../services/store-acquisitions';
import { assignedCustomerMessaging } from '../../../../shared/pos/terminal-plugin-assignment';
import { getCachedTerminalCredentials } from '../services/terminal-credentials';
import { useIntegrationRefresh } from '../hooks/useIntegrationRefresh';
import {
  isPaymentSetupPlugin, resolvePaymentPluginSetup, PAYMENT_SETUP_COPY,
  type PaymentPluginSetupView,
} from '../utils/payment-plugin-setup';
import {
  MYDATA_FISCAL_DEVICE_ID, DEFAULT_MYDATA_CAP_SETTINGS, readMyDataCapSettings,
  myDataConnectionTypeFromSaved, buildMyDataDeviceSettings, validateMyDataCapSettings,
  verifyAndSaveMyDataDevice, normalizeMyDataProtocol, isMyDataFiscalProtocol,
  getMyDataCapPrefill,
  myDataCapTargetMatches,
  myDataVoucherCodeIssue,
} from '../utils/mydata-device-setup';
import { MyDataCapSetupAssistant, type MyDataCapSetupStatus } from '../components/integrations/MyDataCapSetupAssistant';
import { MyDataCashierDiscovery } from '../components/integrations/MyDataCashierDiscovery';

// ============================================================
// TYPES
// ============================================================

type IntegrationCategory = 'delivery' | 'hotel' | 'government' | 'payment' | 'analytics' | 'ecommerce' | 'communications' | 'other';

interface Integration {
  id: string;
  name: string;
  description: string;
  icon: React.ReactNode;
  category: IntegrationCategory;
  requiredModule?: string;
  requiresPartnerCredentials?: boolean;
}

// 'unknown' is used only where the till cannot observe the real state (today:
// the terminal-owned Caller ID card while its local status cannot be read). It
// is never counted as connected, disconnected or pending.
type IntegrationStatus = 'error' | 'connected' | 'disconnected' | 'pending' | 'unknown';

interface IntegrationWithStatus extends Integration {
  status: IntegrationStatus;
  environment?: 'test' | 'production';
  lastSyncedAt?: string;
  settings?: {
    environment?: 'test' | 'production' | null;
    auto_accept_orders?: boolean;
    auto_accept_prep_minutes?: number;
    store_status_override?: string;
    target_terminal_id?: string | null;
  };
  onboardingStatus?: string;
  sandboxStatus?: string;
  productionStatus?: string;
  diagnostics?: Record<string, unknown>;
  lastError?: string | null;
  readOnlyAdminSetup?: boolean;
  /** Branch whose licence list this card came from (verified against the terminal). */
  branchId?: string;
  paymentSetup?: PaymentPluginSetupView;
  /** caller_id only: server facts the terminal-owned card status is resolved from. */
  callerIdHints?: CallerIdServerHints;
  /** caller_id only: the terminal-local card state overlaid by the page. */
  callerIdCard?: CallerIdCardView;
}

/**
 * Optional per-terminal Caller ID facts from GET /pos/integrations
 * (`caller_id` block on the caller_id entry). Older servers do not send it.
 * It carries no IP addresses and no phone numbers.
 */
interface RemoteCallerIdBlock {
  status_owner?: string | null;
  configured_line_count?: number | null;
  this_terminal_is_source?: boolean | null;
  this_terminal_receives?: boolean | null;
}

interface RemoteIntegrationPayload {
  id?: string;
  plugin_id?: string | null;
  provider?: string | null;
  name?: string | null;
  description?: string | null;
  category?: string | null;
  is_purchased?: boolean;
  is_active?: boolean;
  is_enabled?: boolean;
  environment?: 'test' | 'production' | null;
  status?: string | null;
  requires_partner_credentials?: boolean;
  read_only_admin_setup?: boolean;
  payment_setup?: unknown;
  settings?: IntegrationWithStatus['settings'];
  last_sync_at?: string | null;
  onboarding_status?: string | null;
  sandbox_status?: string | null;
  production_status?: string | null;
  diagnostics?: Record<string, unknown> | null;
  last_error?: string | null;
  caller_id?: RemoteCallerIdBlock | null;
  branch_id?: string | null;
}

interface IntegrationStats {
  total: number;
  connected: number;
  disconnected: number;
  pending: number;
}

// ============================================================
// CONSTANTS
// ============================================================

const MYDATA_FISCAL_TAX_RATES = [
  { code: 'A', rate: 24, label: 'Standard' },
  { code: 'B', rate: 13, label: 'Reduced' },
  { code: 'C', rate: 6, label: 'Super reduced' },
  { code: 'D', rate: 0, label: 'Zero' },
] as const;

const ALL_INTEGRATIONS: Integration[] = [
  // Delivery plugins - require 'delivery' module
  {
    id: 'efood',
    name: 'e-food',
    description: 'Greece\'s leading food delivery platform',
    icon: <Pizza className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'wolt',
    name: 'Wolt',
    description: 'Food delivery and discovery platform',
    icon: <Bike className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'box',
    name: 'BOX',
    description: 'BOX by COSMOTE — delivery orders at the till',
    icon: <Package className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'glovo',
    name: 'Glovo',
    description: 'Glovo ordering and menu integration',
    icon: <Truck className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'bolt_food',
    name: 'Bolt Food',
    description: 'Bolt Food ordering and status integration',
    icon: <Bike className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'uber_eats',
    name: 'Uber Eats',
    description: 'Uber Eats ordering and menu integration',
    icon: <Truck className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'just_eat_takeaway',
    name: 'Just Eat / Takeaway.com',
    description: 'Just Eat and Takeaway.com ordering integration',
    icon: <Package className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'deliveroo',
    name: 'Deliveroo',
    description: 'Deliveroo order and menu integration',
    icon: <Bike className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'foodora',
    name: 'foodora',
    description: 'foodora order and menu integration',
    icon: <Pizza className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  {
    id: 'smood',
    name: 'Smood',
    description: 'Swiss Smood food delivery integration',
    icon: <Truck className="w-6 h-6" />,
    category: 'delivery',
    requiredModule: MODULE_IDS.DELIVERY,
  },
  // Hotel plugins - require 'rooms' module
  {
    id: 'booking',
    name: 'Booking.com',
    description: 'World\'s leading hotel booking platform',
    icon: <Building2 className="w-6 h-6" />,
    category: 'hotel',
    requiredModule: MODULE_IDS.ROOMS,
  },
  {
    id: 'airbnb',
    name: 'Airbnb',
    description: 'Vacation rentals and experiences',
    icon: <Home className="w-6 h-6" />,
    category: 'hotel',
    requiredModule: MODULE_IDS.ROOMS,
  },
  {
    id: 'expedia',
    name: 'Expedia',
    description: 'Travel booking and hotel reservations',
    icon: <Plane className="w-6 h-6" />,
    category: 'hotel',
    requiredModule: MODULE_IDS.ROOMS,
  },
  {
    id: 'tripadvisor',
    name: 'TripAdvisor',
    description: 'Travel reviews and hotel booking',
    icon: <Building2 className="w-6 h-6" />,
    category: 'hotel',
    requiredModule: MODULE_IDS.ROOMS,
  },
  {
    id: 'stripe',
    name: 'Stripe',
    description: 'Online payment processing',
    icon: <CreditCard className="w-6 h-6" />,
    category: 'payment',
  },
  {
    id: 'viva',
    name: 'Viva Wallet',
    description: 'European payment processing',
    icon: <CreditCard className="w-6 h-6" />,
    category: 'payment',
  },
  {
    id: 'twint',
    name: 'TWINT',
    description: 'TWINT payments',
    icon: <CreditCard className="w-6 h-6" />,
    category: 'payment',
  },
  {
    id: 'worldline_terminals',
    name: 'Worldline Terminals',
    description: 'Worldline payment terminals',
    icon: <CreditCard className="w-6 h-6" />,
    category: 'payment',
  },
  {
    id: 'google_analytics',
    name: 'Google Analytics',
    description: 'Website and app analytics',
    icon: <BarChart3 className="w-6 h-6" />,
    category: 'analytics',
  },
  {
    id: 'woocommerce',
    name: 'WooCommerce',
    description: 'WooCommerce product and order sync',
    icon: <ShoppingCart className="w-6 h-6" />,
    category: 'ecommerce',
    requiredModule: MODULE_IDS.PRODUCT_CATALOG,
  },
  {
    id: 'shopify',
    name: 'Shopify',
    description: 'Shopify product and order sync',
    icon: <ShoppingCart className="w-6 h-6" />,
    category: 'ecommerce',
    requiredModule: MODULE_IDS.PRODUCT_CATALOG,
  },
  {
    id: 'caller_id',
    name: 'Caller ID (VoIP/SIP)',
    description: 'Caller ID recognition and customer lookup',
    icon: <Phone className="w-6 h-6" />,
    category: 'communications',
  },
  {
    id: 'customer_messaging',
    name: 'Customer Messaging',
    description: 'Transactional customer messaging managed in the Admin Dashboard',
    icon: <Phone className="w-6 h-6" />,
    category: 'communications',
  },
  {
    id: 'ai_receptionist',
    name: 'AI Receptionist',
    description: 'Phone messages taken by the AI Receptionist',
    icon: <Phone className="w-6 h-6" />,
    category: 'communications',
  },
  {
    id: 'mydata',
    name: 'MyData',
    description: 'Greek AADE e-invoicing compliance',
    icon: <Receipt className="w-6 h-6" />,
    category: 'government',
  },
  {
    id: 'ergani_digital_schedule',
    name: 'ERGANI/Epsilon Digital Schedule',
    description: 'Greek digital work-card and weekly schedule compliance',
    icon: <FileText className="w-6 h-6" />,
    category: 'government',
    requiredModule: MODULE_IDS.STAFF_SCHEDULE,
  },
];

const CATEGORY_CONFIG: Record<IntegrationCategory, { label: string; icon: typeof Plug }> = {
  delivery: { label: 'Delivery Platforms', icon: Truck },
  hotel: { label: 'Hotel Platforms', icon: Building2 },
  government: { label: 'Government & Compliance', icon: FileText },
  payment: { label: 'Payment Gateways', icon: CreditCard },
  analytics: { label: 'Analytics', icon: BarChart3 },
  ecommerce: { label: 'E-commerce', icon: ShoppingCart },
  communications: { label: 'Communications', icon: Phone },
  other: { label: 'Other Plugins', icon: Plug },
};

type PluginFieldKey = 'api_key' | 'api_secret' | 'merchant_id' | 'store_id' | 'store_url' | 'chain_id' | 'webhook_secret';

const PLUGIN_FORM_CONFIG: Record<string, { requiredFields: PluginFieldKey[]; supportsCommission?: boolean; supportsAutoAccept?: boolean; supportsPrepMinutes?: boolean; supportsMenuSync?: boolean; supportsAvailabilitySync?: boolean; supportsProductSync?: boolean; supportsOrderSync?: boolean; supportsInventorySync?: boolean; }> = {
  efood: { requiredFields: ['api_key', 'api_secret', 'store_id', 'chain_id', 'webhook_secret'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  // Wolt is OAuth-onboarded through Connect Wolt in the Admin Dashboard: no API
  // key or secret exists. Mirrors admin-dashboard/src/lib/plugins/required-credentials.ts;
  // the till never renders this form for wolt (Admin-Dashboard-managed setup).
  wolt: { requiredFields: ['webhook_secret', 'merchant_id'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  box: { requiredFields: ['api_key', 'api_secret', 'store_id'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  glovo: { requiredFields: ['api_key', 'store_id'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  bolt_food: { requiredFields: ['api_key', 'api_secret', 'store_id'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  uber_eats: { requiredFields: ['api_key', 'api_secret', 'store_id'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  just_eat_takeaway: { requiredFields: ['api_key', 'api_secret', 'store_id'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  deliveroo: { requiredFields: ['api_key', 'api_secret', 'merchant_id', 'store_id', 'webhook_secret'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  foodora: { requiredFields: ['api_key', 'api_secret', 'store_id', 'chain_id', 'webhook_secret'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  smood: { requiredFields: ['api_key', 'api_secret', 'store_id'], supportsCommission: true, supportsAutoAccept: true, supportsPrepMinutes: true, supportsMenuSync: true, supportsAvailabilitySync: true },
  booking: { requiredFields: ['api_key', 'api_secret', 'merchant_id'], supportsCommission: true },
  airbnb: { requiredFields: ['api_key', 'api_secret'], supportsCommission: true },
  expedia: { requiredFields: ['api_key', 'api_secret', 'merchant_id'], supportsCommission: true },
  tripadvisor: { requiredFields: ['api_key', 'api_secret'], supportsCommission: true },
  stripe: { requiredFields: ['api_key', 'api_secret'] },
  viva: { requiredFields: ['api_key', 'api_secret', 'merchant_id'] },
  google_analytics: { requiredFields: ['api_key'] },
  woocommerce: { requiredFields: ['store_url', 'api_key', 'api_secret'], supportsProductSync: true, supportsOrderSync: true, supportsInventorySync: true },
  shopify: { requiredFields: ['store_url', 'api_key', 'api_secret'], supportsProductSync: true, supportsOrderSync: true, supportsInventorySync: true },
  ergani_digital_schedule: { requiredFields: ['api_key', 'api_secret', 'merchant_id'] },
  caller_id: { requiredFields: [] },
};

const PLUGIN_FIELD_LABELS: Record<string, Partial<Record<PluginFieldKey, string>>> = {
  bolt_food: {
    api_key: 'Bolt Food Integrator ID',
    api_secret: 'Bolt Food Secret Key',
    store_id: 'Bolt Food Provider ID',
  },
  uber_eats: {
    api_key: 'Uber Eats OAuth Client ID',
    api_secret: 'Uber Eats OAuth Client Secret',
    store_id: 'Uber Eats Store ID',
  },
  just_eat_takeaway: {
    api_key: 'JET Connect API Key',
    api_secret: 'JET Webhook Secret',
    store_id: 'JET Restaurant Reference',
  },
  deliveroo: {
    api_key: 'Deliveroo OAuth Client ID',
    api_secret: 'Deliveroo OAuth Client Secret',
    merchant_id: 'Deliveroo Brand ID',
    store_id: 'Deliveroo Site ID',
    webhook_secret: 'Deliveroo Webhook Secret',
  },
  foodora: {
    api_key: 'Foodora OAuth Client ID',
    api_secret: 'Foodora OAuth Client Secret',
    store_id: 'Foodora Vendor ID',
    chain_id: 'Foodora Chain ID',
    webhook_secret: 'Foodora Webhook Secret',
  },
  smood: {
    api_key: 'Smood API Key',
    api_secret: 'Smood API/Webhook Secret',
    store_id: 'Smood Store ID',
  },
};

interface PluginFormState {
  api_key: string;
  api_secret: string;
  merchant_id: string;
  store_id: string;
  store_url: string;
  chain_id: string;
  webhook_secret: string;
  commission_pct: string;
  auto_accept_orders: boolean;
  auto_accept_prep_minutes: number;
  sync_menu: boolean;
  sync_availability: boolean;
  sync_products: boolean;
  sync_orders: boolean;
  sync_inventory: boolean;
  target_terminal_id: string | null;
}

const createEmptyPluginForm = (): PluginFormState => ({
  api_key: '',
  api_secret: '',
  merchant_id: '',
  store_id: '',
  store_url: '',
  chain_id: '',
  webhook_secret: '',
  commission_pct: '20',
  auto_accept_orders: false,
  auto_accept_prep_minutes: 20,
  sync_menu: true,
  sync_availability: true,
  sync_products: true,
  sync_orders: true,
  sync_inventory: true,
  target_terminal_id: null,
});

interface TerminalOption {
  id: string;
  name?: string | null;
  location?: string | null;
}

interface MyDataConfigFetchResult {
  ok: boolean;
  status: number;
  config?: Record<string, any>;
  providerStatus?: Record<string, any>;
  error?: string;
}

// ============================================================
// HELPER FUNCTIONS
// ============================================================

const calculateStats = (integrations: IntegrationWithStatus[]): IntegrationStats => ({
  total: integrations.length,
  connected: integrations.filter(i => i.status === 'connected').length,
  disconnected: integrations.filter(i => i.status === 'disconnected').length,
  pending: integrations.filter(i => i.status === 'pending').length,
});

/**
 * A card from the copy of the list this till saved (the office was not
 * reached): its status now is not known, so it claims none. Caller ID keeps
 * its terminal-local status.
 */
const asSavedCopyCard = (integration: IntegrationWithStatus): IntegrationWithStatus =>
  integration.id === 'caller_id' ? integration : { ...integration, status: 'unknown', lastSyncedAt: undefined };

const normalizeProviderId = (value: string) =>
  value.trim().toLowerCase().replace(/[^a-z0-9]+/g, '_').replace(/^_+|_+$/g, '');

// Plugins whose onboarding lives ONLY in the web Admin Dashboard: the till shows
// status (and last error) but never collects credentials. The server marks the
// same plugins with `read_only_admin_setup: true` (admin-dashboard-setup-plugins);
// that flag wins when present and this local set is the offline/older-server
// fallback, so a newly admin-managed plugin never opens the credential modal.
const ADMIN_DASHBOARD_SETUP_PLUGIN_IDS = new Set([
  'caller_id',
  'customer_messaging',
  'ai_receptionist',
  'efood',
  'box',
  'wolt',
  'twint',
  'worldline_terminals',
  'glovo',
  'thefork',
  'quandoo',
  'opentable',
  'dish',
  'beds24',
  'channex',
  'simplybook',
  'booksy',
  'reservio',
  'booking',
  'airbnb',
  'expedia',
  'tripadvisor',
  'stripe',
  'viva',
  'google_analytics',
  'woocommerce',
  'shopify',
]);

const usesAdminDashboardSetup = (pluginId: string, readOnlyAdminSetup?: boolean): boolean =>
  readOnlyAdminSetup === true || ADMIN_DASHBOARD_SETUP_PLUGIN_IDS.has(pluginId);

const buildAdminDashboardPluginUrl = (
  pluginId: string,
  branchId?: string | null,
  organizationId?: string | null,
): string => {
  try {
    const stored = localStorage.getItem('admin_dashboard_url') || '';
    const base = normalizeAdminDashboardUrl(stored).replace(/\/+$/, '');
    if (!base) return '';
    const params = pluginId === 'customer_messaging'
      ? new URLSearchParams({ workspace: 'customer-messaging' })
      : new URLSearchParams({ plugin: pluginId });
    if (branchId) params.set('branch_id', branchId);
    if (organizationId) params.set('organization_id', organizationId);
    return `${base}/plugins?${params.toString()}`;
  } catch {
    return '';
  }
};

const INTEGRATION_CATALOG_BY_ID = new Map(
  ALL_INTEGRATIONS.map((integration) => [normalizeProviderId(integration.id), integration])
);

const normalizeIntegrationCategory = (
  value: unknown,
  fallback: IntegrationCategory = 'other'
): IntegrationCategory => {
  if (typeof value !== 'string') return fallback;
  const normalized = normalizeProviderId(value);
  return normalized in CATEGORY_CONFIG ? normalized as IntegrationCategory : fallback;
};

const getRemoteIntegrationId = (integration: RemoteIntegrationPayload) =>
  normalizeProviderId(
    integration.plugin_id ||
    integration.provider ||
    integration.name ||
    integration.id ||
    ''
  );

const mapRemoteStatus = (integration: RemoteIntegrationPayload): IntegrationWithStatus['status'] => {
  if (isPaymentSetupPlugin(getRemoteIntegrationId(integration))) {
    return resolvePaymentPluginSetup(integration.payment_setup).status;
  }
  if (integration.is_enabled === false) return 'disconnected';
  if (getRemoteIntegrationId(integration) === 'wolt') {
    // Prepared Wolt credentials stay inactive while authorization is pending.
    if (integration.status === 'pending' || integration.status === 'error') return 'pending';
    return integration.status === 'connected' && integration.is_active !== false
      ? 'connected' : 'disconnected';
  }
  if (getRemoteIntegrationId(integration) === 'efood' && integration.onboarding_status === 'error') return 'error';
  if (integration.is_active === false) return 'disconnected';
  if (getRemoteIntegrationId(integration) === 'fiscalization_gr') {
    return integration.is_enabled === true && integration.status === 'connected'
      ? 'connected' : integration.status === 'pending' || integration.status === 'error' ? 'pending' : 'disconnected';
  }
  if (integration.provider === 'efood' || integration.plugin_id === 'efood') {
    if (integration.onboarding_status === 'sandbox_connected' || integration.onboarding_status === 'production_connected') {
      return 'connected';
    }
    if (integration.onboarding_status === 'not_configured' || integration.onboarding_status === 'disabled') {
      return 'disconnected';
    }
    return 'pending';
  }
  if (integration.status === 'connected') return 'connected';
  if (integration.status === 'pending' || integration.status === 'error') return 'pending';
  if (integration.status === 'inactive') return 'disconnected';
  return integration.is_active ? 'connected' : 'disconnected';
};

const readTerminalBranchId = (value: unknown): string | null =>
  typeof value === 'string' && value.trim() ? value.trim() : null;

// Plugin licences are per branch. The server derives the branch from the
// authenticated terminal and echoes it as `branch_id` (on the response and/or on
// each row). The list is trusted only when an echo exists and every echo names
// exactly this terminal's branch; a missing or foreign echo rejects the whole
// list (null). There is never an organization-wide fallback.
const verifyBranchScopedIntegrations = (
  data: { branch_id?: unknown; integrations?: unknown } | null | undefined,
  terminalBranchId: string | null,
): RemoteIntegrationPayload[] | null => {
  if (!terminalBranchId || !data) return null;
  const rows = Array.isArray(data.integrations) ? data.integrations as RemoteIntegrationPayload[] : [];
  const echoes = [data.branch_id, ...rows.map((row) => row?.branch_id)]
    .filter((value) => value !== undefined && value !== null);
  return echoes.length > 0 && echoes.every((value) => value === terminalBranchId) ? rows : null;
};

const readCallerIdServerHints = (remote: RemoteIntegrationPayload): CallerIdServerHints => {
  const block = remote.caller_id && typeof remote.caller_id === 'object' ? remote.caller_id : null;
  const lineCount = block?.configured_line_count;
  return {
    orgEnabled: typeof remote.is_enabled === 'boolean' ? remote.is_enabled : null,
    configuredLineCount:
      typeof lineCount === 'number' && Number.isFinite(lineCount) && lineCount >= 0 ? lineCount : null,
    thisTerminalIsSource:
      typeof block?.this_terminal_is_source === 'boolean' ? block.this_terminal_is_source : null,
  };
};

const mapPurchasedIntegration = (
  remote: RemoteIntegrationPayload, branchId: string, messagingAssigned: boolean,
): IntegrationWithStatus | null => {
  const id = getRemoteIntegrationId(remote);
  if (!id) return null;

  // Caller ID runs locally on the terminal since PR #214. For caller_id the
  // server `status`, `last_sync_at` and `last_error` come from the
  // billing-owned branch_plugin_configs row, which says nothing about whether
  // this terminal shows calls, so they are never read. The page overlays the
  // terminal-local state instead (see resolveCallerIdCardState).
  const isCallerId = id === 'caller_id';
  const isMessaging = id === 'customer_messaging';
  const hasGenericHealth = !isCallerId && !isMessaging && id !== 'ai_receptionist';
  const fallback = INTEGRATION_CATALOG_BY_ID.get(id);
  const readOnlyAdminSetup = usesAdminDashboardSetup(id, remote.read_only_admin_setup === true);
  // An admin-managed plugin is never "locked behind partner credentials" on the
  // till: the Admin Dashboard is its setup path, so the card must keep the
  // "Open Admin Dashboard" affordance instead of the amber lock.
  const requiresPartnerCredentials = !readOnlyAdminSetup && Boolean(
    remote.requires_partner_credentials ?? fallback?.requiresPartnerCredentials
  );
  const environment = remote.settings?.environment ?? remote.environment;
  const paymentSetup = isPaymentSetupPlugin(id) ? resolvePaymentPluginSetup(remote.payment_setup) : undefined;

  return {
    id,
    name: isMessaging ? 'Customer Messaging' : remote.name || fallback?.name || id.replace(/_/g, ' '),
    description: isMessaging ? fallback?.description || '' : remote.description || fallback?.description || '',
    icon: fallback?.icon || <Plug className="w-6 h-6" />,
    category: paymentSetup ? 'payment' : isMessaging || id === 'ai_receptionist' ? 'communications'
      : normalizeIntegrationCategory(remote.category, fallback?.category || 'other'),
    requiredModule: fallback?.requiredModule,
    requiresPartnerCredentials,
    status: isCallerId
      ? 'unknown'
      : isMessaging ? (messagingAssigned ? 'connected' : 'disconnected')
      : requiresPartnerCredentials ? 'pending' : mapRemoteStatus(remote),
    environment: environment === 'test' || environment === 'production' ? environment : undefined,
    lastSyncedAt: hasGenericHealth && typeof remote.last_sync_at === 'string'
      ? remote.last_sync_at : undefined,
    settings: remote.settings || undefined,
    onboardingStatus: remote.onboarding_status || undefined,
    sandboxStatus: remote.sandbox_status || undefined,
    productionStatus: remote.production_status || undefined,
    diagnostics: remote.diagnostics || undefined,
    lastError: hasGenericHealth ? remote.last_error || null : null,
    readOnlyAdminSetup,
    paymentSetup,
    ...(isCallerId ? { callerIdHints: readCallerIdServerHints(remote) } : {}),
    branchId,
  };
};

async function fetchMyDataConfigQuietly(): Promise<MyDataConfigFetchResult> {
  try {
    const result = await posApiGet<{
      config?: Record<string, any>;
      provider_status?: Record<string, any>;
    }>('/pos/mydata/config');
    if (!result.success) {
      return {
        ok: false,
        status: result.status ?? 0,
        error: result.error || `HTTP ${result.status ?? 0}`,
      };
    }

    return {
      ok: true,
      status: result.status ?? 200,
      config: result.data?.config,
      providerStatus: result.data?.provider_status,
    };
  } catch (error: any) {
    return {
      ok: false,
      status: 0,
      error: error?.message || 'Network error',
    };
  }
}

// Card status derives from branch_plugin_configs.status, but actual myDATA reporting also
// requires fiscal_provider_configs.is_enabled (surfaced as provider_status.is_enabled by
// GET /pos/mydata/config). true/false when the server answered; null = unknown (offline or
// fetch failed), in which case the card must not claim either way.
const deriveMyDataReportingEnabled = (result: MyDataConfigFetchResult): boolean | null => {
  if (result.ok) {
    if (result.config?.['mode'] === 'fiscal_device') {
      return result.config?.['status'] === 'connected';
    }
    return result.providerStatus ? result.providerStatus['is_enabled'] === true : null;
  }
  // 404 = "MyData configuration not found": nothing is configured, so nothing is reported.
  if (result.status === 404) return false;
  return null;
};

// ============================================================
// CALLER ID: TERMINAL-OWNED CARD STATUS
// ============================================================
//
// Symptom (2026-09): the Caller ID card said «Μη συνδεδεμένο» / «Ανενεργό» and
// 0/1 connected while incoming-call popups worked on the source terminal.
// Root cause: the card was bound to GET /pos/integrations `status`, which for
// caller_id is the billing marker in branch_plugin_configs — not whether this
// terminal listens. Since PR #214 Caller ID is local to the terminal, so the
// card is resolved here from the terminal's own assignment
// (/api/pos/caller-id/config, loaded once per page visit or manual refresh —
// never on a timer) and the native listener status (local IPC, polled).
// Regression tests: pages/__tests__/IntegrationsPage.caller-id-status.test.tsx.

export type CallerIdCardState =
  /** First observations have not arrived yet. */
  | 'checking'
  /** The local listener runs: this terminal shows incoming calls. */
  | 'listening_here'
  /**
   * Source terminal whose native re-check with the server failed on the
   * network. A still-valid cached lease can keep the listener running, so this
   * is neither "listening" nor a listener failure.
   */
  | 'not_verified'
  /** This terminal is the source of a line, but the listener is not running. */
  | 'configured_not_listening'
  /** The listener failed on this terminal (bind failure, refused by the server, ...). */
  | 'listener_error'
  /** The server says this terminal is a line source, but the line's setup cannot run here. */
  | 'line_setup_incomplete'
  /** A line exists for the branch, but another terminal is its source. */
  | 'other_terminal'
  /** Caller ID is switched off for the organization (organization_plugins.is_enabled = false). */
  | 'switched_off'
  /** No Caller ID line is assigned to this terminal. */
  | 'not_assigned'
  /** The state cannot be read (bridge or assignment load failed). */
  | 'unknown';

export type CallerIdConclusiveState = Exclude<CallerIdCardState, 'checking' | 'unknown'>;

export interface CallerIdServerHints {
  /** organization_plugins.is_enabled for caller_id; false = switched off for the organization. */
  orgEnabled: boolean | null;
  /** Lines configured for this branch (server `caller_id` block); null when not sent. */
  configuredLineCount: number | null;
  /** Whether the server says this terminal is a line source; null when not sent. */
  thisTerminalIsSource: boolean | null;
}

export type CallerIdObservation<T> =
  | { phase: 'idle' | 'loading'; value: T | null }
  | { phase: 'ok'; value: T }
  | { phase: 'failed'; value: T | null };

export interface CallerIdCardInput {
  hints: CallerIdServerHints;
  config: CallerIdObservation<CallerIdServerConfig>;
  listener: CallerIdObservation<CallerIdStatus>;
}

export interface CallerIdCardView {
  state: CallerIdCardState;
  /** Set only for 'unknown': the last state observed in this page visit, shown as stale. */
  lastKnown: CallerIdConclusiveState | null;
  /** Latest listener reading (fresh or last known) for the detail lines. */
  listener: CallerIdStatus | null;
  /** Adapter name for "Listening for calls from …"; null when unknown. */
  deviceLabel: string | null;
}

/**
 * Listener errors whose fix is on the server side (Admin Dashboard or a POS
 * update), so the card does not point to the local Caller ID settings.
 */
const CALLER_ID_ADMIN_SIDE_REASONS = new Set<CallerIdStatus['reason']>(['auth_failed', 'unsupported_provider']);
const CALLER_ID_LISTENER_POLL_MS = 5_000;

const CALLER_ID_DEVICE_LABELS: Record<string, string> = {
  grandstream_ht813_fxo: 'Grandstream HT813',
  grandstream_ht841_fxo: 'Grandstream HT841',
  grandstream_ht881_fxo: 'Grandstream HT881',
};

/** Card counting status: only listening counts as connected; unknown is never connected or disconnected. */
export const CALLER_ID_CARD_STATUS: Record<CallerIdCardState, IntegrationStatus> = {
  checking: 'unknown',
  listening_here: 'connected',
  not_verified: 'pending',
  configured_not_listening: 'pending',
  listener_error: 'pending',
  line_setup_incomplete: 'pending',
  other_terminal: 'disconnected',
  switched_off: 'disconnected',
  not_assigned: 'disconnected',
  unknown: 'unknown',
};

export const isConclusiveCallerIdState = (state: CallerIdCardState): state is CallerIdConclusiveState =>
  state !== 'checking' && state !== 'unknown';

/** The native bridge is untyped; accept only the fields the card reads. */
const normalizeCallerIdListenerStatus = (value: unknown): CallerIdStatus | null => {
  if (!value || typeof value !== 'object') return null;
  const record = value as Record<string, unknown>;
  const status = record.status;
  if (status !== 'listening' && status !== 'registering' && status !== 'error' && status !== 'stopped') {
    return null;
  }
  return {
    status,
    error: typeof record.error === 'string' ? record.error : undefined,
    reason: typeof record.reason === 'string' ? record.reason as CallerIdStatus['reason'] : undefined,
    registered: record.registered === true,
    callsDetected:
      typeof record.callsDetected === 'number' && Number.isFinite(record.callsDetected) ? record.callsDetected : 0,
    lastCallAt: typeof record.lastCallAt === 'string' && record.lastCallAt ? record.lastCallAt : null,
  };
};

const sameCallerIdListenerStatus = (left: CallerIdStatus, right: CallerIdStatus): boolean =>
  left.status === right.status
  && left.reason === right.reason
  && left.error === right.error
  && left.callsDetected === right.callsDetected
  && (left.lastCallAt ?? null) === (right.lastCallAt ?? null);

/**
 * Pure resolver for the Caller ID card. Local listener truth wins; the
 * assignment decides the rest. It returns 'unknown' instead of guessing
 * connected or disconnected when a needed observation failed
 * (.claude/rules/health-recovery.md).
 */
export function resolveCallerIdCardState({ hints, config, listener }: CallerIdCardInput): CallerIdCardState {
  const listenerNow = listener.phase === 'ok' ? listener.value : null;
  if (listenerNow?.status === 'listening') return 'listening_here';
  // A bound port failure only happens on a terminal that runs a source line.
  if (listenerNow?.status === 'error' && listenerNow.reason === 'port_in_use') return 'listener_error';
  // /api/pos/caller-id/config requires the organization switch, so no line can help here.
  if (hints.orgEnabled === false) return 'switched_off';

  const assignment = config.phase === 'ok' ? config.value : null;
  if (!assignment) return config.phase === 'failed' ? 'unknown' : 'checking';

  if (assignment.sourceLines.length > 0) {
    if (!listenerNow) return listener.phase === 'failed' ? 'unknown' : 'checking';
    if (listenerNow.status !== 'error') return 'configured_not_listening';
    // network_error = the native re-check of /api/pos/caller-id/config failed
    // on the network. The Rust side re-applies the cached lease (up to 72 h)
    // and then reports this error over 'listening', so the workers may still
    // show calls: not verified, not a listener failure. auth_failed and
    // unsupported_provider (401/403/426) stop the workers: a real error.
    return listenerNow.reason === 'network_error' ? 'not_verified' : 'listener_error';
  }
  // The server's caller_id block says this terminal is a line source, but
  // /config projects no source line: the line's adapter is disabled or its
  // settings do not validate, so nothing listens here.
  if (hints.thisTerminalIsSource === true) return 'line_setup_incomplete';
  // After PR #214 a receiving-only terminal shows no calls: the source terminal does.
  if (assignment.receivingLines.length > 0) return 'other_terminal';
  if ((hints.configuredLineCount ?? 0) > 0) return 'other_terminal';
  return 'not_assigned';
}

const callerIdDeviceLabel = (config: CallerIdServerConfig | null): string | null => {
  const line = config?.sourceLines[0];
  if (!line) return null;
  return CALLER_ID_DEVICE_LABELS[line.deviceProfileKey] || line.name || null;
};

export function buildCallerIdCardView(
  input: CallerIdCardInput,
  lastKnown: CallerIdConclusiveState | null,
): CallerIdCardView {
  const state = resolveCallerIdCardState(input);
  return {
    state,
    lastKnown: state === 'unknown' ? lastKnown : null,
    listener: input.listener.value,
    deviceLabel: callerIdDeviceLabel(input.config.value),
  };
}

/**
 * Terminal-local observations for the Caller ID card. The assignment
 * (/api/pos/caller-id/config: entitlement check, several queries, a lease
 * signature) is loaded once per page visit and scope, on a manual refresh, or
 * when the connection returns after a failed load — never on a timer. The
 * listener status is a local IPC call and is polled while the page is visible.
 */
function useCallerIdTerminalObservations({
  watchListener,
  loadAssignment,
  scopeKey,
}: {
  watchListener: boolean;
  loadAssignment: boolean;
  scopeKey: string;
}) {
  const [config, setConfig] = useState<CallerIdObservation<CallerIdServerConfig>>({ phase: 'idle', value: null });
  const [listener, setListener] = useState<CallerIdObservation<CallerIdStatus>>({ phase: 'idle', value: null });
  const configRequest = useRef(0);
  const listenerRequest = useRef(0);
  const loadedScope = useRef<string | null>(null);
  const loadAssignmentRef = useRef(loadAssignment);
  loadAssignmentRef.current = loadAssignment;

  const fetchAssignment = useCallback(async () => {
    const request = ++configRequest.current;
    setConfig((previous) => (previous.phase === 'idle' ? { phase: 'loading', value: null } : previous));
    try {
      const value = await callerIdGetServerConfig();
      if (request === configRequest.current) setConfig({ phase: 'ok', value });
    } catch {
      if (request === configRequest.current) {
        setConfig((previous) => ({ phase: 'failed', value: previous.value }));
      }
    }
  }, []);

  const fetchListener = useCallback(async () => {
    const request = ++listenerRequest.current;
    try {
      const value = normalizeCallerIdListenerStatus(await callerIdGetStatus());
      if (request !== listenerRequest.current) return;
      setListener((previous) => {
        if (!value) return { phase: 'failed', value: previous.value };
        // An unchanged reading keeps the same object, so the 5 s poll does not re-render the page.
        if (previous.phase === 'ok' && sameCallerIdListenerStatus(previous.value, value)) return previous;
        return { phase: 'ok', value };
      });
    } catch {
      if (request === listenerRequest.current) {
        setListener((previous) => ({ phase: 'failed', value: previous.value }));
      }
    }
  }, []);

  useEffect(() => {
    if (!loadAssignment || loadedScope.current === scopeKey) return;
    loadedScope.current = scopeKey;
    setConfig({ phase: 'idle', value: null });
    void fetchAssignment();
  }, [loadAssignment, scopeKey, fetchAssignment]);

  // Retry a failed assignment load when the connection comes back (event, not timer).
  useEffect(() => {
    if (!loadAssignment || config.phase !== 'failed') return;
    const retry = () => { void fetchAssignment(); };
    window.addEventListener('online', retry);
    return () => window.removeEventListener('online', retry);
  }, [loadAssignment, config.phase, fetchAssignment]);

  useEffect(() => {
    if (!watchListener) return;
    void fetchListener();
    const timer = window.setInterval(() => {
      if (document.visibilityState !== 'hidden') void fetchListener();
    }, CALLER_ID_LISTENER_POLL_MS);
    return () => {
      window.clearInterval(timer);
      listenerRequest.current += 1;
    };
  }, [watchListener, fetchListener]);

  const refresh = useCallback(async () => {
    await Promise.all([
      loadAssignmentRef.current ? fetchAssignment() : Promise.resolve(),
      fetchListener(),
    ]);
  }, [fetchAssignment, fetchListener]);

  return { config, listener, refresh };
}

// ============================================================
// INTEGRATION CARD COMPONENT
// ============================================================

interface IntegrationLogoProps {
  integration: Integration;
  isDark: boolean;
}

const IntegrationLogo: React.FC<IntegrationLogoProps> = ({ integration, isDark }) => {
  const logo = getPluginLogo(integration.id);

  return (
    <div
      className={`w-14 h-12 shrink-0 rounded-xl flex items-center justify-center overflow-hidden ${
        logo
          ? 'bg-white border border-gray-200'
          : isDark
          ? 'bg-zinc-900 border border-zinc-800 text-zinc-100'
          : 'bg-gray-100 text-gray-700'
      }`}
      aria-label={logo ? `${logo.label} logo` : integration.name}
    >
      {logo ? (
        <img
          src={logo.url}
          alt={logo.label}
          className="max-h-8 max-w-[44px] object-contain"
        />
      ) : (
        integration.icon
      )}
    </div>
  );
};

type Translate = ReturnType<typeof useTranslation>['t'];

const CALLER_ID_CHECKING_VIEW: CallerIdCardView = {
  state: 'checking',
  lastKnown: null,
  listener: null,
  deviceLabel: null,
};

const CALLER_ID_VISUALS: Record<CallerIdCardState, { color: string; icon: typeof Plug }> = {
  checking: { color: 'var(--pos-s-muted)', icon: Loader2 },
  listening_here: { color: 'var(--pos-s-ok)', icon: CheckCircle },
  not_verified: { color: 'var(--pos-s-warn)', icon: AlertCircle },
  configured_not_listening: { color: 'var(--pos-s-warn)', icon: AlertCircle },
  listener_error: { color: 'var(--pos-s-warn)', icon: AlertCircle },
  line_setup_incomplete: { color: 'var(--pos-s-warn)', icon: AlertCircle },
  other_terminal: { color: 'var(--pos-s-muted)', icon: Info },
  switched_off: { color: 'var(--pos-s-muted)', icon: XCircle },
  not_assigned: { color: 'var(--pos-s-muted)', icon: XCircle },
  unknown: { color: 'var(--pos-s-muted)', icon: HelpCircle },
};

const callerIdStateLabel = (t: Translate, state: CallerIdCardState): string => {
  switch (state) {
    case 'checking': return t('integrations.callerId.state.checking', 'Checking…');
    case 'listening_here': return t('integrations.callerId.state.listeningHere', 'Active on this terminal');
    case 'not_verified': return t('integrations.callerId.state.notVerified', 'Not verified with the server');
    case 'configured_not_listening': return t('integrations.callerId.state.configuredNotListening', 'Configured — not listening');
    case 'listener_error': return t('integrations.callerId.state.listenerError', 'Listener error');
    case 'line_setup_incomplete': return t('integrations.callerId.state.lineSetupIncomplete', 'Phone line setup incomplete');
    case 'other_terminal': return t('integrations.callerId.state.otherTerminal', 'Runs on another terminal');
    case 'switched_off': return t('integrations.callerId.state.switchedOff', 'Switched off for this business');
    case 'not_assigned': return t('integrations.callerId.state.notAssigned', 'Not assigned to this terminal');
    case 'unknown': return t('integrations.callerId.state.unknown', 'Status unavailable');
  }
};

const callerIdShortLabel = (t: Translate, state: CallerIdCardState): string => {
  switch (state) {
    case 'checking': return t('integrations.callerId.short.checking', 'Checking…');
    case 'listening_here': return t('integrations.callerId.short.listeningHere', 'Listening');
    case 'not_verified': return t('integrations.callerId.short.notVerified', 'Not verified');
    case 'configured_not_listening': return t('integrations.callerId.short.configuredNotListening', 'Not listening');
    case 'listener_error': return t('integrations.callerId.short.listenerError', 'Error');
    case 'line_setup_incomplete': return t('integrations.callerId.short.lineSetupIncomplete', 'Incomplete');
    case 'other_terminal': return t('integrations.callerId.short.otherTerminal', 'Other terminal');
    case 'switched_off': return t('integrations.callerId.short.switchedOff', 'Switched off');
    case 'not_assigned': return t('integrations.callerId.short.notAssigned', 'Not assigned');
    case 'unknown': return t('integrations.callerId.short.unknown', 'Unknown');
  }
};

const callerIdReasonText = (t: Translate, reason: CallerIdStatus['reason']): string => {
  switch (reason) {
    case 'port_in_use':
      return t('integrations.callerId.reason.portInUse', 'Another program is using the Caller ID port on this terminal.');
    case 'invalid_config':
      return t('integrations.callerId.reason.invalidConfig', 'The Caller ID setup on this terminal is incomplete or out of date.');
    case 'auth_failed':
      return t(
        'integrations.callerId.reason.authFailed',
        'The server did not allow Caller ID on this terminal, so it stopped listening. Check Caller ID in the Admin Dashboard.',
      );
    case 'unsupported_provider':
      return t(
        'integrations.callerId.reason.unsupported',
        'Caller ID does not support this POS version or phone service. Update the POS or check the setup in the Admin Dashboard.',
      );
    case 'timeout':
      return t('integrations.callerId.reason.timeout', 'The phone service did not answer in time. Caller ID retries automatically.');
    default:
      return t('integrations.callerId.reason.failed', 'Caller ID could not start on this terminal.');
  }
};

const isSameLocalDay = (left: Date, right: Date): boolean =>
  left.getFullYear() === right.getFullYear()
  && left.getMonth() === right.getMonth()
  && left.getDate() === right.getDate();

/** Time only for a call today, day/month and time otherwise. Null for a missing or invalid value. */
const formatCallerIdLastCall = (value: string | null | undefined, now: Date = new Date()): string | null => {
  if (!value) return null;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return null;
  return isSameLocalDay(date, now)
    ? formatTime(date, { hour: '2-digit', minute: '2-digit' })
    : formatTime(date, { day: '2-digit', month: '2-digit', hour: '2-digit', minute: '2-digit' });
};

interface CallerIdCardDetailsProps {
  view: CallerIdCardView;
  isDark: boolean;
}

/** Plain-language lines under the Caller ID badge: what happens here and what to do next. */
const CallerIdCardDetails: React.FC<CallerIdCardDetailsProps> = ({ view, isDark }) => {
  const { t } = useTranslation();
  const muted = isDark ? 'text-gray-400' : 'text-gray-600';
  const amber = isDark ? 'text-amber-300' : 'text-amber-700';
  const red = isDark ? 'text-red-300' : 'text-red-600';
  const settingsPath = [
    t('modals.connectionSettings.title', 'Settings'),
    t('settings.settingsHub.sections.hardware.label', 'Devices'),
    t('settings.peripherals.callerId.title', 'Caller ID'),
  ].join(' → ');
  const checkSettings = t('integrations.callerId.detail.checkSettings', 'Check {{path}}.', { path: settingsPath });

  switch (view.state) {
    case 'listening_here': {
      const lastCall = formatCallerIdLastCall(view.listener?.lastCallAt);
      const callsDetected = view.listener?.callsDetected ?? 0;
      return (
        <div className={`mt-2 space-y-0.5 text-xs ${muted}`} data-testid="caller-id-card-details">
          <p>
            {view.deviceLabel
              ? t('integrations.callerId.detail.listeningFrom', 'Listening for calls from {{device}}', { device: view.deviceLabel })
              : t('integrations.callerId.detail.listening', 'Listening for incoming calls')}
          </p>
          <p>
            {lastCall
              ? t('integrations.callerId.detail.lastCall', 'Last call: {{time}}', { time: lastCall })
              : callsDetected > 0
              ? t('integrations.callerId.detail.callsThisSession', 'Calls since the POS started: {{calls}}', { calls: callsDetected })
              : t('integrations.callerId.detail.noCallsYet', 'No calls since the POS started')}
          </p>
        </div>
      );
    }
    case 'not_verified':
      return (
        <p className={`mt-2 text-xs font-medium ${amber}`} data-testid="caller-id-card-details">
          {t(
            'integrations.callerId.detail.notVerified',
            'This terminal could not confirm its Caller ID setup with the server. Calls may keep appearing for a while from the last confirmed setup, and the check retries automatically.',
          )}
        </p>
      );
    case 'configured_not_listening':
      return (
        <p className={`mt-2 text-xs font-medium ${amber}`} data-testid="caller-id-card-details">
          {t('integrations.callerId.detail.notListening', 'This terminal has a Caller ID line, but it is not listening for calls.')}{' '}
          {checkSettings}
        </p>
      );
    case 'listener_error':
      return (
        <div className="mt-2 space-y-0.5 text-xs" data-testid="caller-id-card-details">
          <p className={red}>{callerIdReasonText(t, view.listener?.reason)}</p>
          {!CALLER_ID_ADMIN_SIDE_REASONS.has(view.listener?.reason) && (
            <p className={`font-medium ${amber}`}>{checkSettings}</p>
          )}
        </div>
      );
    case 'line_setup_incomplete':
      return (
        <p className={`mt-2 text-xs font-medium ${amber}`} data-testid="caller-id-card-details">
          {t(
            'integrations.callerId.detail.lineSetupIncomplete',
            "This terminal is the source of a phone line, but the line's setup is incomplete, so it is not listening. Check the phone line in the Admin Dashboard.",
          )}
        </p>
      );
    case 'other_terminal':
      return (
        <p className={`mt-2 text-xs ${muted}`} data-testid="caller-id-card-details">
          {t('integrations.callerId.detail.otherTerminal', 'Incoming calls are shown on the terminal the phone line is connected to.')}
        </p>
      );
    case 'switched_off':
      return (
        <p className={`mt-2 text-xs ${muted}`} data-testid="caller-id-card-details">
          {t('integrations.callerId.detail.switchedOff', 'Caller ID is switched off for this business. Turn it on in the Admin Dashboard.')}
        </p>
      );
    case 'not_assigned':
      return (
        <p className={`mt-2 text-xs ${muted}`} data-testid="caller-id-card-details">
          {t('integrations.callerId.detail.notAssigned', 'To show incoming calls here, assign this terminal to a phone line in the Admin Dashboard.')}
        </p>
      );
    case 'unknown':
      return (
        <p className={`mt-2 text-xs ${amber}`} data-testid="caller-id-card-details">
          {view.lastKnown
            ? t('integrations.callerId.detail.lastKnown', 'Last known: {{state}}. The status could not be refreshed.', {
                state: callerIdStateLabel(t, view.lastKnown),
              })
            : t('integrations.callerId.detail.unknown', 'Could not read the Caller ID status on this terminal. Tap refresh to try again.')}
        </p>
      );
    case 'checking':
      return null;
  }
};

interface IntegrationCardProps {
  integration: IntegrationWithStatus;
  isDark: boolean;
  toggleDisabledMessage?: string | null;
  myDataReportingEnabled: boolean | null;
  onToggle: (id: string) => void;
  onConfigure: (integration: IntegrationWithStatus) => void;
}

const IntegrationCard = memo<IntegrationCardProps>(({
  integration,
  isDark,
  toggleDisabledMessage,
  myDataReportingEnabled,
  onToggle,
  onConfigure,
}) => {
  const { t } = useTranslation();
  const isLocked = integration.requiresPartnerCredentials;
  const support = useSupportSession()?.snapshot;
  const activeSupport = support?.session_id && (support.state === 'connected' || support.state === 'executing');
  const environmentLabel = (state?: string) => {
    if (!state || state === 'not_configured') return t('integrations.mydata.notConfigured', 'Not configured');
    if (state === 'disabled') return t('integrations.status.disconnected', 'Not Connected');
    if (state === 'error') return t('common.error', 'Error');
    if (['connected', 'sandbox_connected', 'production_connected'].includes(state)) return t('integrations.status.connected', 'Connected');
    return t('integrations.status.pending', 'Pending');
  };

  const connectionProblem = (error: string) => {
    if (/efood day-start open is in progress or its outcome is unknown/i.test(error)) return t('integrations.problem.efoodOpening', 'Opening could not be confirmed. Check the shop in efood before trying again.');
    if (/Wolt token rotation could not be saved/i.test(error)) return t('integrations.problem.woltReconnect', 'Wolt could not save the renewed connection. Reconnect this shop before the session expires.');
    if (/webhook signature mismatch/i.test(error)) return t('integrations.problem.signature', 'The webhook signature did not match. Check the signing key in the dashboard.');
    if (/\b(401|403|unauthori[sz]ed|forbidden|credentials?|authentication)\b/i.test(error)) return t('integrations.problem.credentials', 'The connection could not sign in. Check the account in the dashboard.');
    if (/timeout|timed out|offline|network|unreachable|ECONN/i.test(error)) return t('integrations.problem.network', 'The service did not respond. Check your connection and try again.');
    if (/not.configured|missing|incomplete|setup/i.test(error)) return t('integrations.problem.setup', 'Setup is incomplete. Finish it in the dashboard.');
    if (/pending|activation|approval/i.test(error)) return t('integrations.problem.activation', 'Activation is pending. Check with the provider.');
    return t('integrations.problem.other', 'The connection reported a problem. Check its settings in the dashboard.');
  };

  const getStatusColor = (status: IntegrationWithStatus['status']) => {
    switch (status) {
      case 'connected': return 'var(--pos-s-ok)';
      case 'pending': return 'var(--pos-s-warn)';
      case 'disconnected': return 'var(--pos-s-muted)';
      case 'error':
      case 'unknown': return 'var(--pos-s-muted)';
    }
  };

  const getStatusIcon = (status: IntegrationWithStatus['status']) => {
    switch (status) {
      case 'connected': return CheckCircle;
      case 'error':
      case 'pending': return AlertCircle;
      case 'disconnected': return XCircle;
      case 'unknown': return HelpCircle;
    }
  };

  // Caller ID is terminal-owned: its badge, detail lines and right-hand label
  // come from the page's local overlay, never from the server plugin status.
  const callerIdCard = integration.id === 'caller_id' ? integration.callerIdCard ?? CALLER_ID_CHECKING_VIEW : null;
  const callerIdVisual = callerIdCard ? CALLER_ID_VISUALS[callerIdCard.state] : null;
  const StatusIcon = isLocked ? AlertCircle : callerIdVisual ? callerIdVisual.icon : getStatusIcon(integration.status);
  const statusColor = isLocked ? 'var(--pos-s-warn)' : callerIdVisual ? callerIdVisual.color : getStatusColor(integration.status);
  const isAdminDashboardSetup = usesAdminDashboardSetup(integration.id, integration.readOnlyAdminSetup);
  // A card from the till's saved copy of the list: no status, readiness or
  // switch is claimed from it (see asSavedCopyCard).
  const statusUnknown = integration.status === 'unknown' && !callerIdCard;
  const isMessaging = integration.id === 'customer_messaging';
  const assignmentLabel = isMessaging && !statusUnknown
    ? integration.status === 'connected'
      ? t('customerMessaging.assignedHere', 'Assigned to this till')
      : t('customerMessaging.notAssignedHere', 'Not assigned to this till')
    : null;
  const paymentSetup = integration.paymentSetup;
  const paymentSetupLabel = paymentSetup && !statusUnknown
    ? t(`integrations.paymentSetup.state.${paymentSetup.state}`, PAYMENT_SETUP_COPY[paymentSetup.state].label)
    : null;
  const isToggleDisabled =
    isLocked ||
    integration.readOnlyAdminSetup === true ||
    integration.status === 'pending' ||
    integration.status === 'error' ||
    statusUnknown ||
    Boolean(toggleDisabledMessage);
  const isEnabled = integration.status === 'connected';
  // "Set up" only when this terminal is known to have no line; "Manage" once a
  // line exists; a neutral "Open" while the state is still unknown.
  const callerIdAdminState = callerIdCard
    ? callerIdCard.state === 'unknown' ? callerIdCard.lastKnown : callerIdCard.state
    : null;
  const adminActionLabel = callerIdCard
    ? callerIdAdminState === 'not_assigned'
      ? t('integrations.callerId.setupInAdmin', 'Set up Caller ID in Admin Dashboard')
      : callerIdAdminState === null || callerIdAdminState === 'checking'
      ? t('integrations.callerId.openInAdmin', 'Open Caller ID in Admin Dashboard')
      : t('integrations.callerId.manageInAdmin', 'Manage Caller ID in Admin Dashboard')
    : t('integrations.efood.openAdmin', 'Open Admin Dashboard');
  // Admin-managed cards have no switch, so a generic On/Off label would
  // contradict the badge ("Ανενεργό" next to a working Caller ID). They show
  // the resolved state instead.
  const sideStatusLabel = isLocked
    ? t('integrations.partnerRequired', 'Partner Required')
    : callerIdCard
    ? callerIdShortLabel(t, callerIdCard.state)
    : statusUnknown
    ? t('integrations.status.unknownShort', 'Unknown')
    : integration.status === 'error'
    ? t('common.error', 'Error')
    : isAdminDashboardSetup
    ? assignmentLabel || paymentSetupLabel || (integration.status === 'connected'
      ? t('integrations.status.connected', 'Connected')
      : integration.status === 'pending'
      ? t('integrations.status.pending', 'Pending')
      : t('integrations.status.disconnected', 'Not Connected'))
    : integration.status === 'pending'
    ? t('common.pending', 'Pending')
    : isEnabled
    ? t('common.on', 'On')
    : t('common.off', 'Off');

  return (
    <motion.div
      variants={pageMotionItem}
      data-page-part="panel"
      className={`relative p-4 rounded-2xl border transition-all duration-200 ${
        isDark
          ? 'bg-zinc-950 border-zinc-800 active:border-zinc-600'
          : 'bg-white border-gray-200 active:border-gray-300'
      }`}
    >
      <div className="flex items-start gap-4">
        {/* Icon */}
        <IntegrationLogo integration={integration} isDark={isDark} />

        {/* Info */}
        <div className="flex-1 min-w-0">
          <h3 className={`font-semibold text-sm ${isDark ? 'text-white' : 'text-gray-900'}`}>
            {isMessaging ? t('customerMessaging.title', 'Customer messages')
              : integration.id === 'ai_receptionist' ? t('aiReceptionist.title') : integration.name}
          </h3>
          {integration.id !== 'ai_receptionist' && <p className={`text-xs mt-1 ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
            {t(paymentSetup ? `integrations.paymentSetup.${integration.id}Description` : `integrations.plugins.${integration.id}.description`, integration.description)}
          </p>}

          {/* Status Badge */}
          <div className="flex items-center gap-2 mt-3">
            <div
              className="flex items-center gap-1.5 text-xs font-medium"
              style={{
                color: statusColor === 'var(--pos-s-warn)' ? 'var(--pos-s-warn-ink)' : statusColor,
              }}
            >
              <StatusIcon size={12} style={{ color: statusColor }} className={callerIdCard?.state === 'checking' ? 'animate-spin' : undefined} />
              <span data-testid={callerIdCard ? 'caller-id-card-state' : undefined}>
                {isLocked && t('integrations.status.partnerRequired', 'Partner credentials required')}
                {!isLocked && paymentSetupLabel}
                {!isLocked && assignmentLabel}
                {!isLocked && callerIdCard && callerIdStateLabel(t, callerIdCard.state)}
                {!isLocked && !callerIdCard && !paymentSetup && !isMessaging && integration.status === 'connected' && t('integrations.status.connected', 'Connected')}
                {!isLocked && !callerIdCard && !paymentSetup && !isMessaging && integration.status === 'pending' && t('integrations.status.pending', 'Pending')}
                {!isLocked && !callerIdCard && !paymentSetup && !isMessaging && integration.status === 'error' && t('common.error', 'Error')}
                {!isLocked && !callerIdCard && !paymentSetup && !isMessaging && integration.status === 'disconnected' && t('integrations.status.disconnected', 'Not Connected')}
                {!isLocked && statusUnknown && t('integrations.status.unknown', 'Status unknown')}
              </span>
            </div>
            {integration.lastSyncedAt && integration.status === 'connected' && (
              <span className={`text-xs ${isDark ? 'text-gray-500' : 'text-gray-400'}`}>
                {t('integrations.lastSync', 'Synced')}: {formatTime(integration.lastSyncedAt)}
              </span>
            )}
          </div>

          {callerIdCard && <CallerIdCardDetails view={callerIdCard} isDark={isDark} />}
          {paymentSetup && paymentSetupLabel && (
            <p className={`mt-2 text-xs font-medium ${isDark ? 'text-amber-300' : 'text-amber-700'}`}>
              {t(`integrations.paymentSetup.detail.${paymentSetup.state}`, PAYMENT_SETUP_COPY[paymentSetup.state].detail)}
            </p>
          )}

          {integration.id === 'fiscalization_gr' && integration.environment && (
            <p className={`text-xs mt-2 ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
              {t('integrations.mydata.environment', 'Environment')}: {integration.environment === 'test'
                ? t('modals.connectionSettings.test', 'Test')
                : t('settings.managedByAdmin.syncHealth.live', 'Live')}
            </p>
          )}
          {/* myDATA fiscal reporting status line: fiscal failures are silent by design, so the
              owner needs one plain-language sentence saying whether receipts are actually being
              reported to AADE. The plugin card status alone is not enough — real transmission
              also requires provider_status.is_enabled from /pos/mydata/config — so the green
              sentence only renders when BOTH are true. While the flag is still unknown (null,
              e.g. offline or fetch failed) on a connected card, no line renders at all rather
              than claiming either way. */}
          {!statusUnknown && integration.id === 'mydata' && (
            integration.status !== 'connected' || myDataReportingEnabled !== null
          ) && (
            <p
              className={`text-xs mt-2 font-medium ${
                integration.status === 'connected' && myDataReportingEnabled === true
                  ? isDark ? 'text-emerald-400' : 'text-emerald-600'
                  : isDark ? 'text-amber-300' : 'text-amber-600'
              }`}
            >
              {integration.status === 'connected' && myDataReportingEnabled === true
                ? t('integrations.mydata.statusLine.reporting', 'Receipts are sent to the tax office (AADE) automatically.')
                : t('integrations.mydata.statusLine.notReporting', 'Not set up yet — receipts are NOT being sent to AADE. Finish setup in your Admin Dashboard.')}
            </p>
          )}
          {integration.id === 'efood' && integration.status === 'pending' && (
            <p className={`mt-2 text-xs font-medium ${isDark ? 'text-amber-300' : 'text-amber-700'}`}>
              {t(
                'integrations.efood.pendingProvider',
                'The connection has started and is waiting for activation by efood.'
              )}
            </p>
          )}
          {/* Round 3 item DR7 (01/10/2026): Wolt is OAuth-connected in the
              Admin Dashboard with the merchant's Wolt account, and never
              "becomes active with the first order received". Its card says
              so whatever its status, in Android's words
              (`integrations.wolt.adminManagedSetup`). */}
          {integration.id === 'stripe' && (
            <p className={`mt-2 text-xs ${isDark ? 'text-amber-300' : 'text-amber-700'}`}>{t('integrations.stripeConnectionOnly')}</p>
          )}
          {integration.id === 'wolt' && (
            <p className={`mt-2 text-xs font-medium ${isDark ? 'text-gray-300' : 'text-gray-600'}`}>
              {t(
                'integrations.wolt.adminManagedSetup',
                "Wolt is connected in the Admin Dashboard with your Wolt account; there's no API key to enter on the POS. This screen only shows its status."
              )}
            </p>
          )}
          {isAdminDashboardSetup && !paymentSetup && integration.id !== 'efood' && integration.id !== 'caller_id' && integration.id !== 'wolt' && integration.status === 'pending' && (
            <p className={`mt-2 text-xs font-medium ${isDark ? 'text-amber-300' : 'text-amber-700'}`}>
              {integration.id === 'box'
                ? t('integrations.adminSetup.pendingFirstOrder', 'Set up in the Admin Dashboard. The connection becomes active with the first order received.')
                : t('integrations.adminConnectionPreparation', 'Complete provider setup in the Admin Dashboard. This screen shows the connection status for this branch.')}
            </p>
          )}
          {integration.lastError && (
            <div className="mt-2 text-sm">
              <p>{connectionProblem(integration.lastError)}</p>
              {activeSupport && <details>
                <summary className="min-h-11 cursor-pointer py-3 active:opacity-70">
                  {t('settings.peripherals.callerId.supportDetails', 'Support details')}
                </summary>
                <p className="break-words">{integration.lastError}</p>
              </details>}
            </div>
          )}
          {integration.id === 'efood' && (
            <div data-page-part="inset" className={`mt-3 grid grid-cols-2 gap-1 rounded-xl p-2 text-[11px] ${
              isDark ? 'bg-white/5 text-gray-300' : 'bg-gray-50 text-gray-600'
            }`}>
              <span>{t('integrations.efood.sandbox')}</span><strong>{environmentLabel(integration.sandboxStatus)}</strong>
              <span>{t('integrations.efood.production')}</span><strong>{environmentLabel(integration.productionStatus)}</strong>
              <span>{t('integrations.efood.targetTerminal', 'Target terminal')}</span>
              <strong>
                {(integration.diagnostics as { target_terminal_configured?: boolean } | undefined)?.target_terminal_configured
                  ? t('common.yes', 'Yes')
                  : t('common.no', 'No')}
              </strong>
            </div>
          )}
        </div>

        {/* Actions */}
        <div className="flex flex-col items-end gap-2">
          {isAdminDashboardSetup && !isLocked ? (
            <button
              type="button"
              onClick={() => onConfigure(integration)}
              data-depth="off" data-page-part="control"
              className={`inline-flex items-center justify-center gap-1 rounded-xl px-3 py-2 text-xs font-semibold transition-transform duration-150 active:scale-95 ${
                isDark
                  ? 'bg-white/10 text-white active:bg-white/15'
                  : 'bg-gray-100 text-gray-800 active:bg-gray-200'
              }`}
              aria-label={adminActionLabel}
            >
              <ExternalLink size={15} />
              <span>{adminActionLabel}</span>
            </button>
          ) : (integration.status === 'connected' || integration.status === 'pending') && !isLocked ? (
            <button
              onClick={() => onConfigure(integration)}
              className={`p-2 rounded-2xl inline-flex items-center justify-center transition-transform duration-150 active:scale-95 ${
                isDark
                  ? 'active:bg-white/10 text-gray-400 active:text-white'
                  : 'active:bg-gray-100 text-gray-600 active:text-gray-700'
              }`}
              aria-label={t('integrations.configure', 'Configure')}
            >
              {isAdminDashboardSetup ? (
                <>
                  <ExternalLink size={16} />
                  <span className="ml-1 hidden text-xs sm:inline">
                    {t('integrations.efood.openAdmin', 'Open Admin Dashboard')}
                  </span>
                </>
              ) : (
                <Settings size={18} />
              )}
            </button>
          ) : null}
          {!isAdminDashboardSetup && (
            <button
              type="button"
              role="switch"
              aria-checked={isEnabled}
              aria-label={isToggleDisabled && toggleDisabledMessage ? toggleDisabledMessage : t('integrations.togglePlugin', 'Toggle plugin')}
              onClick={() => !isToggleDisabled && onToggle(integration.id)}
              disabled={isToggleDisabled}
              className={`relative inline-flex h-6 w-14 shrink-0 items-center rounded-full border transition-all duration-200 ${
                isEnabled
                  ? 'bg-[#67d75f] border-[#67d75f]'
                  : 'bg-[#d7d7d9] border-[#d7d7d9]'
              } ${isToggleDisabled ? 'opacity-45 cursor-not-allowed' : 'cursor-pointer'}`}
            >
              <span
                className={`inline-block h-5 w-5 transform rounded-full bg-white shadow-[0_2px_6px_rgba(0,0,0,0.35)] transition-all duration-200 ${
                  isEnabled
                    ? 'translate-x-8'
                    : 'translate-x-0.5'
                }`}
              />
            </button>
          )}
          <span
            className={`text-[10px] font-medium ${isEnabled ? 'text-emerald-400' : isDark ? 'text-zinc-400' : 'text-gray-600'}`}
            data-testid={isAdminDashboardSetup ? 'admin-managed-side-status' : undefined}
          >
            {sideStatusLabel}
          </span>
        </div>
      </div>
    </motion.div>
  );
});

IntegrationCard.displayName = 'IntegrationCard';

// ============================================================
// CATEGORY SECTION COMPONENT
// ============================================================

interface CategorySectionProps {
  category: IntegrationCategory;
  integrations: IntegrationWithStatus[];
  isDark: boolean;
  toggleDisabledMessage?: string | null;
  myDataReportingEnabled: boolean | null;
  onToggle: (id: string) => void;
  onConfigure: (integration: IntegrationWithStatus) => void;
}

const CategorySection = memo<CategorySectionProps>(({
  category,
  integrations,
  isDark,
  toggleDisabledMessage,
  myDataReportingEnabled,
  onToggle,
  onConfigure,
}) => {
  const { t } = useTranslation();
  
  const [isExpanded, setIsExpanded] = useState(true);
  const config = CATEGORY_CONFIG[category];
  const Icon = config.icon;

  const connectedCount = integrations.filter(i => i.status === 'connected').length;

  return (
    <motion.section variants={pageMotionItem} className="mb-6">
      <button
        onClick={() => setIsExpanded(!isExpanded)}
        className={`w-full flex items-center justify-between p-3 rounded-2xl mb-3 transition-transform active:scale-[0.99] ${
          isDark ? 'active:bg-zinc-900/80' : 'active:bg-gray-50'
        }`}
      >
        <div className="flex items-center gap-3">
          <div
            className={`w-8 h-8 rounded-2xl flex items-center justify-center ${
              isDark ? 'bg-zinc-900 border border-zinc-800' : 'bg-gray-100'
            }`}
          >
            <Icon size={16} className={isDark ? 'text-zinc-300' : 'text-gray-600'} />
          </div>
          <div className="text-left">
            <h2 className={`font-semibold ${isDark ? 'text-white' : 'text-gray-900'}`}>
              {t(`integrations.category.${category}`, config.label)}
            </h2>
            <p className={`text-xs ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
              {connectedCount}/{integrations.length} {t('integrations.connected', 'connected')}
            </p>
          </div>
        </div>
        {isExpanded ? (
          <ChevronUp size={20} className={isDark ? 'text-zinc-400' : 'text-gray-600'} />
        ) : (
          <ChevronDown size={20} className={isDark ? 'text-zinc-400' : 'text-gray-600'} />
        )}
      </button>

      {isExpanded && (
        <motion.div variants={pageMotionContainer} className="grid gap-3 sm:grid-cols-1 lg:grid-cols-2">
          {integrations.map(integration => (
            <IntegrationCard
              key={integration.id}
              integration={integration}
              isDark={isDark}
              toggleDisabledMessage={toggleDisabledMessage}
              myDataReportingEnabled={myDataReportingEnabled}
              onToggle={onToggle}
              onConfigure={onConfigure}
            />
          ))}
        </motion.div>
      )}
    </motion.section>
  );
});

CategorySection.displayName = 'CategorySection';

// ============================================================
// STATS CARD COMPONENT
// ============================================================

interface StatsCardProps {
  label: string;
  value: number;
  icon: typeof Plug;
  color: string;
  isDark: boolean;
}

const StatsCard = memo<StatsCardProps>(({ label, value, icon: Icon, color, isDark }) => (
  <motion.div
    variants={pageMotionItem}
    data-page-part="panel"
    className={`p-4 rounded-2xl border ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}
  >
    <div className="flex items-center gap-3">
      <div className={`w-10 h-10 rounded-2xl flex items-center justify-center ${isDark ? 'bg-zinc-800' : 'bg-gray-100'}`}>
        <Icon size={20} style={{ color }} />
      </div>
      <div>
        <p className={`text-2xl font-bold ${isDark ? 'text-white' : 'text-gray-900'}`}>
          {value}
        </p>
        <p className={`text-xs ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
          {label}
        </p>
      </div>
    </div>
  </motion.div>
));

StatsCard.displayName = 'StatsCard';

// ============================================================
// MAIN PAGE COMPONENT
// ============================================================

export const IntegrationsPage: React.FC = () => {
  const { t } = useTranslation();
  
  const { resolvedTheme } = useTheme();
  const isDark = resolvedTheme === 'dark';
  const { isLoading: modulesLoading, refetch: refetchModules } = useAcquiredModules();
  const { getSetting } = useTerminalSettings();
  // State
  const [integrations, setIntegrations] = useState<IntegrationWithStatus[]>([]);
  const [loading, setLoading] = useState(true);
  const [hasLoadedIntegrations, setHasLoadedIntegrations] = useState(false);
  const hasLoadedIntegrationsRef = useRef(false);
  const [error, setError] = useState<string | null>(null);
  // Set while the list shown is the copy this till saved (the office was not
  // reached); `cachedAt` is when it was saved, null when unknown.
  const [savedCopy, setSavedCopy] = useState<{ cachedAt: string | null } | null>(null);
  const [isRefreshing, setIsRefreshing] = useState(false);
  const [isOnline, setIsOnline] = useState(navigator.onLine);
  const [myDataConfig, setMyDataConfig] = useState<Record<string, any> | null>(null);
  const [myDataConfigError, setMyDataConfigError] = useState<string | null>(null);
  // provider_status.is_enabled from /pos/mydata/config: whether receipts are actually
  // transmitted to AADE. null = unknown (not fetched yet, offline, or fetch failed).
  const [myDataReportingEnabled, setMyDataReportingEnabled] = useState<boolean | null>(null);
  const [myDataModalOpen, setMyDataModalOpen] = useState(false);
  const [myDataSaving, setMyDataSaving] = useState(false);
  const [myDataConnectionType, setMyDataConnectionType] = useState<'usb_serial' | 'bluetooth' | 'network'>('network');
  const [myDataCapSettings, setMyDataCapSettings] = useState({ ...DEFAULT_MYDATA_CAP_SETTINGS });
  const [myDataLocalSettingsReady, setMyDataLocalSettingsReady] = useState(false);
  const [myDataCapStatus, setMyDataCapStatus] = useState<{ scope: string; status: MyDataCapSetupStatus | null } | null>(null);
  const myDataCapStatusRef = useRef(myDataCapStatus);
  const myDataEditedFields = useRef(new Set<string>());
  const myDataSavedLocalSettings = useRef<unknown>({});
  const myDataLocalSettingsError = useRef('');
  myDataLocalSettingsError.current = t('integrations.mydata.localSettingsUnavailable', 'Could not load local cashier settings. Close setup and try again.');
  const [myDataSerialPort, setMyDataSerialPort] = useState('');
  const [myDataBaudRate, setMyDataBaudRate] = useState('9600');
  const [myDataBluetoothAddress, setMyDataBluetoothAddress] = useState('');
  const [myDataNetworkHost, setMyDataNetworkHost] = useState('');
  const [myDataNetworkPort, setMyDataNetworkPort] = useState('');
  const [myDataDeviceBrand, setMyDataDeviceBrand] = useState('');
  const [myDataDeviceModel, setMyDataDeviceModel] = useState('');
  const [myDataProtocolProfile, setMyDataProtocolProfile] = useState('');
  const [myDataDepartmentMap, setMyDataDepartmentMap] = useState<Record<string, string>>({
    A: '',
    B: '',
    C: '',
    D: '',
  });
  const [pluginModalOpen, setPluginModalOpen] = useState(false);
  const [activePlugin, setActivePlugin] = useState<IntegrationWithStatus | null>(null);
  const [pluginSaving, setPluginSaving] = useState(false);
  const [pluginForm, setPluginForm] = useState<PluginFormState>({
    api_key: '',
    api_secret: '',
    merchant_id: '',
    store_id: '',
    store_url: '',
    chain_id: '',
    webhook_secret: '',
    commission_pct: '20',
    auto_accept_orders: false,
    auto_accept_prep_minutes: 20,
    sync_menu: true,
    sync_availability: true,
    sync_products: true,
    sync_orders: true,
    sync_inventory: true,
    target_terminal_id: null,
  });
  const [availableTerminals, setAvailableTerminals] = useState<TerminalOption[]>([]);
  const [terminalsLoading, setTerminalsLoading] = useState(false);
  const [terminalsError, setTerminalsError] = useState<string | null>(null);
  const isMyDataMissing = myDataConfigError === 'MyData not configured';
  const isMyDataFiscalDeviceMode = myDataConfig?.mode === 'fiscal_device';
  const canSaveMyData =
    isMyDataFiscalDeviceMode &&
    !myDataSaving &&
    (!myDataConfigError || isMyDataMissing);
  const toggleAction = getOfflineActionState('integrations', 'toggle', isOnline);
  const saveAction = getOfflineActionState('integrations', 'save', isOnline);
  const saveMyDataAction = getOfflineActionState('integrations', 'mydata.save', isOnline);

  // Monitor online status
  useEffect(() => {
    const handleOnline = () => setIsOnline(true);
    const handleOffline = () => { setIsOnline(false); setMyDataReportingEnabled(null); };

    window.addEventListener('online', handleOnline);
    window.addEventListener('offline', handleOffline);

    return () => {
      window.removeEventListener('online', handleOnline);
      window.removeEventListener('offline', handleOffline);
    };
  }, []);

  useEffect(() => {
    if (myDataModalOpen) return;
    const connection = (myDataConfig?.device_connection || {}) as Record<string, any>;
    setMyDataConnectionType(myDataConnectionTypeFromSaved(connection));
    if (connection.type === 'bluetooth') {
      setMyDataConnectionType('bluetooth');
      setMyDataBluetoothAddress(connection.address || '');
    } else if (connection.type === 'network') {
      setMyDataConnectionType('network');
      setMyDataNetworkHost(connection.host || '');
      setMyDataNetworkPort(connection.port ? String(connection.port) : '');
    } else if (connection.type === 'usb_serial') {
      setMyDataConnectionType('usb_serial');
      setMyDataSerialPort(connection.serial_port || connection.port || '');
      setMyDataBaudRate(String(connection.baud_rate || '9600'));
    }
    setMyDataDeviceBrand(connection.brand || '');
    setMyDataDeviceModel(connection.model || '');
    setMyDataProtocolProfile(normalizeMyDataProtocol(connection.protocol || ''));
    const departmentMap =
      connection.department_map && typeof connection.department_map === 'object'
        ? connection.department_map
        : {};
    setMyDataDepartmentMap({
      A: departmentMap.A ? String(departmentMap.A) : '',
      B: departmentMap.B ? String(departmentMap.B) : '',
      C: departmentMap.C ? String(departmentMap.C) : '',
      D: departmentMap.D ? String(departmentMap.D) : '',
    });
  }, [myDataConfig, myDataModalOpen]);

  useEffect(() => {
    setMyDataLocalSettingsReady(false);
    if (!myDataModalOpen) return;
    myDataEditedFields.current.clear();
    let cancelled = false;
    (async () => {
      const result: any = await getBridge().ecr.getDevices();
      const devices = Array.isArray(result) ? result : Array.isArray(result?.devices) ? result.devices : null;
      if (!devices) throw new Error('Could not read local fiscal device settings');
      const existing = devices.find((device: any) => device?.id === MYDATA_FISCAL_DEVICE_ID);
      if (cancelled) return;
      myDataSavedLocalSettings.current = normalizeMyDataProtocol(existing?.protocol || '') === 'cap_driver' ? existing?.settings || {} : {};
      setMyDataCapSettings(readMyDataCapSettings(normalizeMyDataProtocol(existing?.protocol || '') === 'cap_driver' ? existing?.settings : {}));
      setMyDataLocalSettingsReady(true);
    })().catch(() => {
      if (!cancelled) toast.error(myDataLocalSettingsError.current);
    });
    return () => { cancelled = true; };
  }, [myDataModalOpen]);

  // A branch switched to provider/direct mode must not retain an enabled
  // locally-managed cashier from its former fiscal-device setup. Otherwise
  // checkout would still enter the hardware approval gate even though the
  // active reporting mode no longer uses that device.
  useEffect(() => {
    if (!myDataConfig?.mode || myDataConfig.mode === 'fiscal_device') return;

    void (async () => {
      const bridge = getBridge();
      const result: any = await bridge.ecr.getDevices();
      const devices = Array.isArray(result)
        ? result
        : Array.isArray(result?.devices)
          ? result.devices
          : [];
      if (!devices.some((device: any) => device?.id === MYDATA_FISCAL_DEVICE_ID)) {
        return;
      }
      await bridge.ecr.updateDevice(MYDATA_FISCAL_DEVICE_ID, {
        enabled: false,
        isDefault: false,
      });
      await bridge.ecr.disconnectDevice(MYDATA_FISCAL_DEVICE_ID);
    })().catch((error) => {
      console.warn('Failed to disable inactive MyData fiscal device', error);
    });
  }, [myDataConfig?.mode]);

  // Quietly refresh the card-level reporting flag (provider_status.is_enabled).
  // Never throws and never surfaces an error: on failure the flag goes to null
  // (unknown) and the connected card simply renders no reporting claim.
  const refreshMyDataReportingFlag = useCallback(async (isCurrent: () => boolean) => {
    const result = await fetchMyDataConfigQuietly();
    if (!isCurrent()) return;
    setMyDataReportingEnabled(deriveMyDataReportingEnabled(result));
    if (result.ok && result.config) {
      setMyDataConfig(result.config);
      setMyDataConfigError(null);
    } else if (result.status === 404) {
      setMyDataConfig({});
      setMyDataConfigError('MyData not configured');
    } else {
      setMyDataConfigError(result.error || 'Failed to fetch MyData config');
    }
  }, []);

  // Identity the open plugin form belongs to; null once it closes or is reset.
  const pluginScopeRef = useRef<string | null>(null);
  // Closes both configuration modals and drops the values typed into the plugin form.
  const closeConfigForms = useCallback(() => {
    setMyDataModalOpen(false);
    pluginScopeRef.current = null;
    setPluginModalOpen(false);
    setActivePlugin(null);
    setPluginForm(createEmptyPluginForm());
  }, []);

  // Fetch integration statuses
  const loadIntegrations = useCallback(async (isCurrent: () => boolean) => {
    if (!isCurrent()) return false;
    const shouldShowLoading = !hasLoadedIntegrationsRef.current;

    try {
      if (shouldShowLoading) {
        setLoading(true);
      }
      setError(null);

      // isCurrent() pins the scope (which includes this branch) across the request.
      const terminalBranchId = readTerminalBranchId(getSetting('terminal', 'branch_id'));
      const readScope = pluginReadScope();
      const [integrationsResult] = await Promise.all([
        posApiGet<{ branch_id?: string | null; integrations?: RemoteIntegrationPayload[] }>('/pos/integrations'),
        refreshMyDataReportingFlag(isCurrent),
      ]);
      if (!isCurrent()) return false;
      if (!integrationsResult.success) {
        if (integrationsResult.status === 401 || integrationsResult.status === 403) rememberStorePlugins(null, readScope);
        throw new Error(integrationsResult.error || 'Failed to fetch integrations');
      }
      const verifiedIntegrations = verifyBranchScopedIntegrations(integrationsResult.data, terminalBranchId);
      if (!terminalBranchId || !verifiedIntegrations) {
        if (!integrationsResult.stale) rememberStorePlugins(null, readScope);
        // Fail closed: a list not proven to be this branch's licences shows
        // nothing, and no configuration form opened from the previous list
        // stays open or keeps its values.
        setIntegrations([]);
        setSavedCopy(null);
        closeConfigForms();
        throw new Error('Failed to fetch integrations');
      }

      if (!integrationsResult.stale) rememberStorePlugins(integrationsResult.data?.integrations, readScope);

      const messagingAssigned = !integrationsResult.stale
        && assignedCustomerMessaging(verifiedIntegrations, getCachedTerminalCredentials());
      const seenIds = new Set<string>();
      const integrationsWithStatus = verifiedIntegrations
        // Only an explicit licence counts; configured/active status never does.
        .filter((integration) => integration?.is_purchased === true)
        .map((integration) => mapPurchasedIntegration(integration, terminalBranchId, messagingAssigned))
        .filter((integration): integration is IntegrationWithStatus => {
          if (!integration || seenIds.has(integration.id)) return false;
          seenIds.add(integration.id);
          return true;
        });

      // The office was not reached (offline, timeout, 5xx) and the bridge
      // answered with the copy this till saved. It is shown as that copy,
      // never as current — desktop 1.4.123 showed a lapsed Wolt licence as
      // "Connected" — and a refresh that only got the copy is not "refreshed".
      if (integrationsResult.stale === true) {
        setIntegrations(integrationsWithStatus.map(asSavedCopyCard));
        setSavedCopy({ cachedAt: integrationsResult.cachedAt ?? null });
        return false;
      }
      setSavedCopy(null);
      setIntegrations(integrationsWithStatus);
      return true;
    } catch (err) {
      if (!isCurrent()) return false;
      console.error('Failed to fetch integrations:', err);
      setError(err instanceof Error ? err.message : 'Failed to fetch integrations');
      setMyDataReportingEnabled(null);
      return false;
    } finally {
      if (isCurrent()) {
        hasLoadedIntegrationsRef.current = true;
        setHasLoadedIntegrations(true);
        setLoading(false);
      }
    }
  }, [closeConfigForms, getSetting, refreshMyDataReportingFlag]);

  const integrationScope = JSON.stringify([
    getSetting('terminal', 'organization_id'), getSetting('terminal', 'branch_id'),
    getSetting('terminal', 'terminal_id'), getSetting('terminal', 'admin_dashboard_url'),
  ]);
  // Latest terminal identity, read by handlers right before they act.
  const integrationScopeRef = useRef({ scope: integrationScope, branchId: readTerminalBranchId(getSetting('terminal', 'branch_id')) });
  integrationScopeRef.current = { scope: integrationScope, branchId: readTerminalBranchId(getSetting('terminal', 'branch_id')) };
  // Bumped by every identity reset, so a request started under one identity
  // stays stale even if the terminal later returns to that identity.
  const scopeEpochRef = useRef(0);
  // Pins a request to the identity it starts under. The returned check is false
  // once that identity changed, so a late result touches nothing of the new one.
  const captureIntegrationScope = useCallback(() => {
    const { scope } = integrationScopeRef.current;
    const epoch = scopeEpochRef.current;
    return () => integrationScopeRef.current.scope === scope && scopeEpochRef.current === epoch;
  }, []);
  const myDataSetupScope = JSON.stringify([integrationScope, myDataConfig?.mode, myDataConfig?.device_connection]);
  const myDataSetupScopeRef = useRef(myDataSetupScope);
  myDataSetupScopeRef.current = myDataSetupScope;
  const myDataSaveScopeRef = useRef({ scope: myDataSetupScope });
  if (myDataSaveScopeRef.current.scope !== myDataSetupScope) {
    myDataSaveScopeRef.current = { scope: myDataSetupScope };
  }
  useEffect(() => () => { myDataSaveScopeRef.current = { scope: '' }; }, []);
  const receiveCapStatus = useCallback((status: MyDataCapSetupStatus | null) => {
    if (myDataSetupScopeRef.current !== myDataSetupScope) return;
    const entry = { scope: myDataSetupScope, status };
    myDataCapStatusRef.current = entry;
    setMyDataCapStatus(entry);
  }, [myDataSetupScope]);
  const myDataCapTargetReady = myDataCapStatus?.scope === myDataSetupScope && myDataCapTargetMatches(myDataCapStatus.status, {
    type: myDataConnectionType, host: myDataNetworkHost, serialPort: myDataSerialPort, baudRate: myDataBaudRate,
  });
  const previousMyDataSetupScope = useRef(myDataSetupScope);
  useEffect(() => {
    if (myDataModalOpen && previousMyDataSetupScope.current !== myDataSetupScope) setMyDataModalOpen(false);
    previousMyDataSetupScope.current = myDataSetupScope;
  }, [myDataSetupScope, myDataModalOpen]);
  const applyDetectedCapSetup = useCallback((detected: MyDataCapSetupStatus) => {
    if (myDataSetupScopeRef.current !== myDataSetupScope) return;
    const prefill = getMyDataCapPrefill(detected, myDataConfig?.device_connection, myDataSavedLocalSettings.current, myDataEditedFields.current);
    setMyDataCapSettings(previous => ({ ...previous, ...prefill.settings }));
    if (prefill.target) {
      setMyDataConnectionType(prefill.target.type);
      if (prefill.target.host) setMyDataNetworkHost(prefill.target.host);
      if (prefill.target.serial_port) setMyDataSerialPort(prefill.target.serial_port);
      if (prefill.target.baud_rate) setMyDataBaudRate(String(prefill.target.baud_rate));
    }
  }, [myDataSetupScope, myDataConfig?.device_connection]);
  const fetchIntegrations = useIntegrationRefresh(integrationScope, loadIntegrations, () => {
    setMyDataModalOpen(false);
    setMyDataSaving(false);
    scopeEpochRef.current += 1;
    setPluginSaving(false);
    setAvailableTerminals([]);
    setTerminalsError(null);
    setTerminalsLoading(false);
    setMyDataLocalSettingsReady(false);
    // A plugin form opened for the previous terminal identity never survives it.
    closeConfigForms();
    setIntegrations([]);
    setSavedCopy(null);
    setMyDataReportingEnabled(null);
    setMyDataConfig(null);
    hasLoadedIntegrationsRef.current = false;
    setHasLoadedIntegrations(false);
    setLoading(true);
  });

  // Caller ID card: terminal-local overlay (see resolveCallerIdCardState).
  const callerIdIntegration = integrations.find((item) => item.id === 'caller_id');
  const callerIdHints = callerIdIntegration?.callerIdHints;
  const callerIdObservations = useCallerIdTerminalObservations({
    watchListener: Boolean(callerIdIntegration),
    loadAssignment: Boolean(callerIdIntegration) && callerIdHints?.orgEnabled !== false,
    scopeKey: integrationScope,
  });
  const [callerIdLastKnown, setCallerIdLastKnown] = useState<{ scope: string; state: CallerIdConclusiveState } | null>(null);
  const callerIdCardInput = useMemo<CallerIdCardInput | null>(() => (
    callerIdIntegration
      ? {
          hints: callerIdHints ?? { orgEnabled: null, configuredLineCount: null, thisTerminalIsSource: null },
          config: callerIdObservations.config,
          listener: callerIdObservations.listener,
        }
      : null
  ), [callerIdIntegration, callerIdHints, callerIdObservations.config, callerIdObservations.listener]);
  const callerIdResolvedState = callerIdCardInput ? resolveCallerIdCardState(callerIdCardInput) : null;
  useEffect(() => {
    if (!callerIdResolvedState || !isConclusiveCallerIdState(callerIdResolvedState)) return;
    setCallerIdLastKnown((previous) => (
      previous?.scope === integrationScope && previous.state === callerIdResolvedState
        ? previous
        : { scope: integrationScope, state: callerIdResolvedState }
    ));
  }, [callerIdResolvedState, integrationScope]);
  const callerIdCardView = useMemo(() => (
    callerIdCardInput
      ? buildCallerIdCardView(
          callerIdCardInput,
          callerIdLastKnown?.scope === integrationScope ? callerIdLastKnown.state : null,
        )
      : null
  ), [callerIdCardInput, callerIdLastKnown, integrationScope]);
  // What the page renders and counts: the caller_id entry carries the local
  // state, so "N/M connected" and the stats reflect this terminal.
  const displayedIntegrations = useMemo(() => (
    callerIdCardView
      ? integrations.map((item) => (
          item.id === 'caller_id'
            ? { ...item, status: CALLER_ID_CARD_STATUS[callerIdCardView.state], callerIdCard: callerIdCardView }
            : item
        ))
      : integrations
  ), [integrations, callerIdCardView]);

  const myDataCardStatus = integrations.find((item) => item.id === 'mydata')?.status;
  // Opening the modal shares the same refresh request as lifecycle and polling.
  useEffect(() => {
    if (!myDataModalOpen) return;
    if (!myDataCardStatus || myDataCardStatus === 'disconnected') {
      setMyDataConfig({});
      setMyDataConfigError('MyData not configured');
      return;
    }
    void fetchIntegrations();
  }, [myDataModalOpen, fetchIntegrations, myDataCardStatus]);

  // Handle refresh
  const refreshCallerIdObservations = callerIdObservations.refresh;
  const handleRefresh = useCallback(async () => {
    setIsRefreshing(true);
    // The manual refresh is the explicit re-check of this terminal's Caller ID
    // assignment; its outcome shows on the card, not in the plugins toast.
    void refreshCallerIdObservations();
    try {
      await refetchModules();
      if (!(await fetchIntegrations())) throw new Error('Integration refresh failed');
      toast.success(t('integrations.refreshSuccess', 'Plugins refreshed'));
    } catch (err) {
      toast.error(t('integrations.refreshError', 'Failed to refresh plugins'));
    } finally {
      setIsRefreshing(false);
    }
  }, [refetchModules, fetchIntegrations, refreshCallerIdObservations, t]);

  const loadTerminals = useCallback(async () => {
    const isRequestCurrent = captureIntegrationScope();
    try {
      setTerminalsLoading(true);
      setTerminalsError(null);
      const branchId = getSetting('terminal', 'branch_id') as string | undefined;
      const endpoint = branchId ? `/pos/terminals?branchId=${branchId}` : '/pos/terminals';
      const result = await posApiGet<{ terminals?: any[] }>(endpoint);
      if (!isRequestCurrent()) return;
      if (!result.success) {
        throw new Error(result.error || 'Failed to load terminals');
      }
      const terminals = (result.data?.terminals || []).map((terminal: any) => ({
        id: terminal.id || terminal.terminal_id,
        name: terminal.name || terminal.terminal_id,
        location: terminal.location || null,
      }));
      setAvailableTerminals(terminals);
    } catch (err: any) {
      if (!isRequestCurrent()) return;
      setTerminalsError(err?.message || 'Failed to load terminals');
      setAvailableTerminals([]);
    } finally {
      if (isRequestCurrent()) setTerminalsLoading(false);
    }
  }, [captureIntegrationScope, getSetting]);

  useEffect(() => {
    if (pluginModalOpen) {
      loadTerminals();
    }
  }, [pluginModalOpen, loadTerminals]);

  const openPluginInAdminDashboard = useCallback(async (pluginId: string, pluginBranchId?: string) => {
    const branchId = readTerminalBranchId(getSetting('terminal', 'branch_id'));
    // Only the branch whose licence list produced the card may be opened.
    if (!branchId || pluginBranchId !== branchId) return;
    const url = buildAdminDashboardPluginUrl(
      pluginId,
      branchId,
      getSetting('terminal', 'organization_id') as string | undefined,
    );
    if (!url) {
      toast.error(t('integrations.efood.adminUrlMissing', 'Admin Dashboard URL is not configured on this terminal.'));
      return;
    }
    if (await openExternalUrl(url)) return;
    try {
      await navigator.clipboard.writeText(url);
      toast.success(t('integrations.efood.adminLinkCopied', 'Admin Dashboard link copied.'));
    } catch {
      toast.error(t('integrations.efood.adminOpenFailed', 'Could not open the Admin Dashboard.'));
    }
  }, [getSetting, t]);

  // Handle toggle
  const handleToggle = useCallback(async (id: string) => {
    if (toggleAction.disabled) {
      toast.error(toggleAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }

    const integration = integrations.find(i => i.id === id);
    if (!integration) return;
    if (!integration.branchId || integration.branchId !== integrationScopeRef.current.branchId) return;

    if (usesAdminDashboardSetup(integration.id, integration.readOnlyAdminSetup)) {
      await openPluginInAdminDashboard(integration.id, integration.branchId);
      return;
    }

    if (integration.requiresPartnerCredentials) {
    toast(t('integrations.partnerRequiredInfo', 'This plugin requires partner credentials. Contact support to enable it.'), {
      icon: <Lock className="w-4 h-4 text-amber-500" />,
    });
      return;
    }

    if (integration.id === 'mydata') {
      if (integration.status === 'connected') {
        // A result that arrives after the identity changed belongs to the old one.
        const isRequestCurrent = captureIntegrationScope();
        try {
          const result = await posApiPost('/pos/mydata/config', { status: 'inactive' });
          if (!isRequestCurrent()) return;
          if (!result.success) {
            throw new Error(result.error || 'Failed to disable MyData');
          }
          setIntegrations(prev =>
            prev.map(i => i.id === id ? { ...i, status: 'disconnected', lastSyncedAt: undefined } : i)
          );
          toast.success(t('integrations.disconnectSuccess', '{{name}} disconnected', { name: integration.name }));
        } catch (err: any) {
          if (!isRequestCurrent()) return;
          toast.error(t('integrations.disconnectError', 'Failed to disconnect {{name}}', { name: integration.name }));
        }
      } else {
        setMyDataModalOpen(true);
      }
      return;
    }

    if (integration.status === 'connected') {
      // A result that arrives after the identity changed belongs to the old one.
      const isRequestCurrent = captureIntegrationScope();
      try {
        const result = await posApiPost('/pos/integrations', {
          plugin_id: integration.id,
          status: 'inactive',
        });
        if (!isRequestCurrent()) return;
        if (!result.success) {
          throw new Error(result.error || 'Failed to disable integration');
        }
        setIntegrations(prev =>
          prev.map(i => i.id === id ? { ...i, status: 'disconnected', lastSyncedAt: undefined } : i)
        );
        toast.success(t('integrations.disconnectSuccess', '{{name}} disconnected', { name: integration.name }));
      } catch (err: any) {
        if (!isRequestCurrent()) return;
        toast.error(t('integrations.disconnectError', 'Failed to disconnect {{name}}', { name: integration.name }));
      }
    } else {
      const defaults: PluginFormState = {
        api_key: '',
        api_secret: '',
        merchant_id: '',
        store_id: '',
        store_url: '',
        chain_id: '',
        webhook_secret: '',
        commission_pct: '20',
        auto_accept_orders: integration.settings?.auto_accept_orders ?? false,
        auto_accept_prep_minutes: integration.settings?.auto_accept_prep_minutes ?? 20,
        sync_menu: true,
        sync_availability: true,
        sync_products: true,
        sync_orders: true,
        sync_inventory: true,
        target_terminal_id: integration.settings?.target_terminal_id ?? null,
      };
      pluginScopeRef.current = integrationScopeRef.current.scope;
      setActivePlugin(integration);
      setPluginForm(defaults);
      setPluginModalOpen(true);
    }
  }, [captureIntegrationScope, integrations, openPluginInAdminDashboard, t, toggleAction.disabled, toggleAction.message]);

  // Handle configure
  const handleConfigure = useCallback((integration: IntegrationWithStatus) => {
    if (!integration.branchId || integration.branchId !== integrationScopeRef.current.branchId) return;
    if (usesAdminDashboardSetup(integration.id, integration.readOnlyAdminSetup)) {
      void openPluginInAdminDashboard(integration.id, integration.branchId);
      return;
    }
    if (integration.requiresPartnerCredentials) {
      toast(t('integrations.partnerRequiredInfo', 'This plugin requires partner credentials. Contact support to enable it.'), {
        icon: <Lock className="w-4 h-4 text-amber-500" />,
      });
      return;
    }
    if (integration.id === 'mydata') {
      setMyDataModalOpen(true);
      return;
    }
    const defaults: PluginFormState = {
      api_key: '',
      api_secret: '',
      merchant_id: '',
      store_id: '',
      store_url: '',
      chain_id: '',
      webhook_secret: '',
      commission_pct: '20',
      auto_accept_orders: integration.settings?.auto_accept_orders ?? false,
      auto_accept_prep_minutes: integration.settings?.auto_accept_prep_minutes ?? 20,
      sync_menu: true,
      sync_availability: true,
      sync_products: true,
      sync_orders: true,
      sync_inventory: true,
      target_terminal_id: integration.settings?.target_terminal_id ?? null,
    };
    pluginScopeRef.current = integrationScopeRef.current.scope;
    setActivePlugin(integration);
    setPluginForm(defaults);
    setPluginModalOpen(true);
  }, [openPluginInAdminDashboard, t]);

  const handleSaveMyDataConfig = useCallback(async () => {
    if (!myDataLocalSettingsReady || myDataSaving) return;
    if (myDataProtocolProfile === 'cap_driver' && (myDataCapStatusRef.current?.scope !== myDataSetupScope || !myDataCapTargetMatches(myDataCapStatusRef.current.status, {
      type: myDataConnectionType, host: myDataNetworkHost, serialPort: myDataSerialPort, baudRate: myDataBaudRate,
    }))) {
      toast.error(t('integrations.mydata.capTargetMismatch', 'The CAP service target is unavailable or differs from this form. Open connection setup, configure this IP or COM port in the vendor service, then refresh support status.'));
      return;
    }
    if (!isMyDataFiscalDeviceMode) {
      toast.error(
        t(
          'integrations.mydata.deviceSettingsHelp',
          'Device connection settings are required only when using a fiscal device.'
        )
      );
      return;
    }
    if (saveMyDataAction.disabled) {
      toast.error(saveMyDataAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }

    if (myDataConnectionType === 'usb_serial' && !myDataSerialPort.trim()) {
      toast.error(t('integrations.mydata.serialPortRequired', 'Serial port is required for USB connection'));
      return;
    }

    if (myDataConnectionType === 'bluetooth') {
      toast.error(t('integrations.mydata.bluetoothUnavailable', 'Direct Bluetooth is not available on this POS. Use LAN or serial supported by your vendor.'));
      return;
    }
    if (
      myDataConnectionType === 'network' &&
      (!myDataNetworkHost.trim() ||
        ((myDataProtocolProfile !== 'cap_driver' || myDataCapSettings.probeDeviceTcp || myDataNetworkPort.trim()) &&
          (!Number.isInteger(Number(myDataNetworkPort)) || Number(myDataNetworkPort) < 1 || Number(myDataNetworkPort) > 65535)))
    ) {
      toast.error(t('integrations.mydata.networkTargetRequired', 'A valid device IP/host and ERP port are required'));
      return;
    }
    if (
      !myDataDeviceBrand.trim() ||
      !myDataDeviceModel.trim() ||
      !isMyDataFiscalProtocol(myDataProtocolProfile)
    ) {
      toast.error(t('integrations.mydata.driverIdentityRequired', 'Brand, exact model, and protocol profile are required'));
      return;
    }
    if (myDataProtocolProfile === 'cap_driver' && !validateMyDataCapSettings(myDataCapSettings)) {
      toast.error(t('integrations.mydata.capSettingsInvalid', 'Check CAP folders, service, encoding, timeout (5000–300000 ms), payment codes (1–20) and EFT index (1–99).'));
      return;
    }
    if (
      myDataProtocolProfile === 'cap_driver' &&
      MYDATA_FISCAL_TAX_RATES.some(({ code }) => {
        const department = Number(myDataDepartmentMap[code]);
        return !Number.isInteger(department) || department < 1 || department > 99;
      })
    ) {
      toast.error(
        t(
          'integrations.mydata.capDepartmentRequired',
          'Enter the cashier department (1–99) for every VAT rate'
        )
      );
      return;
    }

    setMyDataSaving(true);
    const originalSaveScope = myDataSaveScopeRef.current;
    const isRequestCurrent = captureIntegrationScope();
    const isSaveCurrent = () => myDataSaveScopeRef.current === originalSaveScope && isRequestCurrent();
    try {
      const deviceConnection: Record<string, any> =
        myDataConnectionType === 'network'
            ? {
                type: 'network',
                host: myDataNetworkHost.trim(),
                ...(myDataNetworkPort.trim() ? { port: Number(myDataNetworkPort) } : {}),
              }
            : {
                type: 'usb_serial',
                serial_port: myDataSerialPort.trim(),
                baud_rate: Number(myDataBaudRate) || 9600,
              };
      deviceConnection.brand = myDataDeviceBrand.trim();
      deviceConnection.model = myDataDeviceModel.trim();
      deviceConnection.protocol = myDataProtocolProfile.trim();
      if (myDataProtocolProfile === 'cap_driver') {
        deviceConnection.department_map = Object.fromEntries(
          MYDATA_FISCAL_TAX_RATES.map(({ code }) => [
            code,
            Number(myDataDepartmentMap[code]),
          ])
        );
      }

      const bridge = getBridge();
      if (myDataProtocolProfile === 'cap_driver') {
        const currentStatus = await bridge.ecr.capSetup('status');
        if (myDataSetupScopeRef.current !== myDataSetupScope || !myDataCapTargetMatches(currentStatus, {
          type: myDataConnectionType, host: myDataNetworkHost, serialPort: myDataSerialPort, baudRate: myDataBaudRate,
        })) throw new Error(t('integrations.mydata.capTargetMismatch', 'The CAP service target is unavailable or differs from this form. Open connection setup, configure this IP or COM port in the vendor service, then refresh support status.'));
      }
      const managedDeviceId = MYDATA_FISCAL_DEVICE_ID;
      const devicesResult: any = await bridge.ecr.getDevices();
      const devices = Array.isArray(devicesResult) ? devicesResult : Array.isArray(devicesResult?.devices) ? devicesResult.devices : null;
      if (!devices) throw new Error('Could not read local fiscal device settings');
      const existing = devices.find((device: any) => device?.id === managedDeviceId);
      const nativeConnectionType =
        myDataConnectionType === 'usb_serial' ? 'serial_usb' : myDataConnectionType;
      const connectionDetails =
        myDataConnectionType === 'network'
            ? { ip: myDataNetworkHost.trim(), ...(myDataNetworkPort.trim() ? { port: Number(myDataNetworkPort) } : {}) }
            : {
                port: myDataSerialPort.trim(),
                baudRate: Number(myDataBaudRate) || 9600,
              };
      const nativeDevice = {
        id: managedDeviceId,
        name: `${myDataDeviceBrand.trim()} ${myDataDeviceModel.trim()}`,
        deviceType: 'cash_register',
        brand: myDataDeviceBrand.trim(),
        protocol: myDataProtocolProfile.trim(),
        connectionType: nativeConnectionType,
        connectionDetails,
        printMode: 'register_prints',
        taxRates: MYDATA_FISCAL_TAX_RATES.map((rate) => ({
          ...rate,
          department:
            myDataProtocolProfile === 'cap_driver'
              ? Number(myDataDepartmentMap[rate.code])
              : null,
        })),
        isDefault: true,
        enabled: true,
        settings: buildMyDataDeviceSettings(myDataProtocolProfile, myDataDeviceModel.trim(), existing, myDataCapSettings),
      };

      const terminalId =
        getCachedTerminalCredentials().terminalId ||
        String(getSetting('terminal', 'terminal_id') || '').trim();
      if (!isSaveCurrent()) return;
      const { saved: result, activated } = await verifyAndSaveMyDataDevice(
        bridge.ecr, nativeDevice, existing ?? false, terminalId, deviceConnection,
        payload => {
          if (!isSaveCurrent()) throw new Error('Fiscal setup identity changed');
          return posApiPost<{ config?: Record<string, any> }>('/pos/mydata/config', payload);
        }
      );
      if (!isSaveCurrent()) return;

      if (!result.success) {
        throw new Error(result.error || 'Failed to save MyData configuration');
      }

      setMyDataConfig(result.data?.config || null);
      setMyDataConfigError(null);
      setIntegrations(prev =>
        prev.map(i => i.id === 'mydata'
          ? { ...i, status: 'connected', lastSyncedAt: new Date().toISOString() }
          : i
        )
      );
      if (activated) {
        toast.success(t('integrations.mydata.configSaved', 'MyData configuration saved'));
      } else {
        // Founder rule 08/10/2026: the verified cash register stays disabled
        // until the server confirms MyData is in fiscal-device mode and finished.
        toast(
          t('integrations.mydata.deviceAwaitingSetup', {
            defaultValue:
              "The fiscal device was verified, but it stays inactive until the store's MyData setup is confirmed as finished. Then enable it under Cash Register / Fiscal Printer.",
          }),
          { icon: <AlertCircle className="w-4 h-4 text-amber-500" />, duration: 8000 },
        );
      }
      setMyDataModalOpen(false);
      // Re-derive the card-level reporting flag from the server after the save:
      // saving device wiring does not by itself enable fiscal transmission.
      void fetchIntegrations();
    } catch (err: any) {
      if (!isSaveCurrent()) return;
      toast.error(t('integrations.saveError', 'Failed to save configuration'));
    } finally {
      if (isSaveCurrent()) setMyDataSaving(false);
    }
  }, [
    captureIntegrationScope,
    myDataBaudRate,
    myDataBluetoothAddress,
    myDataConnectionType,
    myDataDeviceBrand,
    myDataDeviceModel,
    myDataNetworkHost,
    myDataNetworkPort,
    myDataProtocolProfile,
    myDataDepartmentMap,
    myDataSerialPort,
    myDataCapSettings,
    myDataLocalSettingsReady,
    myDataSaving,
    myDataSetupScope,
    isMyDataFiscalDeviceMode,
    getSetting,
    fetchIntegrations,
    saveMyDataAction.disabled,
    saveMyDataAction.message,
    t,
  ]);

  // Full myDATA setup (credentials, VAT info, activation) lives in the web Admin
  // Dashboard under Plugins -> MyData. Recomputed each time the modal opens so a
  // re-pair (which rewrites localStorage) is picked up without a page reload.
  const adminDashboardPluginsUrl = useMemo(() => {
    if (!myDataModalOpen) return '';
    let stored = '';
    try {
      stored = localStorage.getItem('admin_dashboard_url') || '';
    } catch {
      return '';
    }
    const base = normalizeAdminDashboardUrl(stored).replace(/\/+$/, '');
    return base ? `${base}/plugins` : '';
  }, [myDataModalOpen]);

  const handleOpenAdminDashboard = useCallback(async () => {
    if (!adminDashboardPluginsUrl) return;
    const opened = await openExternalUrl(adminDashboardPluginsUrl);
    if (opened) return;
    // Opener unavailable (or host not allowlisted): fall back to copying the link.
    try {
      await navigator.clipboard.writeText(adminDashboardPluginsUrl);
      toast.success(t('integrations.mydata.dashboardBanner.linkCopied', 'Link copied — paste it into a browser to open your Admin Dashboard.'));
    } catch {
      toast.error(t('integrations.mydata.dashboardBanner.openFailed', 'Could not open the browser. Dashboard address: {{url}}', { url: adminDashboardPluginsUrl }));
    }
  }, [adminDashboardPluginsUrl, t]);

  const handleSavePluginConfig = useCallback(async () => {
    if (saveAction.disabled) {
      toast.error(saveAction.message || t('common.requiresOnline', 'This action requires an online connection.'));
      return;
    }

    if (!activePlugin) return;
    // Re-check the terminal identity right before sending: a form opened for
    // branch A must never submit A's credentials once the terminal became B.
    const formScope = pluginScopeRef.current;
    // The epoch check also rejects a form reopened after switching away and back.
    const isRequestCurrent = captureIntegrationScope();
    const isFormScopeCurrent = () =>
      pluginScopeRef.current === formScope && integrationScopeRef.current.scope === formScope && isRequestCurrent();
    if (
      !formScope ||
      !isFormScopeCurrent() ||
      !activePlugin.branchId ||
      activePlugin.branchId !== integrationScopeRef.current.branchId
    ) {
      pluginScopeRef.current = null;
      setPluginModalOpen(false);
      setActivePlugin(null);
      setPluginForm(createEmptyPluginForm());
      return;
    }
    const config = PLUGIN_FORM_CONFIG[activePlugin.id] || { requiredFields: [] };
    const missing = config.requiredFields.filter((field) => {
      const value = pluginForm[field as keyof PluginFormState] as string;
      return !value || value.trim().length === 0;
    });

    if (missing.length > 0) {
      toast.error(t('integrations.missingFields', { fields: missing.map(field => t(`integrations.fields.${({ api_key: 'apiKey', api_secret: 'apiSecret', merchant_id: 'merchantId', store_id: 'storeId', store_url: 'storeUrl', chain_id: 'chainId', webhook_secret: 'webhookSecret' } as const)[field]}`)).join(', ') }));
      return;
    }

    const commission = /^(?:\d+(?:[.,]\d*)?|[.,]\d+)$/.test(pluginForm.commission_pct.trim()) ? Number(pluginForm.commission_pct.trim().replace(',', '.')) : null
    if (config.supportsCommission && (commission === null || !Number.isFinite(commission) || commission < 0 || commission > 100)) {
      toast.error(t('integrations.invalidCommission'))
      return
    }
    setPluginSaving(true);
    try {
      const credentials: Record<string, unknown> = {};
      if (pluginForm.api_key.trim()) credentials.api_key = pluginForm.api_key.trim();
      if (pluginForm.api_secret.trim()) credentials.api_secret = pluginForm.api_secret.trim();
      if (pluginForm.merchant_id.trim()) credentials.merchant_id = pluginForm.merchant_id.trim();
      if (pluginForm.store_id.trim()) credentials.store_id = pluginForm.store_id.trim();
      if (pluginForm.store_url.trim()) credentials.store_url = pluginForm.store_url.trim();
      if (pluginForm.chain_id.trim()) credentials.chain_id = pluginForm.chain_id.trim();
      if (pluginForm.webhook_secret.trim()) credentials.webhook_secret = pluginForm.webhook_secret.trim();

      if (config.supportsCommission) {
        credentials.commission_pct = commission;
      }
      if (config.supportsMenuSync) {
        credentials.sync_menu = pluginForm.sync_menu;
      }
      if (config.supportsAvailabilitySync) {
        credentials.sync_availability = pluginForm.sync_availability;
      }
      if (config.supportsProductSync) {
        credentials.sync_products = pluginForm.sync_products;
      }
      if (config.supportsOrderSync) {
        credentials.sync_orders = pluginForm.sync_orders;
      }
      if (config.supportsInventorySync) {
        credentials.sync_inventory = pluginForm.sync_inventory;
      }

      const payload: Record<string, unknown> = {
        plugin_id: activePlugin.id,
        status: 'connected',
        auto_accept_orders: pluginForm.auto_accept_orders,
        auto_accept_prep_minutes: pluginForm.auto_accept_prep_minutes,
        target_terminal_id: pluginForm.target_terminal_id || null,
      };
      if (Object.keys(credentials).length > 0) {
        payload.credentials = credentials;
      }

      const result = await posApiPost('/pos/integrations', payload);
      // The identity changed while saving: this result belongs to the old scope.
      if (!isFormScopeCurrent()) return;
      if (!result.success) {
        throw new Error(result.error || 'Failed to save plugin configuration');
      }

      setIntegrations(prev =>
        prev.map(i => i.id === activePlugin.id
          ? {
              ...i,
              status: 'connected',
              lastSyncedAt: new Date().toISOString(),
              settings: {
                auto_accept_orders: pluginForm.auto_accept_orders,
                auto_accept_prep_minutes: pluginForm.auto_accept_prep_minutes,
                target_terminal_id: pluginForm.target_terminal_id || null,
              },
            }
          : i
        )
      );
      toast.success(t('integrations.saveSuccess', '{{name}} configured', { name: activePlugin.name }));
      pluginScopeRef.current = null;
      setPluginModalOpen(false);
      setActivePlugin(null);
    } catch (err: any) {
      if (!isFormScopeCurrent()) return;
      toast.error(t('integrations.saveError', 'Failed to save configuration'));
    } finally {
      // After an identity reset the busy flag belongs to the new identity.
      if (isRequestCurrent()) setPluginSaving(false);
    }
  }, [activePlugin, captureIntegrationScope, pluginForm, saveAction.disabled, saveAction.message, t]);

  // Group integrations by category
  const groupedIntegrations = useMemo(() => {
    const groups: Record<IntegrationCategory, IntegrationWithStatus[]> = {
      delivery: [],
      hotel: [],
      government: [],
      payment: [],
      analytics: [],
      ecommerce: [],
      communications: [],
      other: [],
    };

    displayedIntegrations.forEach(integration => {
      if (groups[integration.category]) {
        groups[integration.category].push(integration);
      }
    });

    // Filter out empty categories
    return Object.entries(groups).filter(([_, items]) => items.length > 0) as [IntegrationCategory, IntegrationWithStatus[]][];
  }, [displayedIntegrations]);

  // Calculate stats
  const stats = useMemo(() => calculateStats(displayedIntegrations), [displayedIntegrations]);
  const savedCopyTime = savedCopy ? formatCallerIdLastCall(savedCopy.cachedAt) : null;
  const isInitialPageLoading = !hasLoadedIntegrations && (loading || modulesLoading);

  // Loading state
  if (isInitialPageLoading) {
    return (
      <div data-page-part="canvas" className={`min-h-screen flex items-center justify-center ${isDark ? 'bg-black' : 'bg-[#fdfcf5]'}`}>
        <div className="text-center">
          <Loader2 className={`w-8 h-8 animate-spin mx-auto mb-3 ${isDark ? 'text-emerald-400' : 'text-emerald-600'}`} />
          <p className={`text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
            {t('integrations.loading', 'Loading plugins...')}
          </p>
        </div>
      </div>
    );
  }

  return (
    <motion.div
      initial="hidden"
      animate="show"
      variants={pageMotionContainer}
      data-page-part="canvas"
      className={`min-h-screen ${isDark ? 'bg-black' : 'bg-[#fdfcf5]'}`}
    >
      {/* Content */}
      <motion.div variants={pageMotionContainer} className="max-w-6xl mx-auto p-4">
        {/* Header + Stats Card */}
        <motion.div
          variants={pageMotionItem}
          data-page-part="toolbar"
          className={`rounded-2xl border mb-5 px-4 py-4 ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}
        >
          <div className="flex flex-wrap items-center justify-between gap-3 mb-4">
            <div className="min-w-0">
              <h1 className={`truncate text-3xl font-bold tracking-tight ${isDark ? 'text-white' : 'text-gray-900'}`}>
                {t('integrations.title', 'Plugins')}
              </h1>
              <p className={`mt-1 truncate text-sm ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                {t('integrations.subtitle', 'Connect third-party plugins')}
              </p>
            </div>

            <div className="flex flex-wrap items-center justify-end gap-3">
              {/* Online Status */}
              <div className={`flex items-center gap-2 ${
                isOnline
                  ? isDark ? 'text-green-400' : 'text-green-700'
                  : isDark ? 'text-red-400' : 'text-red-700'
              }`}>
                {isOnline ? <Wifi size={16} /> : <WifiOff size={16} />}
                <span className="text-xs font-medium">
                  {isOnline ? t('common.online', 'Online') : t('common.offline', 'Offline')}
                </span>
              </div>

              {/* Refresh Button */}
              <button
                type="button"
                onClick={handleRefresh}
                disabled={isRefreshing || !isOnline}
                aria-label={t('common.refresh', 'Refresh')}
                data-depth="off" data-page-part="control"
                className={`h-12 w-12 rounded-xl inline-flex items-center justify-center transition-all border border-(--pos-s-border) bg-(--pos-s-surface-2) text-(--pos-s-fg) active:bg-(--pos-s-border) ${isRefreshing || !isOnline ? 'opacity-60 cursor-not-allowed' : 'active:scale-95'}`}
              >
                <RefreshCw
                  size={20}
                  className={isRefreshing ? 'animate-spin' : ''}
                />
              </button>
            </div>
          </div>

          {/* Stats */}
          <motion.div variants={pageMotionContainer} className="grid grid-cols-2 md:grid-cols-4 gap-3">
            <StatsCard
              label={t('integrations.stats.total', 'Total')}
              value={stats.total}
              icon={Plug}
              color="#facc15"
              isDark={isDark}
            />
            <StatsCard
              label={t('integrations.stats.connected', 'Connected')}
              value={stats.connected}
              icon={CheckCircle}
              color="#22c55e"
              isDark={isDark}
            />
            <StatsCard
              label={t('integrations.stats.disconnected', 'Disconnected')}
              value={stats.disconnected}
              icon={XCircle}
              color="#ef4444"
              isDark={isDark}
            />
            <StatsCard
              label={t('integrations.stats.pending', 'Pending')}
              value={stats.pending}
              icon={AlertCircle}
              color="#facc15"
              isDark={isDark}
            />
          </motion.div>
        </motion.div>

        {/* Error State */}
        {error && (
          <motion.div variants={pageMotionItem} className={`p-4 rounded-2xl mb-6 ${isDark ? 'bg-(--pos-s-bad-bg) border border-(--pos-s-bad)' : 'bg-(--pos-s-bad-bg) border border-(--pos-s-bad)'}`}>
            <div className="flex items-center gap-3">
              <AlertCircle className="text-(--pos-s-bad)" size={20} />
              <div>
                <p className={`font-medium ${isDark ? 'text-red-400' : 'text-red-700'}`}>
              {t('integrations.error', 'Error loading plugins')}
                </p>
                <p className={`text-sm ${isDark ? 'text-red-400' : 'text-red-600'}`}>
                  {t('integrations.problem.other', 'The connection reported a problem. Check its settings in the dashboard.')}
                </p>
              </div>
            </div>
          </motion.div>
        )}

        {/* Saved copy: the office was not reached, so no status below is current */}
        {savedCopy && (
          <motion.div
            variants={pageMotionItem}
            role="status"
            data-testid="integrations-saved-copy"
            className={`p-4 rounded-2xl mb-6 ${isDark ? 'bg-(--pos-s-warn-bg) border border-(--pos-s-warn)' : 'bg-(--pos-s-warn-bg) border border-(--pos-s-warn)'}`}
          >
            <div className="flex items-center gap-3">
              <AlertCircle className="shrink-0 text-(--pos-s-warn)" size={20} />
              <div>
                <p className={`font-medium ${isDark ? 'text-amber-300' : 'text-amber-800'}`}>
                  {t('integrations.savedCopy.title', 'Saved copy — not up to date')}
                </p>
                <p className={`text-sm ${isDark ? 'text-amber-200' : 'text-amber-700'}`}>
                  {savedCopyTime
                    ? t('integrations.savedCopy.bodyAt', 'The office could not be reached, so this is the plugin list this till saved at {{time}}. Statuses may have changed and are not shown until the list refreshes.', { time: savedCopyTime })
                    : t('integrations.savedCopy.body', 'The office could not be reached, so this is the plugin list this till saved earlier. Statuses may have changed and are not shown until the list refreshes.')}
                </p>
              </div>
            </div>
          </motion.div>
        )}

        {/* Empty State */}
        {groupedIntegrations.length === 0 && !error && (
          <motion.div variants={pageMotionItem} data-page-part="panel" className={`text-center py-12 rounded-2xl border ${isDark ? 'bg-zinc-950 border-zinc-800' : 'bg-white border-gray-200'}`}>
            <Plug size={48} className={`mx-auto mb-4 ${isDark ? 'text-zinc-600' : 'text-gray-400'}`} />
            <h3 className={`text-lg font-semibold mb-2 ${isDark ? 'text-white' : 'text-gray-900'}`}>
              {t('integrations.empty.title', 'No purchased plugins')}
            </h3>
            <p className={`text-sm ${isDark ? 'text-zinc-400' : 'text-gray-600'}`}>
              {t('integrations.empty.description', 'Purchased plugins assigned to this organization will appear here.')}
            </p>
          </motion.div>
        )}

        {/* Integration Categories */}
        <motion.div variants={pageMotionContainer}>
          {groupedIntegrations.map(([category, categoryIntegrations]) => (
            <CategorySection
              key={category}
              category={category}
              integrations={categoryIntegrations}
              isDark={isDark}
              toggleDisabledMessage={toggleAction.message}
              myDataReportingEnabled={myDataReportingEnabled}
              onToggle={handleToggle}
              onConfigure={handleConfigure}
            />
          ))}
        </motion.div>
      </motion.div>

        {/* MyData Configuration Modal */}
        <LiquidGlassModal
          isOpen={myDataModalOpen}
          onClose={() => setMyDataModalOpen(false)}
          title={t('integrations.mydata.title', 'MyData Configuration')}
          size="md"
          className="plugin-setup-modal max-w-lg!"
          closeOnBackdrop={!myDataSaving}
          closeOnEscape={!myDataSaving}
        >
        <div className="plugin-setup-modal-body space-y-4 text-zinc-900 dark:text-zinc-100">
            <div className={`rounded-2xl p-3 text-sm ${isDark ? 'bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-200' : 'bg-(--pos-s-surface-2) text-amber-700'}`}>
              <div className="font-medium">
                {t('integrations.mydata.dashboardBanner.title', 'myDATA setup happens in the Admin Dashboard')}
              </div>
              <p className={`mt-1 text-xs ${isDark ? 'text-amber-200' : 'text-amber-700'}`}>
                {t(
                  'integrations.mydata.dashboardBanner.body',
                  'Receipts are sent to the tax office (AADE) automatically once myDATA is set up. The setup itself (credentials, VAT info, activation) is done in your Admin Dashboard: open Plugins → MyData and follow the steps. This screen is only needed if you connect a fiscal printer (ΦΗΜ) to this till.'
                )}
              </p>
              {adminDashboardPluginsUrl && (
                <div className="mt-2">
                  <POSGlassButton
                    variant="warning"
                    icon={<ExternalLink size={16} />}
                    onClick={handleOpenAdminDashboard}
                  >
                    {t('integrations.mydata.dashboardBanner.openButton', 'Open Admin Dashboard')}
                  </POSGlassButton>
                </div>
              )}
            </div>
            {saveMyDataAction.disabled && (
              <div className={`rounded-2xl p-3 text-sm ${isDark ? 'bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-200' : 'bg-(--pos-s-surface-2) text-amber-700'}`}>
                {saveMyDataAction.message}
              </div>
            )}
            {myDataConfigError && (
              <div className={`rounded-2xl p-3 text-sm ${
                isMyDataMissing
                  ? (isDark ? 'bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-200' : 'bg-(--pos-s-surface-2) text-amber-700')
                  : (isDark ? 'bg-(--pos-s-surface-2) text-red-800 dark:text-red-200' : 'bg-(--pos-s-surface-2) text-red-700')
              }`}>
                {isMyDataMissing ? t('integrations.mydata.notConfigured', 'Not configured') : t('integrations.problem.other', 'The connection reported a problem. Check its settings in the dashboard.')}
                {isMyDataMissing && (
                  <div className={`mt-1 text-xs ${isDark ? 'text-amber-200' : 'text-amber-600'}`}>
                    {t('integrations.mydata.saveToCreate', 'Create the MyData configuration in Admin Dashboard first.')}
                  </div>
                )}
              </div>
            )}

          <div className={`rounded-2xl p-3 ${isDark ? 'bg-white/5' : 'bg-gray-100'}`}>
            <div className={`text-sm font-medium ${isDark ? 'text-white' : 'text-gray-900'}`}>
              {t('integrations.mydata.currentSetup', 'Current setup')}
            </div>
            <div className={`text-xs mt-1 ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
              {t('integrations.mydata.mode', 'Mode')}: {myDataConfig?.mode || t('integrations.mydata.notConfigured', 'Not configured')}
            </div>
            <div className={`text-xs mt-1 ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
              {t('integrations.mydata.status', 'Status')}: {myDataConfig?.status || t('integrations.mydata.unknown', 'Unknown')}
            </div>
            {myDataConfig?.environment && (
              <div className={`text-xs mt-1 ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                {t('integrations.mydata.environment', 'Environment')}: {myDataConfig.environment}
              </div>
            )}
          </div>

          {myDataConfig?.mode && myDataConfig.mode !== 'fiscal_device' && (
            <div className={`text-xs ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
              {t('integrations.mydata.deviceSettingsHelp', 'Device connection settings are required only when using a fiscal device.')}
            </div>
          )}

          {isMyDataFiscalDeviceMode && (
            <>
          <div className="space-y-3">
            <div className={`text-sm font-medium ${isDark ? 'text-white' : 'text-gray-900'}`}>
              {t('integrations.mydata.fiscalDeviceConnection', 'Fiscal device connection')}
            </div>

            <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
              <div className="flex flex-col gap-2">
                <label className={`text-sm font-medium ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                  {t('integrations.mydata.connectionType', 'Connection type')}
                </label>
                <select
                  value={myDataConnectionType}
                  onChange={(event) => { myDataEditedFields.current.add('target'); setMyDataConnectionType(event.target.value as 'usb_serial' | 'bluetooth' | 'network'); }}
                  className="liquid-glass-modal-input"
                  disabled={!canSaveMyData || saveMyDataAction.disabled}
                >
                  <option value="network">{t('integrations.mydata.connectionTypes.network', 'Network (LAN)')}</option>
                  <option value="usb_serial">{t('integrations.mydata.connectionTypes.usbSerial', 'USB serial')}</option>
                  <option value="bluetooth" disabled>{t('integrations.mydata.bluetoothOptionUnavailable', 'Bluetooth — unavailable')}</option>
                </select>
                <p className="mt-2 text-xs liquid-glass-modal-text-muted">
                  {t('integrations.mydata.physicalConnectionHelp', 'LAN is preferred. CAP Driver owns the physical connection: select TCP, UDP or COM in the vendor Windows service and use the matching device IP. Direct Bluetooth is unavailable.')}
                </p>
              </div>

              {myDataConnectionType === 'usb_serial' ? (
                <POSGlassInput
                  label={t('integrations.mydata.serialPort', 'Serial port')}
                  value={myDataSerialPort}
                  onChange={(event) => { myDataEditedFields.current.add('target'); setMyDataSerialPort(event.target.value); }}
                  placeholder="COM3 or /dev/ttyUSB0"
                  disabled={saveMyDataAction.disabled}
                />
              ) : myDataConnectionType === 'bluetooth' ? (
                <POSGlassInput
                  label={t('integrations.mydata.bluetoothAddress', 'Bluetooth address')}
                  value={myDataBluetoothAddress}
                  onChange={(event) => setMyDataBluetoothAddress(event.target.value)}
                  placeholder="00:11:22:33:44:55"
                  disabled={saveMyDataAction.disabled}
                />
              ) : (
                <>
                  <POSGlassInput
                    label={t('integrations.mydata.networkHost', 'Device IP address or host')}
                    value={myDataNetworkHost}
                    onChange={(event) => { myDataEditedFields.current.add('target'); setMyDataNetworkHost(event.target.value); }}
                    placeholder="192.168.1.50"
                    disabled={saveMyDataAction.disabled}
                  />
                  <POSGlassInput
                    label={t('integrations.mydata.networkPort', 'Device ERP port')}
                    value={myDataNetworkPort}
                    onChange={(event) => { myDataEditedFields.current.add('target'); setMyDataNetworkPort(event.target.value); }}
                    placeholder={t(
                      'integrations.mydata.networkPortPlaceholder',
                      'From the vendor ERP manual'
                    )}
                    disabled={saveMyDataAction.disabled}
                  />
                  <MyDataCashierDiscovery key={myDataSetupScope} scopeKey={myDataSetupScope} disabled={myDataSaving}
                    onSelect={host => {
                      if (myDataSetupScopeRef.current !== myDataSetupScope) return;
                      myDataEditedFields.current.add('target'); setMyDataNetworkHost(host);
                    }} />
                  {myDataProtocolProfile === 'cap_driver' && <p className="md:col-span-2 text-xs liquid-glass-modal-text-muted">
                    {t('integrations.mydata.capOptionalPort', 'CAP Driver LAN setup needs the device IP. Leave the ERP port blank unless you enable the optional TCP probe or your vendor explicitly provides a port.')}
                  </p>}
                </>
              )}

              {myDataConnectionType === 'usb_serial' && (
                <POSGlassInput
                  label={t('integrations.mydata.baudRate', 'Baud rate')}
                  value={myDataBaudRate}
                  onChange={(event) => { myDataEditedFields.current.add('target'); setMyDataBaudRate(event.target.value); }}
                  placeholder="9600"
                  disabled={saveMyDataAction.disabled}
                />
              )}
              <POSGlassInput
                label={t('integrations.mydata.deviceBrand', 'Device brand')}
                value={myDataDeviceBrand}
                onChange={(event) => setMyDataDeviceBrand(event.target.value)}
                placeholder="RBS, Datecs, Elcom…"
                disabled={saveMyDataAction.disabled}
              />
              <POSGlassInput
                label={t('integrations.mydata.deviceModel', 'Exact device model')}
                value={myDataDeviceModel}
                onChange={(event) => setMyDataDeviceModel(event.target.value)}
                placeholder="ELIO CR"
                disabled={saveMyDataAction.disabled}
              />
              <div className="md:col-span-2">
                <label className={`text-sm font-medium ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                  {t('integrations.mydata.protocolProfile', 'Vendor ERP protocol profile')}
                </label>
                <select
                  value={myDataProtocolProfile}
                  onChange={(event) => setMyDataProtocolProfile(event.target.value)}
                  className="liquid-glass-modal-input mt-2"
                  disabled={saveMyDataAction.disabled}
                >
                  <option value="">
                    {t('integrations.mydata.protocolChoose', 'Choose a verified protocol…')}
                  </option>
                  <option value="cap_driver">
                    {t('integrations.mydata.capDriverProtocol', 'CAP Driver (RBS/MAT)')}
                  </option>
                  <option value="generic">
                    {t('integrations.mydata.legacyDatecsProtocol', 'Legacy Datecs-style STX/ETX')}
                  </option>
                  {myDataProtocolProfile && !isMyDataFiscalProtocol(myDataProtocolProfile) && (
                    <option value={myDataProtocolProfile} disabled>
                      {myDataProtocolProfile} — {t('integrations.mydata.protocolUnavailable', 'Unavailable for fiscal cashier setup')}
                    </option>
                  )}
                </select>
                <p className={`mt-2 text-xs ${isDark ? 'text-amber-200' : 'text-amber-700'}`}>
                  {t(
                    myDataProtocolProfile === 'cap_driver'
                      ? 'integrations.mydata.capConnectionTestHelp'
                      : 'integrations.mydata.verificationRequired',
                    myDataProtocolProfile === 'cap_driver'
                      ? 'Connect & save prints a non-closing X report to prove the CAP Driver service and cashier protocol.'
                      : 'Save performs a local connect and protocol handshake. The setup is activated only after the fiscal device answers.'
                  )}
                </p>
              </div>
              {myDataProtocolProfile === 'cap_driver' && myDataLocalSettingsReady && (
                <MyDataCapSetupAssistant key={myDataSetupScope} scopeKey={myDataSetupScope}
                  onDetected={applyDetectedCapSetup} onStatus={receiveCapStatus} disabled={myDataSaving || saveMyDataAction.disabled} />
              )}
              {myDataProtocolProfile === 'cap_driver' && myDataLocalSettingsReady && !myDataCapTargetReady && <p role="status" className="md:col-span-2 text-sm text-amber-600">
                {t('integrations.mydata.capTargetMismatch', 'The CAP service target is unavailable or differs from this form. Open connection setup, configure this IP or COM port in the vendor service, then refresh support status.')}
              </p>}
              {myDataProtocolProfile === 'cap_driver' && (
                <div className="md:col-span-2 rounded-2xl border border-(--pos-s-border) bg-(--pos-s-surface-2) p-3">
                  <div className={`text-sm font-medium ${isDark ? 'text-white' : 'text-gray-900'}`}>
                    {t('integrations.mydata.capDepartmentTitle', 'Fiscal VAT departments')}
                  </div>
                  <p className={`mt-1 text-xs ${isDark ? 'text-gray-300' : 'text-gray-600'}`}>
                    {t(
                      'integrations.mydata.capDepartmentHelp',
                      'Enter the department programmed on the cashier for each VAT rate. Do not guess these numbers.'
                    )}
                  </p>
                  <div className="mt-3 grid grid-cols-2 gap-3 md:grid-cols-4">
                    {MYDATA_FISCAL_TAX_RATES.map(({ code, rate }) => (
                      <POSGlassInput
                        key={code}
                        label={`${rate}%`}
                        value={myDataDepartmentMap[code] || ''}
                        onChange={(event) =>
                          setMyDataDepartmentMap((previous) => ({
                            ...previous,
                            [code]: event.target.value,
                          }))
                        }
                        placeholder={t('integrations.mydata.capDepartmentPlaceholder', 'Department')}
                        type="number"
                        disabled={saveMyDataAction.disabled}
                      />
                    ))}
                  </div>
                </div>
              )}
              {myDataProtocolProfile === 'cap_driver' && (
                <details className="md:col-span-2 rounded-2xl border border-(--pos-s-border) p-3">
                  <summary className="cursor-pointer text-sm font-medium">
                    {t('integrations.mydata.capAdvanced', 'CAP Driver advanced settings')}
                  </summary>
                  <p className="my-3 text-xs liquid-glass-modal-text-muted">
                    {t('integrations.mydata.capServiceHelp', 'The installed vendor service must be running. Match its capture/output folders and encoding. Testing prints a non-closing X report; exact model and firmware support must be confirmed with your vendor.')}
                  </p>
                  <label className="mb-3 flex items-center gap-2 text-sm">
                    <input type="checkbox" checked={myDataCapSettings.probeDeviceTcp}
                      onChange={event => setMyDataCapSettings(previous => ({ ...previous, probeDeviceTcp: event.target.checked }))}
                      disabled={!myDataLocalSettingsReady || myDataSaving || saveMyDataAction.disabled} />
                    {t('integrations.mydata.capTcpProbe', 'Probe a known TCP ERP port before connecting (requires a port; leave off for UDP or COM)')}
                  </label>
                  <div className="grid gap-3 md:grid-cols-2">
                    {([
                      ['capturePath', 'Capture folder'], ['outputPath', 'Output folder'], ['serviceName', 'Windows service name'],
                    ] as const).map(([key, fallback]) => (
                      <POSGlassInput key={key} label={t(`integrations.mydata.capSettings.${key}`, fallback)}
                        value={myDataCapSettings[key]}
                        onChange={event => { myDataEditedFields.current.add(`cap.${key}`); setMyDataCapSettings(previous => ({ ...previous, [key]: event.target.value })); }}
                        disabled={!myDataLocalSettingsReady || myDataSaving || saveMyDataAction.disabled} />
                    ))}
                    <label className="text-sm">
                      {t('integrations.mydata.capSettings.fileEncoding', 'Command file encoding')}
                      <select className="liquid-glass-modal-input mt-2" value={myDataCapSettings.fileEncoding}
                        onChange={event => { myDataEditedFields.current.add('cap.fileEncoding'); setMyDataCapSettings(previous => ({ ...previous, fileEncoding: event.target.value as 'utf-8' | 'windows-1253' })); }}
                        disabled={!myDataLocalSettingsReady || myDataSaving || saveMyDataAction.disabled}>
                        <option value="utf-8">UTF-8</option><option value="windows-1253">Windows-1253 (Greek ANSI)</option>
                      </select>
                    </label>
                    {([
                      ['transactionTimeoutMs', 'Timeout (ms)', 5000, 300000], ['cashPaymentCode', 'Cash payment code', 1, 20],
                      ['cardPaymentCode', 'Card payment code', 1, 20], ['eftPosIndex', 'EFT POS index', 1, 99],
                    ] as const).map(([key, fallback, min, max]) => (
                      <POSGlassInput key={key} label={t(`integrations.mydata.capSettings.${key}`, fallback)}
                        type="number" min={min} max={max} value={myDataCapSettings[key]}
                        onChange={event => setMyDataCapSettings(previous => ({ ...previous, [key]: Number(event.target.value) }))}
                        disabled={!myDataLocalSettingsReady || myDataSaving || saveMyDataAction.disabled} />
                    ))}
                    <div>
                      <POSGlassInput label={t('integrations.mydata.capSettings.voucherPaymentCode', 'Voucher payment code (optional)')}
                        placeholder={t('integrations.mydata.capSettings.voucherPaymentCodeHelp', 'Leave blank until your technician assigns the voucher code.')}
                        type="number" min={2} max={20} value={myDataCapSettings.voucherPaymentCode ?? ''}
                        onChange={event => { const raw = event.target.value.trim(); setMyDataCapSettings(previous => ({ ...previous, voucherPaymentCode: raw === '' ? undefined : Number(raw) })); }}
                        disabled={!myDataLocalSettingsReady || myDataSaving || saveMyDataAction.disabled} />
                      {myDataVoucherCodeIssue(myDataCapSettings.voucherPaymentCode, myDataCapSettings.cashPaymentCode, myDataCapSettings.cardPaymentCode) && (
                        <p role="alert" className="mt-1 text-xs text-red-700 dark:text-red-400">
                          {t('integrations.mydata.capSettings.voucherPaymentCodeInvalid', 'Use 2–20 and a code different from the cash and card codes.')}
                        </p>
                      )}
                    </div>
                  </div>
                </details>
              )}
            </div>
          </div>

          <div className="flex justify-end gap-3">
            <POSGlassButton variant="secondary" onClick={() => setMyDataModalOpen(false)} disabled={myDataSaving}>
              {t('common.actions.cancel', 'Cancel')}
            </POSGlassButton>
            <POSGlassButton
              onClick={handleSaveMyDataConfig}
              loading={myDataSaving}
              disabled={!canSaveMyData || myDataSaving || !myDataLocalSettingsReady || (myDataProtocolProfile === 'cap_driver' && !myDataCapTargetReady) || myDataConnectionType === 'bluetooth' || !isMyDataFiscalProtocol(myDataProtocolProfile) || saveMyDataAction.disabled}
            >
              {t('integrations.mydata.testingLocally', 'Connect, test & save')}
            </POSGlassButton>
          </div>
            </>
          )}
        </div>
        </LiquidGlassModal>

        {/* Plugin Configuration Modal */}
        <LiquidGlassModal
          isOpen={pluginModalOpen}
          onClose={() => {
            if (!pluginSaving) {
              setPluginModalOpen(false);
              setActivePlugin(null);
            }
          }}
          title={activePlugin ? t('integrations.configuration', { name: activePlugin.name }) : t('integrations.pluginConfiguration', 'Plugin configuration')}
          size="lg"
          className="plugin-setup-modal max-w-2xl!"
          closeOnBackdrop={!pluginSaving}
          closeOnEscape={!pluginSaving}
        >
          <div className="plugin-setup-modal-body space-y-4 text-zinc-900 dark:text-zinc-100">
            {activePlugin && (
              <>
                {saveAction.disabled && (
                  <div className={`rounded-2xl p-3 text-sm ${isDark ? 'bg-(--pos-s-surface-2) text-amber-800 dark:text-amber-200' : 'bg-(--pos-s-surface-2) text-amber-700'}`}>
                    {saveAction.message}
                  </div>
                )}
                <div className={`rounded-2xl p-3 text-xs ${isDark ? 'bg-white/5 text-gray-300' : 'bg-gray-100 text-gray-600'}`}>
                  {t('integrations.credentialsHelp', 'Enter the credentials provided by the platform. Leave fields blank to keep existing values.')}
                </div>

                {(() => {
                  const config = PLUGIN_FORM_CONFIG[activePlugin.id] || { requiredFields: [] };
                  const isRequired = (field: PluginFieldKey) => config.requiredFields.includes(field);
                  const fieldLabel = (field: PluginFieldKey, key: string, fallback: string) =>
                    PLUGIN_FIELD_LABELS[activePlugin.id]?.[field] ?? t(key, fallback);
                  return (
                    <>
                      {(isRequired('store_url') || activePlugin.id === 'woocommerce' || activePlugin.id === 'shopify') && (
                        <POSGlassInput
                          label={`${t('integrations.fields.storeUrl', 'Store URL')}${isRequired('store_url') ? ' *' : ''}`}
                          value={pluginForm.store_url}
                          onChange={(event) => setPluginForm(prev => ({ ...prev, store_url: event.target.value }))}
                          placeholder={t('integrations.placeholders.storeUrl', 'https://your-store.com')}
                          disabled={saveAction.disabled}
                        />
                      )}
                      <POSGlassInput data-support-secret
                        label={`${fieldLabel('api_key', 'integrations.fields.apiKey', 'API Key')}${isRequired('api_key') ? ' *' : ''}`}
                        value={pluginForm.api_key}
                        onChange={(event) => setPluginForm(prev => ({ ...prev, api_key: event.target.value }))}
                        placeholder={t('integrations.placeholders.apiKey', 'Enter API key')}
                        type="password"
                        disabled={saveAction.disabled}
                      />
                      {(isRequired('api_secret') || activePlugin.id !== 'google_analytics') && (
                        <POSGlassInput data-support-secret
                          label={`${fieldLabel('api_secret', 'integrations.fields.apiSecret', 'API Secret')}${isRequired('api_secret') ? ' *' : ''}`}
                          value={pluginForm.api_secret}
                          onChange={(event) => setPluginForm(prev => ({ ...prev, api_secret: event.target.value }))}
                          placeholder={t('integrations.placeholders.apiSecret', 'Enter API secret')}
                          type="password"
                          disabled={saveAction.disabled}
                        />
                      )}
                      {(isRequired('merchant_id') || ['wolt', 'booking', 'expedia', 'viva'].includes(activePlugin.id)) && (
                        <POSGlassInput
                          label={`${fieldLabel('merchant_id', 'integrations.fields.merchantId', 'Merchant ID')}${isRequired('merchant_id') ? ' *' : ''}`}
                          value={pluginForm.merchant_id}
                          onChange={(event) => setPluginForm(prev => ({ ...prev, merchant_id: event.target.value }))}
                          placeholder={t('integrations.placeholders.merchantId', 'Merchant ID')}
                          disabled={saveAction.disabled}
                        />
                      )}
                      {(isRequired('store_id') || ['efood', 'box'].includes(activePlugin.id)) && (
                        <POSGlassInput
                          label={`${fieldLabel('store_id', 'integrations.fields.storeId', 'Store ID')}${isRequired('store_id') ? ' *' : ''}`}
                          value={pluginForm.store_id}
                          onChange={(event) => setPluginForm(prev => ({ ...prev, store_id: event.target.value }))}
                          placeholder={t('integrations.placeholders.storeId', 'Store ID')}
                          disabled={saveAction.disabled}
                        />
                      )}

                      {(isRequired('chain_id') || isRequired('webhook_secret')) && (
                        <>
                          {isRequired('chain_id') && (
                            <POSGlassInput
                              label={`${fieldLabel('chain_id', 'integrations.fields.chainId', 'Chain ID')}${isRequired('chain_id') ? ' *' : ''}`}
                              value={pluginForm.chain_id}
                              onChange={(event) => setPluginForm(prev => ({ ...prev, chain_id: event.target.value }))}
                              placeholder={t('integrations.placeholders.chainId', 'Chain ID')}
                              disabled={saveAction.disabled}
                            />
                          )}
                          {isRequired('webhook_secret') && (
                            <POSGlassInput data-support-secret
                              label={`${fieldLabel('webhook_secret', 'integrations.fields.webhookSecret', 'Webhook Secret')}${isRequired('webhook_secret') ? ' *' : ''}`}
                              value={pluginForm.webhook_secret}
                              onChange={(event) => setPluginForm(prev => ({ ...prev, webhook_secret: event.target.value }))}
                              placeholder={t('integrations.placeholders.webhookSecret', 'Webhook secret')}
                              type="password"
                              disabled={saveAction.disabled}
                            />
                          )}
                        </>
                      )}

                      {config.supportsCommission && (
                        <POSGlassInput
                          label={t('integrations.fields.commission', 'Commission (%)')}
                          value={pluginForm.commission_pct}
                          onChange={(event) => setPluginForm(prev => ({ ...prev, commission_pct: event.target.value }))}
                          type="text"
                          inputMode="decimal"
                          placeholder="20"
                          disabled={saveAction.disabled}
                        />
                      )}

                      {(config.supportsAutoAccept || config.supportsPrepMinutes) && (
                        <div className={`rounded-2xl p-3 ${isDark ? 'bg-white/5' : 'bg-gray-100'}`}>
                          <div className="flex items-center justify-between mb-3">
                            <div className={`text-sm font-medium ${isDark ? 'text-gray-100' : 'text-gray-900'}`}>
                              {t('integrations.autoAccept', 'Auto-accept orders')}
                            </div>
                            <input
                              type="checkbox"
                              checked={pluginForm.auto_accept_orders}
                              onChange={(event) => setPluginForm(prev => ({ ...prev, auto_accept_orders: event.target.checked }))}
                              disabled={saveAction.disabled}
                            />
                          </div>
                          {config.supportsPrepMinutes && (
                            <POSGlassInput
                              label={t('integrations.prepMinutes', 'Preparation time (minutes)')}
                              value={String(pluginForm.auto_accept_prep_minutes)}
                              onChange={(event) => setPluginForm(prev => ({ ...prev, auto_accept_prep_minutes: Number(event.target.value || 20) }))}
                              type="number"
                              placeholder="20"
                              disabled={saveAction.disabled}
                            />
                          )}
                        </div>
                      )}

                      <div className={`rounded-2xl p-3 ${isDark ? 'bg-white/5' : 'bg-gray-100'}`}>
                        <div className="space-y-1 mb-3">
                          <div className={`text-sm font-medium ${isDark ? 'text-gray-100' : 'text-gray-900'}`}>
                            {t('integrations.routingTitle', 'Order routing')}
                          </div>
                          <div className={`text-xs ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                            {t(
                              'integrations.routingHelp',
                              'Route external plugin orders to a specific terminal. Applies only to plugin orders.'
                            )}
                          </div>
                        </div>

                        <label className={`text-xs font-medium ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                          {t('integrations.routingTarget', 'Target terminal')}
                        </label>
                        <select
                          className="liquid-glass-modal-input mt-2"
                          value={pluginForm.target_terminal_id || ''}
                          disabled={saveAction.disabled}
                          onChange={(event) =>
                            setPluginForm(prev => ({
                              ...prev,
                              target_terminal_id: event.target.value ? event.target.value : null,
                            }))
                          }
                        >
                          <option value="">{t('integrations.routingAll', 'All terminals')}</option>
                          {availableTerminals.map((terminal) => (
                            <option key={terminal.id} value={terminal.id}>
                              {terminal.name || terminal.id}
                              {terminal.location ? ` • ${terminal.location}` : ''}
                            </option>
                          ))}
                        </select>
                        {terminalsLoading && (
                          <div className={`mt-2 text-xs ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                            {t('integrations.routingLoading', 'Loading terminals...')}
                          </div>
                        )}
                        {terminalsError && (
                          <div className="mt-2 text-xs text-red-500">{t('integrations.problem.other', 'The connection reported a problem. Check its settings in the dashboard.')}</div>
                        )}
                        {!terminalsLoading && !terminalsError && availableTerminals.length === 0 && (
                          <div className={`mt-2 text-xs ${isDark ? 'text-gray-400' : 'text-gray-600'}`}>
                            {t('integrations.routingEmpty', 'No terminals found for this branch.')}
                          </div>
                        )}
                      </div>

                      {(config.supportsMenuSync || config.supportsAvailabilitySync || config.supportsProductSync || config.supportsOrderSync || config.supportsInventorySync) && (
                        <div className={`rounded-2xl p-3 ${isDark ? 'bg-white/5' : 'bg-gray-100'}`}>
                          <div className={`text-sm font-medium mb-2 ${isDark ? 'text-gray-100' : 'text-gray-900'}`}>
                            {t('integrations.syncOptions', 'Sync Options')}
                          </div>
                          {config.supportsMenuSync && (
                            <label className={`flex items-center gap-2 text-xs mb-2 ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                              <input
                                type="checkbox"
                                checked={pluginForm.sync_menu}
                                onChange={(event) => setPluginForm(prev => ({ ...prev, sync_menu: event.target.checked }))}
                                disabled={saveAction.disabled}
                              />
                              {t('integrations.sync.menu', 'Sync menu')}
                            </label>
                          )}
                          {config.supportsAvailabilitySync && (
                            <label className={`flex items-center gap-2 text-xs mb-2 ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                              <input
                                type="checkbox"
                                checked={pluginForm.sync_availability}
                                onChange={(event) => setPluginForm(prev => ({ ...prev, sync_availability: event.target.checked }))}
                                disabled={saveAction.disabled}
                              />
                              {t('integrations.sync.availability', 'Sync availability')}
                            </label>
                          )}
                          {config.supportsProductSync && (
                            <label className={`flex items-center gap-2 text-xs mb-2 ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                              <input
                                type="checkbox"
                                checked={pluginForm.sync_products}
                                onChange={(event) => setPluginForm(prev => ({ ...prev, sync_products: event.target.checked }))}
                                disabled={saveAction.disabled}
                              />
                              {t('integrations.sync.products', 'Sync products')}
                            </label>
                          )}
                          {config.supportsOrderSync && (
                            <label className={`flex items-center gap-2 text-xs mb-2 ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                              <input
                                type="checkbox"
                                checked={pluginForm.sync_orders}
                                onChange={(event) => setPluginForm(prev => ({ ...prev, sync_orders: event.target.checked }))}
                                disabled={saveAction.disabled}
                              />
                              {t('integrations.sync.orders', 'Sync orders')}
                            </label>
                          )}
                          {config.supportsInventorySync && (
                            <label className={`flex items-center gap-2 text-xs ${isDark ? 'text-gray-300' : 'text-gray-700'}`}>
                              <input
                                type="checkbox"
                                checked={pluginForm.sync_inventory}
                                onChange={(event) => setPluginForm(prev => ({ ...prev, sync_inventory: event.target.checked }))}
                                disabled={saveAction.disabled}
                              />
                              {t('integrations.sync.inventory', 'Sync inventory')}
                            </label>
                          )}
                        </div>
                      )}
                    </>
                  );
                })()}

                <div className="flex justify-end gap-2 pt-2">
                  <POSGlassButton variant="secondary" onClick={() => { setPluginModalOpen(false); setActivePlugin(null); }} disabled={pluginSaving}>
                    {t('common.actions.cancel', 'Cancel')}
                  </POSGlassButton>
                  <POSGlassButton onClick={handleSavePluginConfig} loading={pluginSaving} disabled={pluginSaving || saveAction.disabled}>
                    {t('common.actions.save', 'Save')}
                  </POSGlassButton>
                </div>
              </>
            )}
          </div>
        </LiquidGlassModal>
    </motion.div>
  );
};

export default IntegrationsPage;
