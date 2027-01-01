'use client';

import React, {
  createContext,
  useContext,
  useState,
  useEffect,
  useCallback,
  useMemo,
  useRef,
  ReactNode,
} from 'react';
import type { BusinessType } from '../../shared/types/organization';
import { normalizeBusinessTypeAlias } from '../components/dashboards/dashboardOrderScope';
import type {
  ModuleId,
  EnabledModule,
  ModuleMetadata,
  POSModuleInfo,
  POSModulesEnabledResponse,
} from '../../shared/types/modules';
import { getFallbackModuleMetadata } from '../../shared/services/moduleMetadataFallback';
import {
  isCoreModule,
  getCoreModuleIds,
  getRemovedModuleIds,
  isModuleExcludedFromPos,
  shouldShowInNavigation,
} from '../../shared/constants/pos-modules';
import { resolveViewModuleId } from '../utils/module-view-access';
import { validateDependencies } from '../../../../shared/utils/moduleDependencies';
import { getBridge, offEvent, onEvent } from '../../lib';
import { getCachedTerminalCredentials } from '../services/terminal-credentials';
import { subscribeConnectivityRestored } from '../services/server-reachability';
import {
  forgetStore, learnStorePlugins, observePluginRevision, pauseSessionAssignments, rememberStoreModules,
  resumeSessionAssignments, revokeSessionAssignments,
} from '../services/store-acquisitions';

// =============================================
// TYPES
// =============================================

/**
 * Navigation-ready module entry with precomputed access flags.
 * Used by NavigationSidebar to avoid recomputing access on each render.
 */
export interface NavigationModule {
  module: ModuleMetadata;
  isEnabled: boolean;
  isLocked: boolean;
  requiredPlan?: string;
}

interface ModuleContextType {
  /** Current organization's business type */
  businessType: BusinessType | null;
  /** Current organization ID */
  organizationId: string | null;
  finishOnly: readonly string[];
  /** Modules user can access */
  enabledModules: EnabledModule[];
  /** Modules requiring upgrade */
  lockedModules: EnabledModule[];
  /** Whether a validated local snapshot or sync result is available for the current till scope. */
  modulesKnownForScope: boolean;
  /** Whether module resolution is in progress */
  isLoading: boolean;
  /** Error message if resolution failed */
  error: string | null;
  /** Force refresh module resolution */
  refreshModules: () => Promise<void>;
  /** Check if specific module is enabled */
  isModuleEnabled: (moduleId: ModuleId) => boolean;
  /** Precomputed navigation-ready modules, filtered by showInNavigation and sorted by sortOrder */
  navigationModules: NavigationModule[];
  /** Sync modules from admin dashboard API */
  syncModulesFromAdmin: (options?: SyncModulesOptions) => Promise<void>;
  /** API modules fetched from admin dashboard */
  apiModules: POSModuleInfo[];
  /** Whether sync is in progress */
  isSyncing: boolean;
}

interface ModuleProviderProps {
  children: ReactNode;
}

/**
 * Cache data structure - stores only module IDs to decouple from EnabledModule type evolution.
 * Full EnabledModule objects are reconstructed from fallback metadata on cache load.
 */
interface ModuleCacheData {
  finishOnly?: readonly string[];
  enabledModuleIds: ModuleId[];
  lockedModuleIds: ModuleId[];
  /** Required plans for locked modules, keyed by module ID */
  lockedModulePlans: Record<string, string>;
  businessType: BusinessType;
  organizationId: string;
  branchId?: string;
  scopeVersion?: number;
  terminalId?: string;
  adminDashboardUrl?: string;
  timestamp: number;
  /** Modules fetched from admin dashboard API (Requirements 5.1, 5.2) */
  apiModules?: POSModuleInfo[];
  /** API response timestamp for sync tracking */
  apiTimestamp?: string;
}

// =============================================
// CONSTANTS
// =============================================

const CACHE_KEY = 'pos-store-modules-v3';
const CACHE_SCOPE_VERSION = 3;
/** Tried again until the server answers, as on Android; the last delay repeats. */
const UNANSWERED_RETRY_DELAYS_MS = [60_000, 120_000, 240_000, 300_000];

const EMPTY_FINISH: readonly string[] = [];
const COMPLETION_VIEWS = ['tables', 'rooms', 'guest_billing', 'repairs', 'delivery'];

interface ModuleSnapshot {
  finishOnly?: readonly string[];
  enabledModules: EnabledModule[];
  lockedModules: EnabledModule[];
  apiModules: POSModuleInfo[];
  businessType: BusinessType | null;
  organizationId: string;
}

interface ScopedModuleSnapshot {
  scope: string;
  snapshot: ModuleSnapshot | null;
}

interface ModuleSyncResult {
  success: boolean;
  modules?: (POSModulesEnabledResponse & { finish_only?: string[]; next_change_in_seconds?: number | null }) | null;
  error?: string;
  errorCode?: string;
  identityMatch?: boolean;
  fromCache?: boolean;
  stale?: boolean;
}

function getModuleCacheIdentity() {
  const { organizationId, branchId, terminalId } = getCachedTerminalCredentials();
  return {
    organizationId,
    branchId,
    terminalId: (terminalId || '').trim(),
    adminDashboardUrl: typeof window !== 'undefined'
      ? (localStorage.getItem('admin_dashboard_url') || '').trim()
      : '',
  };
}

