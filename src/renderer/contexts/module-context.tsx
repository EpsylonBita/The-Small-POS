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
import { forgetStore, learnStorePlugins, rememberStoreModules } from '../services/store-acquisitions';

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
  /** Modules user can access */
  enabledModules: EnabledModule[];
  /** Modules requiring upgrade */
  lockedModules: EnabledModule[];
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
/** Tried again until the server answers, as on Android; the last delay repeats. */
const UNANSWERED_RETRY_DELAYS_MS = [60_000, 120_000, 240_000, 300_000];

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

export const ModuleProvider: React.FC<ModuleProviderProps> = ({ children }) => {
  const bridge = getBridge();
  const [businessType, setBusinessType] = useState<BusinessType | null>(null);
  const [organizationId, setOrganizationId] = useState<string | null>(null);
  const [storedEnabledModules, setEnabledModules] = useState<EnabledModule[]>([]);
  const [storedLockedModules, setLockedModules] = useState<EnabledModule[]>([]);
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [storedApiModules, setApiModules] = useState<POSModuleInfo[]>([]);
  const [isSyncing, setIsSyncing] = useState(false);
  
  // Ref to track sync in progress (doesn't cause re-renders)
  const isSyncingRef = useRef(false);
  const hasInitializedModulesRef = useRef(false);
  // Ref to store previous apiModules for comparison without causing re-renders.
  // (Used by the "removed modules" detector — compares previous API response
  // ids against the new ones — and is updated each cycle in
  // `syncModulesFromAdmin`.)
  const stateScopeRef = useRef<string | null>(null);
  const currentIdentity = getCachedTerminalCredentials();
  const renderScope = currentIdentity.organizationId && currentIdentity.branchId && currentIdentity.terminalId && localStorage.getItem('admin_dashboard_url')
    ? JSON.stringify([3, currentIdentity.organizationId, currentIdentity.branchId, currentIdentity.terminalId, (localStorage.getItem('admin_dashboard_url') || '').trim()]) : null;
  const stateIsCurrent = !!renderScope && stateScopeRef.current === renderScope;
  const enabledModules = stateIsCurrent ? storedEnabledModules : ensureCoreModulesPresent([]);
  const lockedModules = stateIsCurrent ? storedLockedModules : [];
  const apiModules = stateIsCurrent ? storedApiModules : [];
  const prevApiModulesRef = useRef<POSModuleInfo[]>([]);

  // Refs that mirror the current state variables for `syncModulesFromAdmin`'s
  // diff-before-setState short-circuit. The sync callback's deps deliberately
  // omit these arrays (to avoid re-creating the function on every render),
  // which means a direct closure read would be stale. Mirroring to refs via a
  // dedicated useEffect keeps the diffs always pointing at the latest value.
  const enabledModulesStateRef = useRef<EnabledModule[]>(enabledModules);
  const lockedModulesStateRef = useRef<EnabledModule[]>(lockedModules);
  const apiModulesStateRef = useRef<POSModuleInfo[]>(apiModules);
  useEffect(() => {
    enabledModulesStateRef.current = enabledModules;
  }, [enabledModules]);
  useEffect(() => {
    lockedModulesStateRef.current = lockedModules;
  }, [lockedModules]);
  useEffect(() => {
    apiModulesStateRef.current = apiModules;
  }, [apiModules]);

  const getModuleCacheIdentity = useCallback(() => {
    const creds = getCachedTerminalCredentials();
    const adminDashboardUrl =
      typeof window !== 'undefined'
        ? (localStorage.getItem('admin_dashboard_url') || '').trim()
        : '';

    return {
      organizationId: creds.organizationId,
      branchId: creds.branchId,
      terminalId: (creds.terminalId || '').trim(),
      adminDashboardUrl,
    };
  }, []);

  const moduleScope = useCallback(() => {
    const identity = getModuleCacheIdentity();
    return identity.organizationId && identity.branchId && identity.terminalId && identity.adminDashboardUrl
      ? JSON.stringify([3, identity.organizationId, identity.branchId, identity.terminalId, identity.adminDashboardUrl]) : null;
  }, [getModuleCacheIdentity]);
  const requestGenerationRef = useRef(0);
  const resyncPendingRef = useRef(false);
  /** The store whose module list the server itself has answered in this run; none while a read is unanswered. */
  const checkedScopeRef = useRef<string | null>(null);
  const unansweredRef = useRef<{ count: number; timer?: ReturnType<typeof setTimeout> }>({ count: 0 });
  useEffect(() => () => clearTimeout(unansweredRef.current.timer), []);
  /**
   * Reconstruct EnabledModule array from cached module IDs.
   * Looks up each ID in the local fallback metadata helper and drops unknown IDs.
   */
  const reconstructModulesFromIds = useCallback(
    (
      moduleIds: ModuleId[],
      lockedPlans: Record<string, string>
    ): { enabled: EnabledModule[]; locked: EnabledModule[] } => {
      const enabled: EnabledModule[] = [];
      const locked: EnabledModule[] = [];

      for (const id of moduleIds) {
        if (isModuleExcludedFromPos(id)) {
          continue;
        }
        const metadata = getFallbackModuleMetadata(id);
        if (metadata) {
          const requiredPlan = lockedPlans[id];
          if (requiredPlan) {
            locked.push({
              module: metadata,
              isEnabled: false,
              isLocked: true,
              requiredPlan,
            });
          } else {
            enabled.push({
              module: metadata,
              isEnabled: true,
              isLocked: false,
            });
          }
        } else {
          console.warn('[ModuleContext] Unknown module ID in cache, dropping:', id);
        }
      }

      return { enabled, locked };
    },
    []
  );

  /**
   * Save modules to localStorage cache.
   * Stores only module IDs to decouple from EnabledModule type evolution.
   * Also stores apiModules if provided.
   * 
   * Requirements: 5.1, 5.2
   */
  const saveToCache = useCallback(
    (
      modules: EnabledModule[],
      locked: EnabledModule[],
      bType: BusinessType,
      orgId: string,
      apiMods?: POSModuleInfo[],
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
          enabledModuleIds,
          lockedModuleIds,
          lockedModulePlans,
          businessType: bType,
          organizationId: orgId,
          scopeVersion: 3,
          branchId: getModuleCacheIdentity().branchId,
          terminalId: getModuleCacheIdentity().terminalId,
          adminDashboardUrl: getModuleCacheIdentity().adminDashboardUrl,
          timestamp: Date.now(),
          apiModules: apiMods,
          apiTimestamp: apiTs,
        };
        localStorage.setItem(`${CACHE_KEY}:${moduleScope()}`, JSON.stringify(cacheData));
      } catch (err) {
        console.warn('[ModuleContext] Failed to save cache:', err);
      }
    },
    [getModuleCacheIdentity, moduleScope]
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

  /**
   * Sync modules from admin dashboard API via IPC.
   * Handles module removal on deactivation by comparing previous and current state.
   * 
   * Requirements: 1.1, 1.2, 2.1, 3.4
   */
  const syncModulesFromAdmin = useCallback(async (options: SyncModulesOptions = {}): Promise<void> => {
    const requestScope = moduleScope();
    if (!requestScope) return;
    const requestGeneration = requestGenerationRef.current;
    const reportSyncing = options.reportSyncing !== false;
    // Prevent concurrent syncs - if already syncing, skip (use ref to avoid re-renders)
    if (isSyncingRef.current) {
      if (stateScopeRef.current !== requestScope) resyncPendingRef.current = true;
      console.log('[ModuleContext] Sync already in progress, skipping');
      return;
    }

    isSyncingRef.current = true;
    if (reportSyncing) {
      setIsSyncing(true);
    }

    checkedScopeRef.current = null;
    clearTimeout(unansweredRef.current.timer);
    let tryAgain = true;
    try {
      // Fetch modules from admin dashboard via typed bridge
      const result: any = await bridge.modules.fetchFromAdmin();
      // A till that must be connected again, or is another store's, has its own recovery.
      tryAgain = !result.errorCode && result.identityMatch !== false;

      if (requestScope !== moduleScope() || requestGeneration !== requestGenerationRef.current) {
        resyncPendingRef.current = true;
        return;
      }
      if (result.identityMatch === false) {
        localStorage.removeItem(`${CACHE_KEY}:${requestScope}`);
        stateScopeRef.current = null;
        forgetStore();
        setEnabledModules(ensureCoreModulesPresent([]));
        setLockedModules([]);
        setApiModules([]);
        return;
      }
      if (result.success && result.modules) {
        const scopeChanged = stateScopeRef.current !== requestScope;
        const cacheBusinessType = normalizeBusinessTypeAlias(await bridge.terminalConfig.getBusinessType()) || businessType;
        if (requestScope !== moduleScope() || requestGeneration !== requestGenerationRef.current) return;
        stateScopeRef.current = requestScope;
        const response = result.modules as POSModulesEnabledResponse;
        if (!result.fromCache) {
          checkedScopeRef.current = requestScope;
          rememberStoreModules(response.modules);
        }
        if (response.modules.some((m) => m.module_id === 'plugin_integrations')) void learnStorePlugins();
        const excludedModules = response.modules.filter((m) => isModuleExcludedFromPos(m.module_id));
        if (excludedModules.length > 0) {
          console.debug('[ModuleContext] Excluding POS-hidden modules from API payload:', excludedModules.map((m) => m.module_id));
        }
        
        // Get previous module IDs for comparison using ref (Requirement 3.4)
        const previousModuleIds = new Set(prevApiModulesRef.current.map(m => m.module_id));
        const currentModuleIds = new Set(response.modules.map(m => m.module_id));
        
        // Detect removed modules (Requirement 3.4)
        const removedModuleIds = getRemovedModuleIds(previousModuleIds, currentModuleIds);
        if (removedModuleIds.length > 0) {
          console.log('[ModuleContext] Modules removed/deactivated:', removedModuleIds);
        }
        
        // Update ref for next comparison
        prevApiModulesRef.current = response.modules;

        // Store raw API modules — but only if the id-set actually changed.
        // Skipping the setter on identical payloads avoids cascading
        // re-renders / re-mounts in components that key off this array.
        // We diff against `apiModulesStateRef.current` (mirrored from
        // state) rather than `apiModules` directly, since the closure of
        // this useCallback would otherwise hold a stale value.
        if (!areApiModuleListsEquivalent(apiModulesStateRef.current, response.modules)) {
          setApiModules(response.modules);
        }

        // Transform to EnabledModule format with POS filtering
        const transformed = ensureCoreModulesPresent(transformApiModules(response.modules));

        // Update enabled modules with API data only when the (id, enabled)
        // signature changed. This automatically removes modules not in the
        // latest API response (Requirement 3.4) without flickering on
        // no-op refreshes.
        if (scopeChanged || !areEnabledModuleListsEquivalent(enabledModulesStateRef.current, transformed)) {
          setEnabledModules(transformed);
        }

        // Clear locked modules when using API data (API already filters).
        // Only call the setter if the list is actually non-empty — avoids
        // triggering a re-render with a fresh empty-array reference every
        // sync cycle.
        if (lockedModulesStateRef.current.length > 0) {
          setLockedModules([]);
        }

        // Save to cache for future cache-first loading (Requirement 5.2)
        if (isValidBusinessType(cacheBusinessType) && response.organization_id) {
          saveToCache(
            transformed,
            [],
            cacheBusinessType,
            response.organization_id,
            response.modules,
            response.timestamp
          );
        }

        console.log('[ModuleContext] Synced modules from admin:', {
          total: response.modules.length,
          posEnabled: transformed.length,
          removed: removedModuleIds.length,
          fromCache: result.fromCache,
          stale: result.stale,
          identityMatch: result.identityMatch,
        });
        if (result.fromCache && result.stale) {
          setError('Module data is stale');
        } else if (result.fromCache && result.identityMatch === false) {
          setError('Module state unavailable');
        } else {
          setError(null);
        }
      } else {
        console.warn('[ModuleContext] Failed to sync from admin:', result.error);
        if (enabledModules.length === 0) {
          setError('Module state unavailable');
        }
      }
    } catch (err) {
      console.error('[ModuleContext] Error syncing from admin:', err);
      if (enabledModules.length === 0) {
        setError('Module state unavailable');
      }
    } finally {
      isSyncingRef.current = false;
      if (resyncPendingRef.current) {
        resyncPendingRef.current = false;
        setTimeout(() => { void syncModulesFromAdmin({ reportSyncing: false }); }, 0);
      } else if (checkedScopeRef.current === requestScope) {
        unansweredRef.current.count = 0;
      } else if (tryAgain) {
        const delay = UNANSWERED_RETRY_DELAYS_MS[Math.min(unansweredRef.current.count++, UNANSWERED_RETRY_DELAYS_MS.length - 1)];
        unansweredRef.current.timer = setTimeout(() => { void syncModulesFromAdmin({ reportSyncing: false }); }, delay);
      }
      if (reportSyncing) {
        setIsSyncing(false);
      }
    }
    // Note: Using refs for apiModules comparison and sync guard to prevent infinite loops
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [bridge.modules, transformApiModules, businessType, organizationId, saveToCache, moduleScope]);

  /**
   * Load cached modules from localStorage.
   * Reconstructs EnabledModule objects from stored IDs using fallback metadata.
   * Also loads apiModules if available in cache.
   * 
   * Requirements: 5.1, 5.2
   */
  const loadFromCache = useCallback((): {
    enabledModules: EnabledModule[];
    lockedModules: EnabledModule[];
    businessType: BusinessType;
    organizationId: string;
    apiModules?: POSModuleInfo[];
  } | null => {
    try {
      const cached = localStorage.getItem(`${CACHE_KEY}:${moduleScope()}`);
      if (!cached) return null;

      const data: ModuleCacheData = JSON.parse(cached);
      const identity = getModuleCacheIdentity();

      // Its age says nothing: the list is read at start and on a change. Only another till's is refused.
      if (!moduleScope() || data.scopeVersion !== 3 || data.organizationId !== identity.organizationId ||
          data.branchId !== identity.branchId || data.terminalId !== identity.terminalId ||
          data.adminDashboardUrl !== identity.adminDashboardUrl) return null;
      stateScopeRef.current = moduleScope();

      // If we have API modules in cache, use them directly
      if (data.apiModules) {
        const transformed = transformApiModules(data.apiModules);
        return {
          enabledModules: ensureCoreModulesPresent(transformed),
          lockedModules: [],
          businessType: normalizeBusinessTypeAlias(data.businessType),
          organizationId: data.organizationId,
          apiModules: data.apiModules,
        };
      }

      // Fallback: Reconstruct EnabledModule arrays from IDs
      const allIds = [...data.enabledModuleIds, ...data.lockedModuleIds];
      const { enabled, locked } = reconstructModulesFromIds(
        allIds as ModuleId[],
        data.lockedModulePlans || {}
      );

      // Filter enabled vs locked based on original arrays
      const enabledSet = new Set(data.enabledModuleIds);

      const enabledModules = enabled.filter((m) => enabledSet.has(m.module.id));
      const lockedModules: EnabledModule[] = [];

      // Rebuild locked modules with their required plans
      for (const id of data.lockedModuleIds) {
        const metadata = getFallbackModuleMetadata(id as ModuleId);
        if (metadata) {
          lockedModules.push({
            module: metadata,
            isEnabled: false,
            isLocked: true,
            requiredPlan: data.lockedModulePlans[id],
          });
        }
      }

      return {
        enabledModules,
        lockedModules,
        businessType: normalizeBusinessTypeAlias(data.businessType),
        organizationId: data.organizationId,
      };
    } catch {
      return null;
    }
  }, [getModuleCacheIdentity, moduleScope, reconstructModulesFromIds, transformApiModules]);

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

  /**
   * Resolve modules from main process
   */
  const resolveModules = useCallback(async (options: ResolveModulesOptions = {}) => {
    const requestScope = moduleScope();
    const showLoading = options.showLoading !== false;
    if (showLoading) {
      setIsLoading(true);
    }
    setError(null);

    try {
      // Fetch org configuration via typed bridge
      const orgId = await bridge.terminalConfig.getOrganizationId();
      const bType = normalizeBusinessTypeAlias(await bridge.terminalConfig.getBusinessType());
      if (requestScope !== moduleScope()) return;

      // Handle missing organization ID
      if (!orgId) {
        console.log('[ModuleContext] Organization ID not available, using cached modules');
        
        const cached = loadFromCache();
        if (cached) {
          setBusinessType(cached.businessType);
          setOrganizationId(cached.organizationId);
          setEnabledModules(cached.enabledModules);
          setLockedModules(cached.lockedModules);
          console.log('[ModuleContext] Loaded cached modules (missing org ID)');
        }
        
        setError('Organization ID not available');
        if (showLoading) {
          setIsLoading(false);
        }
        return;
      }

      // Handle missing business type (org exists but no business type)
      if (!bType) {
        console.warn('[ModuleContext] Business type not available for organization:', orgId);
        
        const cached = loadFromCache();
        if (cached) {
          setBusinessType(cached.businessType);
          setOrganizationId(cached.organizationId);
          setEnabledModules(cached.enabledModules);
          setLockedModules(cached.lockedModules);
          console.log('[ModuleContext] Using cached modules (missing business type)');
        }
        
        setOrganizationId(orgId);
        setError('Business type not available');
        if (showLoading) {
          setIsLoading(false);
        }
        return;
      }

      // Validate business type before using it
      if (!isValidBusinessType(bType)) {
        console.error('[ModuleContext] Invalid business type received:', bType);
        
        const cached = loadFromCache();
        if (cached) {
          setBusinessType(cached.businessType);
          setOrganizationId(cached.organizationId);
          setEnabledModules(cached.enabledModules);
          setLockedModules(cached.lockedModules);
        }
        
        setOrganizationId(orgId);
        setError(`Invalid business type: ${bType}`);
        if (showLoading) {
          setIsLoading(false);
        }
        return;
      }

      setOrganizationId(orgId);
      setBusinessType(bType);

      const cached = loadFromCache();
      if (cached) {
        setBusinessType(cached.businessType);
        setOrganizationId(cached.organizationId);
        setEnabledModules(cached.enabledModules);
        setLockedModules(cached.lockedModules);
        if (cached.apiModules) {
          setApiModules(cached.apiModules);
        }
        setError(null);
        return;
      }

      setEnabledModules(ensureCoreModulesPresent([]));
      setLockedModules([]);
      setApiModules([]);
      setError('Module state unavailable');
    } catch (err) {
      console.error('[ModuleContext] Failed to resolve modules:', err);

      // Fall back to cached data on error
      const cached = loadFromCache();
      if (cached) {
        setBusinessType(cached.businessType);
        setOrganizationId(cached.organizationId);
        setEnabledModules(cached.enabledModules);
        setLockedModules(cached.lockedModules);
        console.log('[ModuleContext] Using cached modules due to error');
      } else {
        setEnabledModules(ensureCoreModulesPresent([]));
        setLockedModules([]);
        setError('Module state unavailable');
      }
    } finally {
      if (showLoading) {
        setIsLoading(false);
      }
    }
  }, [bridge.terminalConfig, loadFromCache, saveToCache, moduleScope]);

  /**
   * Force refresh modules
   */
  const refreshModules = useCallback(async () => {
    // Clear cache before refreshing
    localStorage.removeItem(`${CACHE_KEY}:${moduleScope()}`);
    await resolveModules();
  }, [resolveModules, moduleScope]);

  /**
   * Check if a specific module is enabled
   */
  const isModuleEnabled = useCallback(
    (moduleId: ModuleId): boolean => {
      return (
        (isCoreModule(moduleId) || stateScopeRef.current === moduleScope()) &&
        enabledModules.some((m) => m.module.id === moduleId) &&
        hasRequiredModuleDependencies(enabledModules, moduleId)
      );
    },
    [enabledModules, moduleScope]
  );

  /**
   * Initialize on mount with cache-first loading strategy.
   * 
   * Cache-First Loading Flow (Requirements 5.2, 5.3):
   * 1. Immediately load cached modules for instant UI (synchronous)
   * 2. Set isLoading to false if cache is valid (UI is ready)
   * 3. Trigger background API fetch without blocking UI
   * 4. Update state when API response arrives (reactive update)
   * 
   * This ensures the UI is responsive immediately while fresh data
   * is fetched in the background.
   */
  useEffect(() => {
    if (hasInitializedModulesRef.current) {
      return;
    }
    hasInitializedModulesRef.current = true;

    let isMounted = true;
    
    // Step 1: Load cached modules immediately for instant UI (Requirement 5.2)
    const cached = loadFromCache();
    const hasCachedData = cached !== null;
    
    if (hasCachedData) {
      setBusinessType(cached.businessType);
      setOrganizationId(cached.organizationId);
      setEnabledModules(cached.enabledModules);
      setLockedModules(cached.lockedModules);
      if (cached.apiModules) {
        setApiModules(cached.apiModules);
      }
      // Step 2: If we have valid cache, UI is ready - set loading to false
      setIsLoading(false);
      console.log('[ModuleContext] Cache-first: Loaded cached modules immediately');
    }

    // Step 3: Trigger background API fetch without blocking UI (Requirement 5.3)
    const fetchInBackground = async () => {
      try {
        // If no cache, we need to wait for resolution (show loading state)
        if (!hasCachedData) {
          await resolveModules();
        } else {
          // With cache, resolve in background without putting navigation back
          // into its loading skeleton on every routine sync.
          resolveModules({ showLoading: false }).catch((err) => {
            console.warn('[ModuleContext] Background resolve failed:', err);
          });
        }
        
        // Step 4: Sync from admin in background - updates state reactively
        if (isMounted) {
          syncModulesFromAdmin({ reportSyncing: !hasCachedData }).catch((err) => {
            console.warn('[ModuleContext] Background admin sync failed:', err);
          });
        }
      } catch (err) {
        console.error('[ModuleContext] Background fetch error:', err);
      }
    };

    fetchInBackground();

    return () => {
      isMounted = false;
    };
    // Note: syncModulesFromAdmin excluded from deps - only want to run once on mount
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loadFromCache, resolveModules]);

  // Listen for terminal settings updates (Requirement 3.3)
  useEffect(() => {
    const handleSettingsUpdate = (payload: unknown) => {
      if (shouldResolveModulesForTerminalSettingsEvent(payload)) {
        requestGenerationRef.current++;
        stateScopeRef.current = null;
        prevApiModulesRef.current = [];
        setEnabledModules(ensureCoreModulesPresent([]));
        setLockedModules([]);
        setApiModules([]);
        resyncPendingRef.current = isSyncingRef.current;
        console.log('[ModuleContext] Terminal identity settings updated, refreshing modules');
        refreshModules();
        syncModulesFromAdmin();
        return;
      }

      // A till's settings do not change its modules, and it saves one with every sync of its orders.
      if (checkedScopeRef.current === moduleScope()) return;
      console.log('[ModuleContext] Terminal settings updated, syncing modules without navigation reload');
      syncModulesFromAdmin({ reportSyncing: false });
    };

    onEvent('terminal-settings-updated', handleSettingsUpdate);

    return () => {
      offEvent('terminal-settings-updated', handleSettingsUpdate);
    };
  }, [refreshModules, syncModulesFromAdmin, moduleScope]);

  // A start without internet checks what the store has once it is back.
  useEffect(() => subscribeConnectivityRestored(() => {
    if (checkedScopeRef.current !== moduleScope()) void syncModulesFromAdmin({ reportSyncing: false });
  }), [syncModulesFromAdmin, moduleScope]);

  // A live change of the store's modules, or someone pressing Sync now in Settings.
  useEffect(() => {
    const handleModuleRefresh = () => {
      // A change during a read may be missing from its answer.
      if (isSyncingRef.current) resyncPendingRef.current = true;
      else void syncModulesFromAdmin({ reportSyncing: false });
    };

    onEvent('modules:refresh-needed', handleModuleRefresh);

    return () => {
      offEvent('modules:refresh-needed', handleModuleRefresh);
    };
  }, [syncModulesFromAdmin]);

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
  }, [enabledModules, lockedModules]);

  const value: ModuleContextType = {
    businessType,
    organizationId,
    enabledModules,
    lockedModules,
    isLoading,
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