function moduleScope(identity = getModuleCacheIdentity()): string | null {
  const { organizationId, branchId, terminalId, adminDashboardUrl } = identity;
  return organizationId && branchId && terminalId && adminDashboardUrl
    ? JSON.stringify([CACHE_SCOPE_VERSION, organizationId, branchId, terminalId, adminDashboardUrl])
    : null;
}

const MODULE_IDENTITY_SETTING_KEYS = new Set([
  'admin_dashboard_url',
  'admin_url',
  'api_key',
  'business_type',
  'businessType',
  'branch_id',
  'branchId',
  'organization_id',
  'organizationId',
  'pos_api_key',
  'terminal_id',
  'terminalId',
]);

type ResolveModulesOptions = {
  showLoading?: boolean;
};

type SyncModulesOptions = {
  reportSyncing?: boolean;
  afterHeartbeat?: boolean;
};

function terminalSettingsUpdatedKeys(payload: unknown): string[] {
  if (!payload || typeof payload !== 'object') {
    return [];
  }

  const data = payload as Record<string, unknown>;
  if (typeof data.key === 'string') {
    return [data.key];
  }
  if (Array.isArray(data.updated)) {
    return data.updated.filter((key): key is string => typeof key === 'string');
  }
  return [];
}

function normalizeTerminalSettingKey(key: string): string {
  const trimmed = key.trim();
  return trimmed.startsWith('terminal.') ? trimmed.slice('terminal.'.length) : trimmed;
}

export function shouldResolveModulesForTerminalSettingsEvent(payload: unknown): boolean {
  const updatedKeys = terminalSettingsUpdatedKeys(payload);
  if (updatedKeys.length === 0) {
    return false;
  }

  return updatedKeys.some((key) => MODULE_IDENTITY_SETTING_KEYS.has(normalizeTerminalSettingKey(key)));
}

/**
 * Default core module metadata for fallback scenarios.
 * Used when API returns empty or no core modules.
 *
 * Note: Settings is NOT a module - it's handled by a dedicated gear icon button
 * in NavigationSidebar that opens ConnectionSettingsModal.
 *
 * @see Requirements 2.3, 1.4
 */
const DEFAULT_CORE_MODULE_METADATA: Record<string, ModuleMetadata> = {
  dashboard: {
    id: 'dashboard' as ModuleId,
    name: 'Dashboard',
    description: 'Main dashboard overview',
    icon: 'LayoutDashboard',
    route: '/dashboard',
    category: 'core',
    requiredFeatures: [],
    compatibleBusinessTypes: [],
    isCore: true,
    sortOrder: 0,
    showInNavigation: true,
    posEnabled: true,
  },
};

/**
 * Ensure core modules are always present in the enabled modules list.
 * If a core module is missing, it will be added with default metadata.
 * 
 * @param modules - Current enabled modules
 * @returns Enabled modules with core modules guaranteed
 * @see Requirements 2.3, 1.4
 */
function ensureCoreModulesPresent(modules: EnabledModule[]): EnabledModule[] {
  const moduleIds = new Set<string>(modules.map(m => m.module.id));
  const result = [...modules];
  
  for (const coreModuleId of getCoreModuleIds()) {
    if (!moduleIds.has(coreModuleId)) {
      // Core module is missing - add it with default or fallback metadata
      const metadata = getFallbackModuleMetadata(coreModuleId as ModuleId) || 
                       DEFAULT_CORE_MODULE_METADATA[coreModuleId];
      
      if (metadata) {
        result.push({
          module: metadata,
          isEnabled: true,
          isLocked: false,
        });
        console.log(`[ModuleContext] Added missing core module: ${coreModuleId}`);
      }
    }
  }
  
  return result;
}

const CORE_MODULES = ensureCoreModulesPresent([]);
const NO_LOCKED_MODULES: EnabledModule[] = [];
const NO_API_MODULES: POSModuleInfo[] = [];

// =============================================
// CONTEXT
// =============================================

const ModuleContext = createContext<ModuleContextType | undefined>(undefined);

/**
 * Stable-identity comparison for enabled-module lists. Returns true when
 * `prev` and `next` describe the same set of modules in the same enabled
 * state, regardless of array reference. Used to short-circuit `setState`
 * calls in `syncModulesFromAdmin` so that periodic syncs returning identical
 * data don't trigger spurious re-renders that flicker the navigation
 * sidebar.
 */
function areEnabledModuleListsEquivalent(
  prev: EnabledModule[],
  next: EnabledModule[],
): boolean {
  if (prev === next) return true;
  if (prev.length !== next.length) return false;
  // Compare via a deterministic key per item. The fields that actually drive
  // navigation rendering are the module id and its enabled flag — anything
  // else is metadata reconstructed from the same `module_id` lookup, so
  // matching on (id, enabled) is sufficient.
  const prevKeys = prev
    .map((m) => `${m.module.id}:${m.isEnabled === false ? '0' : '1'}`)
    .sort();
  const nextKeys = next
    .map((m) => `${m.module.id}:${m.isEnabled === false ? '0' : '1'}`)
    .sort();
  for (let i = 0; i < prevKeys.length; i += 1) {
    if (prevKeys[i] !== nextKeys[i]) return false;
  }
  return true;
}

/**
 * Stable-identity comparison for raw API module payloads. Skips re-render
 * when the upstream `module_id` set hasn't shifted.
 */
function areApiModuleListsEquivalent(
  prev: POSModuleInfo[],
  next: POSModuleInfo[],
): boolean {
  if (prev === next) return true;
  if (prev.length !== next.length) return false;
  const prevIds = prev.map((m) => m.module_id).sort();
  const nextIds = next.map((m) => m.module_id).sort();
  for (let i = 0; i < prevIds.length; i += 1) {
    if (prevIds[i] !== nextIds[i]) return false;
  }
  return true;
}

// =============================================
// PROVIDER COMPONENT
// =============================================

/**
 * True when every REQUIRED dependency of the module is itself enabled.
 * Mirrors Android's ModuleSyncService post-sync rule: a module whose required
 * dependency is missing (e.g. guest_billing / housekeeping without rooms) is
 * treated as disabled. Recommended and optional dependencies never block.
 */
export const hasRequiredModuleDependencies = (
  enabledModules: EnabledModule[],
  moduleId: string
): boolean => {
  const enabledIds = enabledModules.map((m) => m.module.id as string);
  return validateDependencies(moduleId, enabledIds, { includeRecommended: false }).valid;
};

// Known valid business types for runtime validation
// Must match BusinessType from shared/types/organization.ts
const VALID_BUSINESS_TYPES: BusinessType[] = [
  // Food service
  'fast_food',
  'restaurant',
  'cafe',
  'bar',
  'bar_cafe',
  'bakery',
  'catering',
  'ghost_kitchen',
  // Hospitality
  'hotel',
  'hotel_restaurant',
  // Service (appointments)
  'salon',
  'spa',
  'barbershop',
  'beauty_salon',
  'wellness',
  'fitness',
  'clinic',
  'dental',
  'medical_clinic',
  'veterinary',
  'physiotherapy',
  // Retail
  'retail',
  'shop',
  'boutique',
  'convenience',
  'grocery',
  // Business models
  'food_truck',
  'chain',
  'franchise',
];

/**
 * Validate that a value is a known business type
 */
const isValidBusinessType = (value: unknown): value is BusinessType => {
  return typeof value === 'string' && VALID_BUSINESS_TYPES.includes(value as BusinessType);
};

export const ModuleProvider: React.FC<ModuleProviderProps> = ({ children }) => {
  const bridge = getBridge();
  const [terminalBusinessType, setBusinessType] = useState<BusinessType | null>(null);
  const [terminalOrganizationId, setOrganizationId] = useState<string | null>(null);
  const [publishedModules, publishModules] = useState<ScopedModuleSnapshot | null>(null);
  const [, setScopeRevision] = useState(0);
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [isSyncing, setIsSyncing] = useState(false);
  
  // Ref to track sync in progress (doesn't cause re-renders)
  const inFlightSyncRef = useRef<{ scope: string; generation: number } | null>(null);
  const observedScopeRef = useRef<string | null | undefined>(undefined);
  const requestGenerationRef = useRef(0);
  const manualAssignmentRefresh = useRef<string | null>(null);
  const changingCredentials = useRef(false);
  const resyncPendingRef = useRef(false);
  /** The store whose module list the server itself has answered in this run; none while a read is unanswered. */
  const checkedScopeRef = useRef<string | null>(null);
  const nextChange = useRef<{ scope: string; at: number } | null>(null);
  const unansweredRef = useRef<{ count: number; timer?: ReturnType<typeof setTimeout> }>({ count: 0 });
  useEffect(() => () => clearTimeout(unansweredRef.current.timer), []);
  const renderScope = moduleScope();
  /**
   * Save modules to localStorage cache.
   * Stores only module IDs to decouple from EnabledModule type evolution.
   * Also stores apiModules if provided.
   * 
   * Requirements: 5.1, 5.2
   */
  const saveToCache = useCallback(
    (
      scope: string,
      identity: ReturnType<typeof getModuleCacheIdentity>,
      modules: EnabledModule[],
      locked: EnabledModule[],
      bType: BusinessType,
      orgId: string,
      apiMods?: POSModuleInfo[],
      finishOnly: readonly string[] = EMPTY_FINISH,
      apiTs?: string
    ) => {
      try {
        // Extract only module IDs for storage
        const enabledModuleIds = modules.map((m) => m.module.id);
        const lockedModuleIds = locked.map((m) => m.module.id);

        // Store required plans for locked modules
        const lockedModulePlans: Record<string, string> = {};
        for (const m of locked) {
          if (m.requiredPlan) {
            lockedModulePlans[m.module.id] = m.requiredPlan;
          }
        }

        const cacheData: ModuleCacheData = {
          finishOnly,
          enabledModuleIds,
          lockedModuleIds,
          lockedModulePlans,
          businessType: bType,
          organizationId: orgId,
          scopeVersion: CACHE_SCOPE_VERSION,
          branchId: identity.branchId,
          terminalId: identity.terminalId,
          adminDashboardUrl: identity.adminDashboardUrl,
          timestamp: Date.now(),
          apiModules: apiMods,
          apiTimestamp: apiTs,
        };
        localStorage.setItem(`${CACHE_KEY}:${scope}`, JSON.stringify(cacheData));
      } catch (err) {
        console.warn('[ModuleContext] Failed to save cache:', err);
      }
    },
    []
  );

  /**
   * Transform POSModuleInfo[] from API to EnabledModule[] format.
   * Trusts the canonical module registry from admin dashboard.
   *
   * Only shows modules that are:
   * 1. Core POS screens (dashboard) - always shown
   * 2. Purchased modules that are POS-enabled
   *
   * Settings is a shell feature opened through ConnectionSettingsModal, not a
   * module-backed view, so it is filtered by isModuleExcludedFromPos.
   *
   * Requirements: 1.1, 1.2, 2.1
   */
  const transformApiModules = useCallback(
    (modules: POSModuleInfo[]): EnabledModule[] => {
      return modules
        // Filter to only POS-enabled modules (Requirement 2.1)
        .filter((m) => m.pos_enabled)
        // Exclude modules that should never render in POS clients
        .filter((m) => !isModuleExcludedFromPos(m.module_id))
        // Filter to only purchased modules OR core modules (core modules always show)
        .filter((m) => m.is_purchased || m.is_core || isCoreModule(m.module_id))
        .map((apiModule): EnabledModule => {
          // Map API category to ModuleMetadata category
          const apiCategory = apiModule.category as string;
          const mappedCategory = apiCategory === 'core' ? 'core' as const : 
                                 apiCategory === 'vertical' ? 'vertical' as const : 'addon' as const;
          
          // Build module metadata from API data
          // API data takes precedence - use API icon, name, etc.
          const moduleMetadata: ModuleMetadata = {
            id: apiModule.module_id as ModuleId,
            name: apiModule.display_name,
            description: apiModule.description || '',
            icon: apiModule.icon, // Use API icon directly
            route: apiModule.route,
            category: mappedCategory,
            requiredFeatures: [],
            compatibleBusinessTypes: apiModule.compatible_business_types as BusinessType[] || [],
            isCore: apiModule.is_core,
            sortOrder: apiModule.sort_order,
            showInNavigation: apiModule.show_in_navigation ?? true,
            posEnabled: apiModule.pos_enabled ?? false,
          };

          return {
            module: moduleMetadata,
            isEnabled: true,
            isLocked: false,
            isPurchased: apiModule.is_purchased,
            isPosEnabled: apiModule.pos_enabled,
          };
        });
    },
    []
  );

  /** Read a complete local snapshot for this exact scope during render. */
  const loadFromCache = useCallback((scope: string): ModuleSnapshot | null => {
    try {
      const cached = localStorage.getItem(`${CACHE_KEY}:${scope}`);
      if (!cached) return null;

      const data: ModuleCacheData = JSON.parse(cached);
      const identity = getModuleCacheIdentity();
      if (data.scopeVersion !== CACHE_SCOPE_VERSION || data.organizationId !== identity.organizationId ||
          data.branchId !== identity.branchId || data.terminalId !== identity.terminalId ||
          data.adminDashboardUrl !== identity.adminDashboardUrl) return null;

      const businessType = normalizeBusinessTypeAlias(data.businessType);
      if (data.apiModules) {
        return {
          enabledModules: ensureCoreModulesPresent(transformApiModules(data.apiModules)),
          lockedModules: NO_LOCKED_MODULES,
          apiModules: data.apiModules,
          finishOnly: data.finishOnly,
          businessType,
          organizationId: data.organizationId,
        };
      }

      const lockedPlans = data.lockedModulePlans || {};
      const enabledModules: EnabledModule[] = [];
      for (const id of data.enabledModuleIds) {
        if (lockedPlans[id] || isModuleExcludedFromPos(id)) continue;
        const metadata = getFallbackModuleMetadata(id);
        if (metadata) {
          enabledModules.push({ module: metadata, isEnabled: true, isLocked: false });
        } else {
          console.warn('[ModuleContext] Unknown module ID in cache, dropping:', id);
        }
      }
      const lockedModules: EnabledModule[] = [];
      for (const id of data.lockedModuleIds) {
        const metadata = getFallbackModuleMetadata(id);
        if (metadata) {
          lockedModules.push({
            module: metadata,
            isEnabled: false,
            isLocked: true,
            requiredPlan: lockedPlans[id],
          });
        }
      }

      return {
        enabledModules: ensureCoreModulesPresent(enabledModules),
        lockedModules,
        apiModules: NO_API_MODULES,
        businessType,
        organizationId: data.organizationId,
      };
    } catch {
      return null;
    }
  }, [transformApiModules]);

  // Identity may first be available in the render that opens the till after PIN
  // login. Restore its snapshot here so that the first consumer sees it.
  const cachedSnapshot = useMemo(
    () => renderScope ? loadFromCache(renderScope) : null,
    [loadFromCache, renderScope],
  );
  const snapshot = publishedModules && publishedModules.scope === renderScope
    ? publishedModules.snapshot
    : cachedSnapshot;
  const finishOnly = snapshot?.finishOnly ?? EMPTY_FINISH;
  const modulesKnownForScope = snapshot !== null;
  const enabledModules = snapshot?.enabledModules ?? CORE_MODULES;
  const lockedModules = snapshot?.lockedModules ?? NO_LOCKED_MODULES;
  const apiModules = snapshot?.apiModules ?? NO_API_MODULES;
  const businessType = snapshot?.businessType ?? terminalBusinessType;
  const organizationId = snapshot?.organizationId ?? terminalOrganizationId;

  /** Sync the current scope and keep its local snapshot available during the request. */
  const syncModulesFromAdmin = useCallback(async (options: SyncModulesOptions = {}): Promise<void> => {
    const identity = getModuleCacheIdentity();
    const requestScope = moduleScope(identity);
    if (!requestScope) return;

    const requestGeneration = requestGenerationRef.current;
    const reportSyncing = options.reportSyncing !== false;
    const inFlight = inFlightSyncRef.current;
    if (inFlight) {
      if (inFlight.scope !== requestScope || inFlight.generation !== requestGeneration) {
        resyncPendingRef.current = true;
      }
      return;
    }

    inFlightSyncRef.current = { scope: requestScope, generation: requestGeneration };
    if (reportSyncing) setIsSyncing(true);
    const requestIsCurrent = () =>
      requestScope === moduleScope() && requestGeneration === requestGenerationRef.current;

    if (!options.afterHeartbeat) checkedScopeRef.current = null;
    clearTimeout(unansweredRef.current.timer);
    let tryAgain = true;
    try {
      const result = await bridge.modules.fetchFromAdmin() as ModuleSyncResult;
      const receivedAt = performance.now();
      // A till that must be connected again, or is another store's, has its own recovery.
      tryAgain = !result.errorCode && result.identityMatch !== false;
      if (!requestIsCurrent()) {
        resyncPendingRef.current = true;
        return;
      }
      if (result.identityMatch === false) {
        nextChange.current = null;
        localStorage.removeItem(`${CACHE_KEY}:${requestScope}`);
        forgetStore();
        publishModules({ scope: requestScope, snapshot: null });
        return;
      }
      if (options.afterHeartbeat && result.fromCache) return;
      if (!result.success || !result.modules) {
        console.warn('[ModuleContext] Failed to sync from admin:', result.error);
        return;
      }

      const resolvedBusinessType = normalizeBusinessTypeAlias(await bridge.terminalConfig.getBusinessType()) ||
        (requestScope === renderScope ? businessType : null);
      if (!requestIsCurrent()) {
        resyncPendingRef.current = true;
        return;
      }

      const cacheBusinessType = isValidBusinessType(resolvedBusinessType) ? resolvedBusinessType : null;
      const response = result.modules;
      const completion = [...(Array.isArray(response.finish_only)
        ? response.finish_only.filter(id => typeof id === 'string')
        : EMPTY_FINISH)];
      // A purchased child can finish its parent's work, but cannot open new work.
      for (const [parent, child] of [['rooms', 'guest_billing'], ['delivery', 'delivery_dispatch']]) {
        if (completion.includes(parent) && !completion.includes(child) &&
            response.modules.some(m => m.module_id === child && m.pos_enabled && m.is_purchased)) {
          completion.push(child);
        }
      }
      const active = response.modules.filter(m => !completion.includes(m.module_id));
      if (!result.fromCache) {
        const seconds = response.next_change_in_seconds;
        if (typeof seconds === 'number' && Number.isFinite(seconds) && seconds >= 0) {
          nextChange.current = { scope: requestScope, at: receivedAt + seconds * 1000 };
        } else if (seconds === null || (nextChange.current && receivedAt >= nextChange.current.at)) {
          // A legacy reply can satisfy a due refresh without cancelling a future one.
          nextChange.current = null;
        }
        checkedScopeRef.current = requestScope;
        rememberStoreModules(active, completion.length > 0);
      }
      const manual = manualAssignmentRefresh.current === requestScope;
      manualAssignmentRefresh.current = null;
      if (active.some((m) => m.module_id === 'plugin_integrations')) {
        if (!manual) void learnStorePlugins();
        else if (!result.fromCache) void learnStorePlugins(true);
      }
      const transformed = ensureCoreModulesPresent(transformApiModules(active));
      const previousApiModules = requestScope === renderScope ? apiModules : NO_API_MODULES;
      const removedModuleIds = getRemovedModuleIds(
        new Set(previousApiModules.map(m => m.module_id)),
        new Set(active.map(m => m.module_id)),
      );
      if (removedModuleIds.length > 0) {
        console.log('[ModuleContext] Modules removed/deactivated:', removedModuleIds);
      }

      const nextSnapshot: ModuleSnapshot = {
        enabledModules: transformed,
        lockedModules: NO_LOCKED_MODULES,
        apiModules: active,
        finishOnly: completion,
        businessType: cacheBusinessType,
        organizationId: response.organization_id || identity.organizationId,
      };
      publishModules(previous => {
        const current = previous?.scope === requestScope
          ? previous.snapshot
          : requestScope === renderScope ? cachedSnapshot : null;
        if (!current) return { scope: requestScope, snapshot: nextSnapshot };

        const next = {
          ...nextSnapshot,
          enabledModules: areEnabledModuleListsEquivalent(current.enabledModules, transformed)
            ? current.enabledModules : transformed,
          apiModules: areApiModuleListsEquivalent(current.apiModules, active)
            ? current.apiModules : active,
        };
        if (previous?.scope === requestScope &&
            current.enabledModules === next.enabledModules &&
            current.lockedModules.length === 0 &&
            current.apiModules === next.apiModules &&
            JSON.stringify(current.finishOnly) === JSON.stringify(completion) &&
            current.businessType === next.businessType &&
            current.organizationId === next.organizationId) return previous;

        return { scope: requestScope, snapshot: next };
      });

      if (cacheBusinessType && response.organization_id) {
        saveToCache(requestScope, identity, transformed, [], cacheBusinessType,
          response.organization_id, active, completion, response.timestamp);
      }

      setError(result.fromCache && result.stale ? 'Module data is stale' : null);
    } catch (err) {
      console.error('[ModuleContext] Error syncing from admin:', err);
    } finally {
      inFlightSyncRef.current = null;
      if (reportSyncing) setIsSyncing(false);
      if (resyncPendingRef.current) {
        resyncPendingRef.current = false;
        void syncModulesFromAdmin({ reportSyncing: false });
      } else if (checkedScopeRef.current === requestScope) {
        unansweredRef.current.count = 0;
      } else if (tryAgain && !options.afterHeartbeat) {
        const delay = UNANSWERED_RETRY_DELAYS_MS[Math.min(unansweredRef.current.count++, UNANSWERED_RETRY_DELAYS_MS.length - 1)];
        unansweredRef.current.timer = setTimeout(() => { void syncModulesFromAdmin({ reportSyncing: false }); }, delay);
      }
    }
  }, [apiModules, bridge.modules, bridge.terminalConfig, businessType, cachedSnapshot, renderScope, saveToCache, transformApiModules]);

  /** Resolve local terminal configuration independently of the module snapshot. */
  const resolveModules = useCallback(async (options: ResolveModulesOptions = {}) => {
    const requestScope = moduleScope();
    const showLoading = options.showLoading !== false;
    if (showLoading) setIsLoading(true);

    try {
      const orgId = await bridge.terminalConfig.getOrganizationId();
      const bType = normalizeBusinessTypeAlias(await bridge.terminalConfig.getBusinessType());
      if (requestScope !== moduleScope()) return;

      if (orgId) setOrganizationId(orgId);
      if (isValidBusinessType(bType)) setBusinessType(bType);
      if (!orgId) {
        setError('Organization ID not available');
      } else if (!bType) {
        setError('Business type not available');
      } else if (!isValidBusinessType(bType)) {
        setError(`Invalid business type: ${bType}`);
      } else {
        setError(modulesKnownForScope ? null : 'Module state unavailable');
      }
    } catch (err) {
      if (requestScope !== moduleScope()) return;
      console.error('[ModuleContext] Failed to resolve modules:', err);
      setError(modulesKnownForScope ? null : 'Module state unavailable');
    } finally {
      if (showLoading) setIsLoading(false);
    }
  }, [bridge.terminalConfig, modulesKnownForScope]);

  const refreshModules = useCallback(() => resolveModules(), [resolveModules]);

  const isModuleEnabled = useCallback(
    (moduleId: ModuleId): boolean =>
      (isCoreModule(moduleId) || (modulesKnownForScope && renderScope === moduleScope())) &&
      enabledModules.some((m) => m.module.id === moduleId) &&
      hasRequiredModuleDependencies(enabledModules, moduleId),
    [enabledModules, modulesKnownForScope, renderScope],
  );

  // Keep the existing background startup fetch, including when startup began
  // without identity and the scope first becomes available at PIN login.
  useEffect(() => {
    if (observedScopeRef.current === renderScope) return;
    if (observedScopeRef.current !== undefined) revokeSessionAssignments();
    observedScopeRef.current = renderScope;
    nextChange.current = null;

    if (modulesKnownForScope) {
      setIsLoading(false);
      void resolveModules({ showLoading: false });
      void syncModulesFromAdmin({ reportSyncing: false });
    } else {
      const generation = requestGenerationRef.current;
      void resolveModules().then(() => {
        if (renderScope && renderScope === moduleScope() && generation === requestGenerationRef.current) {
          void syncModulesFromAdmin();
        }
      });
    }
  }, [modulesKnownForScope, renderScope, resolveModules, syncModulesFromAdmin]);

  useEffect(() => {
    const rereadScope = () => setScopeRevision(revision => revision + 1);
    const revoke = () => {
      manualAssignmentRefresh.current = null;
      revokeSessionAssignments();
    };
    const pause = () => {
      manualAssignmentRefresh.current = null;
      pauseSessionAssignments();
    };
    const credentialsUpdating = (updating: boolean) => { changingCredentials.current = updating; };
    const handleSyncStatus = (status: { remoteAuthPaused?: boolean }) => {
      if (!changingCredentials.current && status?.remoteAuthPaused === false) resumeSessionAssignments();
    };
    const credentialsChanged = (next?: {
      organization_id?: string; branch_id?: string; terminal_id?: string; admin_dashboard_url?: string;
    }) => {
      const current = getModuleCacheIdentity();
      if ((next?.organization_id !== undefined && next.organization_id !== current.organizationId) ||
          (next?.branch_id !== undefined && next.branch_id !== current.branchId) ||
          (next?.terminal_id !== undefined && next.terminal_id !== current.terminalId) ||
          (next?.admin_dashboard_url !== undefined && next.admin_dashboard_url !== current.adminDashboardUrl) ||
          !resumeSessionAssignments()) revoke();
      rereadScope();
    };
    const handleSettingsUpdate = (payload: unknown) => {
      if (shouldResolveModulesForTerminalSettingsEvent(payload)) {
        requestGenerationRef.current++;
        if (observedScopeRef.current !== moduleScope()) {
          rereadScope();
        } else {
          void resolveModules({ showLoading: false });
          void syncModulesFromAdmin({ reportSyncing: false });
        }
        return;
      }

      // A till's settings do not change its modules, and it saves one with every sync of its orders.
      if (checkedScopeRef.current === moduleScope()) return;
      if (observedScopeRef.current !== moduleScope()) {
        rereadScope();
        return;
      }
      console.log('[ModuleContext] Terminal settings updated, syncing modules without navigation reload');
      void syncModulesFromAdmin({ reportSyncing: false });
    };
    // A live change of the store's modules, or someone pressing Sync now in Settings.
    const handleModuleRefresh = (payload?: unknown) => {
      if ((payload as { reason?: string } | null)?.reason === 'manual') {
        manualAssignmentRefresh.current = moduleScope();
        revokeSessionAssignments();
      }
      if (observedScopeRef.current !== moduleScope()) {
        rereadScope();
      } else if (inFlightSyncRef.current) {
        // A change during a read may be missing from its answer.
        resyncPendingRef.current = true;
      } else {
        void syncModulesFromAdmin({ reportSyncing: false });
      }
    };

    const afterHeartbeat = () => {
      const due = nextChange.current;
      if (due && due.scope === moduleScope() && performance.now() >= due.at && !inFlightSyncRef.current) {
        void syncModulesFromAdmin({ reportSyncing: false, afterHeartbeat: true });
      }
    };
    const pluginObserved = (payload: unknown) => {
      const event = payload as { scope?: unknown; revision?: unknown } | null;
      if (typeof event?.scope === 'string' && (typeof event.revision === 'string' || event.revision === null)) {
        void observePluginRevision(event.scope, event.revision);
      }
    };
    onEvent('plugins:observed', pluginObserved);
    onEvent('terminal:heartbeat-sent', afterHeartbeat);
    onEvent('terminal-disabled', revoke);
    onEvent('terminal-credentials-updating', credentialsUpdating);
    onEvent('terminal-auth-paused', pause);
    onEvent('terminal-auth-resumed', handleSyncStatus);
    onEvent('sync:status', handleSyncStatus);
    onEvent('plugins:revoked', revoke);
    onEvent('terminal-settings-updated', handleSettingsUpdate);
    onEvent('modules:refresh-needed', handleModuleRefresh);
    onEvent('terminal-credentials-updated', credentialsChanged);
    onEvent('terminal-config-updated', rereadScope);
    return () => {
      offEvent('plugins:observed', pluginObserved);
      offEvent('terminal:heartbeat-sent', afterHeartbeat);
      offEvent('terminal-disabled', revoke);
      offEvent('terminal-credentials-updating', credentialsUpdating);
      offEvent('terminal-auth-paused', pause);
      offEvent('terminal-auth-resumed', handleSyncStatus);
      offEvent('sync:status', handleSyncStatus);
      offEvent('plugins:revoked', revoke);
      offEvent('terminal-settings-updated', handleSettingsUpdate);
      offEvent('modules:refresh-needed', handleModuleRefresh);
      offEvent('terminal-credentials-updated', credentialsChanged);
      offEvent('terminal-config-updated', rereadScope);
    };
  }, [resolveModules, syncModulesFromAdmin]);

  // A start without internet checks what the store has once it is back.
  useEffect(() => subscribeConnectivityRestored(() => {
    if (checkedScopeRef.current !== moduleScope()) void syncModulesFromAdmin({ reportSyncing: false });
  }), [syncModulesFromAdmin]);

  /**
   * Precomputed navigation-ready modules.
   * Combines enabled and locked modules, filters by showInNavigation,
   * sorts by sortOrder ascending (modules without sortOrder default to end),
   * and includes access flags.
   * Core modules (dashboard) are always included regardless of API response.
   * This eliminates the need for NavigationSidebar to recompute on each render.
   * 
   * @see Requirements 2.3, 1.4, 2.4
   */
  const navigationModules = useMemo((): NavigationModule[] => {
    // Ensure core modules are always present (Requirement 2.3, 1.4)
    const modulesWithCore = ensureCoreModulesPresent(enabledModules);
    
    // Create a map of enabled module IDs for quick lookup
    const enabledIds = new Set(modulesWithCore.map((m) => m.module.id));
    
    // Create a map of locked modules with their required plans
    const lockedMap = new Map<string, string>();
    for (const m of lockedModules) {
      if (m.requiredPlan) {
        lockedMap.set(m.module.id, m.requiredPlan);
      }
    }

    // Combine all modules (enabled + locked) that should show in navigation
    const allNavModules: NavigationModule[] = [];

    // A module may only reach navigation if this client can actually render
    // it: a core screen, an implemented module, or an explicit "coming soon"
    // entry (disabled in NavigationSidebar). Without this, any pos_enabled
    // catalog module the desktop has not implemented (e.g. gift_cards before
    // THE-307) renders an enabled nav button with no view behind it.
    const isRenderable = (moduleId: string): boolean =>
      isCoreModule(moduleId) || shouldShowInNavigation(moduleId);

    // Add enabled modules (including guaranteed core modules)
    for (const m of modulesWithCore) {
      if (
        !isModuleExcludedFromPos(m.module.id) &&
        m.module.showInNavigation &&
        isRenderable(m.module.id) &&
        hasRequiredModuleDependencies(modulesWithCore, m.module.id)
      ) {
        allNavModules.push({
          module: m.module,
          isEnabled: true,
          isLocked: false,
        });
      }
    }

    // A sold gift card belongs at payment only. Never advertise issue or reload.
    for (const id of COMPLETION_VIEWS) {
      if (!finishOnly.includes(id)) continue;
      const module = getFallbackModuleMetadata(id as ModuleId);
      allNavModules.push({ module, isEnabled: true, isLocked: false });
    }

    // Add locked modules (not already in enabled)
    for (const m of lockedModules) {
      if (!isModuleExcludedFromPos(m.module.id) && m.module.showInNavigation && isRenderable(m.module.id) && !enabledIds.has(m.module.id)) {
        allNavModules.push({
          module: m.module,
          isEnabled: false,
          isLocked: true,
          requiredPlan: m.requiredPlan,
        });
      }
    }

    // Sort by sortOrder ascending (Requirement 2.4)
    // Modules without sortOrder (undefined/null) default to end (Number.MAX_SAFE_INTEGER)
    return allNavModules.sort((a, b) => {
      const sortOrderA = a.module.sortOrder ?? Number.MAX_SAFE_INTEGER;
      const sortOrderB = b.module.sortOrder ?? Number.MAX_SAFE_INTEGER;
      return sortOrderA - sortOrderB;
    });
  }, [enabledModules, lockedModules, finishOnly]);

  const value: ModuleContextType = {
    finishOnly,
    businessType,
    organizationId,
    enabledModules,
    lockedModules,
    modulesKnownForScope,
    isLoading: isLoading && !modulesKnownForScope,
    error,
    refreshModules,
    isModuleEnabled,
    navigationModules,
    syncModulesFromAdmin,
    apiModules,
    isSyncing,
  };

  return <ModuleContext.Provider value={value}>{children}</ModuleContext.Provider>;
};

// =============================================
// HOOKS
// =============================================

/** The module context, or null outside a ModuleProvider (a page that also renders alone, e.g. in tests). */
export const useOptionalModules = (): ModuleContextType | null => useContext(ModuleContext) ?? null;

/**
 * Hook to access the full module context
 */
export const useModules = (): ModuleContextType => {
  const context = useContext(ModuleContext);
  if (context === undefined) {
    throw new Error('useModules must be used within a ModuleProvider');
  }
  return context;
};

// =============================================
// STATIC UTILITIES
// =============================================

/**
 * Module access result type
 */
export interface ModuleAccessResult {
  isEnabled: boolean;
  isLocked: boolean;
  module: ModuleMetadata | undefined;
  requiredPlan: string | undefined;
}

/**
 * Static utility to check module access without using hooks.
 * Use this in loops, callbacks, or other places where hooks cannot be called.
 * For component-level access checks, prefer useModuleAccess hook.
 */
export const getModuleAccessStatic = (
  enabledModules: EnabledModule[],
  lockedModules: EnabledModule[],
  moduleId: string
): ModuleAccessResult => {
  const resolvedModuleId = resolveViewModuleId(moduleId);
  const matchesModuleId = (candidate: EnabledModule) =>
    candidate.module.id === moduleId ||
    candidate.module.id === resolvedModuleId ||
    resolveViewModuleId(candidate.module.id) === resolvedModuleId;
  const foundEnabledModule = enabledModules.find(matchesModuleId);
  const enabledModule =
    foundEnabledModule && hasRequiredModuleDependencies(enabledModules, foundEnabledModule.module.id)
      ? foundEnabledModule
      : undefined;
  const lockedModule = lockedModules.find(matchesModuleId);

  if (enabledModule) {
    return {
      isEnabled: true,
      isLocked: false,
      module: enabledModule.module,
      requiredPlan: undefined,
    };
  }

  if (lockedModule) {
    return {
      isEnabled: false,
      isLocked: true,
      module: lockedModule.module,
      requiredPlan: lockedModule.requiredPlan,
    };
  }

  // Module not found in either list - get metadata directly
  const metadata = getFallbackModuleMetadata(resolvedModuleId as ModuleId);
  return {
    isEnabled: false,
    isLocked: false,
    module: metadata || undefined,
    requiredPlan: undefined,
  };
};

/**
 * Hook to check access for a specific module.
 * Internally uses getModuleAccessStatic for centralized logic.
 */
export const useModuleAccess = (moduleId: ModuleId): ModuleAccessResult => {
  const { enabledModules, lockedModules } = useModules();
  return getModuleAccessStatic(enabledModules, lockedModules, moduleId);
};
