import React, { createContext, useContext, useState, useEffect, useRef, ReactNode } from 'react';
import { StaffShift } from '../types';
import {
  getCachedTerminalCredentials,
  refreshTerminalCredentialCache,
} from '../services/terminal-credentials';
import { getBridge, offEvent, onEvent } from '../../lib';
import { getSecureSessionSync } from '../lib/secure-session-cache';
import { invalidateFinancialOpening, isFinancialOpeningAuthorizedFor } from '../lib/financial-opening';
import { openedBySupport } from './shift-actor';

interface StaffData {
  staffId: string;
  databaseStaffId?: string | null;
  name: string;
  role: string;
  branchId: string;
  terminalId: string;
  organizationId?: string;
  signedInAt?: string;
}

interface ShiftContextType {
  staff: StaffData | null;
  activeShift: StaffShift | null;
  isShiftActive: boolean;
  setStaff: (staff: StaffData | null, options?: { restoringLogin?: boolean }) => void;
  refreshActiveShift: (overrideStaffId?: string) => Promise<void>;
  setActiveShiftImmediate: (shift: StaffShift | null) => void;
  clearShift: () => void;
}

const ShiftContext = createContext<ShiftContextType | undefined>(undefined);
const INVALID_CONTEXT_VALUES = new Set([
  '',
  'default-branch',
  'default-terminal',
  'default-organization',
  'default-org',
]);

function normalizeContextValue(value: unknown): string | null {
  if (typeof value !== 'string') {
    return null;
  }
  const trimmed = value.trim();
  if (!trimmed) {
    return null;
  }
  if (INVALID_CONTEXT_VALUES.has(trimmed.toLowerCase())) {
    return null;
  }
  return trimmed;
}

function normalizeStoredStaff(value: unknown): StaffData | null {
  if (!value || typeof value !== 'object') {
    return null;
  }
  const candidate = value as Partial<StaffData>;
  const staffId = normalizeContextValue(candidate.staffId);
  const name = typeof candidate.name === 'string' ? candidate.name.trim() : '';
  const role = typeof candidate.role === 'string' ? candidate.role.trim() : '';
  const branchId = normalizeContextValue(candidate.branchId);
  const terminalId = normalizeContextValue(candidate.terminalId);
  const organizationId = normalizeContextValue(candidate.organizationId);

  if (!staffId || !name || !role || !branchId || !terminalId) {
    return null;
  }

  return {
    staffId,
    databaseStaffId: candidate.databaseStaffId ?? null,
    name,
    role,
    branchId,
    terminalId,
    organizationId: organizationId ?? undefined,
    signedInAt: typeof candidate.signedInAt === 'string' ? candidate.signedInAt : undefined,
  };
}

export { actingStaffId, openedBySupport } from './shift-actor';

function normalizeStoredShift(value: unknown): StaffShift | null {
  if (!value || typeof value !== 'object') {
    return null;
  }
  const candidate = value as StaffShift;
  if (candidate.status !== 'active') {
    return null;
  }
  if (!normalizeContextValue(candidate.branch_id) || !normalizeContextValue(candidate.terminal_id)) {
    return null;
  }
  return candidate;
}

type TerminalScope = { organizationId: string; branchId: string; terminalId: string };

/** Canonical native scope; a failed or placeholder read is unreadable, never a cached fallback. */
async function readCanonicalTerminalScope(bridge: ReturnType<typeof getBridge>): Promise<TerminalScope | null> {
  const read = (lookup: () => Promise<unknown>) =>
    Promise.resolve().then(lookup).then(normalizeContextValue, () => null);
  const [organizationId, branchId, terminalId] = await Promise.all([
    read(() => bridge.terminalConfig.getOrganizationId()),
    read(() => bridge.terminalConfig.getBranchId()),
    read(() => bridge.terminalConfig.getTerminalId()),
  ]);
  return organizationId && branchId && terminalId ? { organizationId, branchId, terminalId } : null;
}

function sameStaffScope(left: StaffData | null, right: StaffData | null): boolean {
  return !!left && !!right && left.staffId === right.staffId && left.branchId === right.branchId &&
    left.terminalId === right.terminalId && (left.organizationId ?? null) === (right.organizationId ?? null);
}

export function ShiftProvider({ children }: { children: ReactNode }) {
  const bridge = getBridge();
  const [staff, setStaffState] = useState<StaffData | null>(null);
  const [activeShift, setActiveShift] = useState<StaffShift | null>(null);
  const staffRef = useRef<StaffData | null>(null);

  useEffect(() => {
    staffRef.current = staff;
  }, [staff]);

  // Load staff from localStorage on mount
  useEffect(() => {
    const storedStaff = localStorage.getItem('staff');
    if (storedStaff) {
      try {
        const parsedStaff = normalizeStoredStaff(JSON.parse(storedStaff));
        if (parsedStaff) {
          setStaffState(parsedStaff);
        } else {
          localStorage.removeItem('staff');
        }
      } catch (error) {
        console.error('Failed to parse stored staff data:', error);
        localStorage.removeItem('staff');
      }
    }
  }, []);
  // Attempt to restore active shift by terminal (used on startup and when settings arrive)
  const attemptRestoreByTerminal = async (
    canRestore?: () => boolean,
    replaceShift?: StaffShift | null,
  ): Promise<boolean> => {
    try {
      // Resolve branchId with multiple fallbacks
      let branchId: string | null = null;
      try { branchId = await bridge.terminalConfig.getBranchId(); } catch { }
      if (!branchId) {
        try { branchId = (await bridge.terminalConfig.getSetting('terminal', 'branch_id')) as string | null; } catch { }
      }
      if (!branchId) {
        branchId = normalizeContextValue(staff?.branchId)
          || (() => { try { return JSON.parse(localStorage.getItem('staff') || 'null')?.branchId || null } catch { return null } })()
          || (() => { try { return getSecureSessionSync()?.branchId ?? null } catch { return null } })()
          || null;
      }
      branchId = normalizeContextValue(branchId);

      // Resolve terminalId with multiple fallbacks
      let terminalId: string | null = null;
      try { terminalId = await bridge.terminalConfig.getTerminalId(); } catch { }
      if (!terminalId) {
        try { terminalId = (await bridge.terminalConfig.getSetting('terminal', 'terminal_id')) as string | null; } catch { }
      }
      if (!terminalId) {
        terminalId = normalizeContextValue(staff?.terminalId)
          || (() => { try { return JSON.parse(localStorage.getItem('staff') || 'null')?.terminalId || null } catch { return null } })()
          || (() => { try { return getSecureSessionSync()?.terminalId ?? null } catch { return null } })()
          || null;
      }
      terminalId = normalizeContextValue(terminalId);

      // Resolve organizationId with multiple fallbacks
      let organizationId: string | null = null;
      try { organizationId = await bridge.terminalConfig.getOrganizationId(); } catch { }
      if (!organizationId) {
        try { organizationId = (await bridge.terminalConfig.getSetting('terminal', 'organization_id')) as string | null; } catch { }
      }
      if (!organizationId) {
        organizationId = normalizeContextValue(staff?.organizationId)
          || (() => { try { return JSON.parse(localStorage.getItem('staff') || 'null')?.organizationId || null } catch { return null } })()
          || null;
      }
      organizationId = normalizeContextValue(organizationId);

      if (!branchId || !terminalId) {
        console.warn('[ShiftContext] attemptRestoreByTerminal: missing branch/terminal', { branchId, terminalId });
        return false;
      }

      const drawerShift = (reply: any) => {
        const shift = reply?.data ?? reply;
        return reply?.success !== false && shift?.status === 'active' &&
          ['cashier', 'manager'].includes(shift.role_type) ? shift : null;
      };
      let s: any = null;
      try { s = drawerShift(await bridge.shifts.getActiveCashierByTerminal(branchId, terminalId)); } catch { }
      if (!s) {
        try { s = drawerShift(await bridge.shifts.getActiveCashierByTerminalLoose(terminalId)); } catch { }
      }
      const result = s || await bridge.shifts.getActiveByTerminal(branchId, terminalId);
      s = result?.data ?? result;

      if (!s || (result?.success === false)) {
        // Loose fallback: try by terminal only (handles branchId mismatches between local and admin)
        try {
          console.warn('[ShiftContext] attemptRestoreByTerminal: strict lookup failed; trying terminal-only fallback', { terminalId });
          const looseResult = await bridge.shifts.getActiveByTerminalLoose(terminalId);
          s = looseResult?.data ?? looseResult;
          if (s && s.status === 'active') console.log('[ShiftContext] Restored active shift by terminal (loose)', { terminalId, shiftId: s.id, branchIdFromRow: s.branch_id });
        } catch (e) {
          console.warn('[ShiftContext] terminal-only fallback failed:', e);
        }
      }
      if (s && s.status === 'active') {
        if (canRestore && !canRestore()) return false;
        // Validate organization context if we have it
        if (organizationId && s.organization_id && organizationId !== s.organization_id) {
          console.warn('[ShiftContext] Organization mismatch - clearing shift', {
            expected: organizationId,
            found: s.organization_id
          });
          if (!canRestore) clearShift();
          return false;
        }

        console.log('[ShiftContext] Restored active shift by terminal', { branchId, terminalId, shiftId: s.id });
        setActiveShift(current => !canRestore || current === replaceShift ? s : current);
        // Restoring shift presence does not lend a marked shift's staff identity.
        if (!staff && !openedBySupport(s)) {
          setStaffState(prev => prev ?? {
            staffId: s.staff_id,
            name: (JSON.parse(localStorage.getItem('staff') || 'null')?.name) || 'Staff',
            role: s.role_type,
            branchId: s.branch_id || branchId,
            terminalId: s.terminal_id || terminalId,
            organizationId: s.organization_id || organizationId || undefined,
          });
        }
        return true;
      }
      return false;
    } catch (e) {
      console.warn('[ShiftContext] attemptRestoreByTerminal failed:', e);
      return false;
    }
  };

  useEffect(() => {
    let listening = true;
    const restoreSupportOpening = async (event: { action?: string; bySupport?: boolean } | null) => {
      if (event?.action !== 'open' || event.bySupport !== true) return;
      if (activeShift) {
        try {
          const reply = await bridge.shifts.getById(activeShift.id);
          if (reply?.success === false || (reply?.data ?? reply)?.status === 'active') return;
        } catch {
          return;
        }
      }
      if (listening) await attemptRestoreByTerminal(() => listening, activeShift);
    };
    onEvent('shift-updated', restoreSupportOpening);
    return () => {
      listening = false;
      offEvent('shift-updated', restoreSupportOpening);
    };
  }, [activeShift, staff]);

  // Restore active shift from localStorage on mount and validate against DB
  useEffect(() => {
    try {
      const storedShift = localStorage.getItem('activeShift');
      if (storedShift) {
        const parsed = normalizeStoredShift(JSON.parse(storedShift));
        if (parsed && parsed.status === 'active') {
          setActiveShift(parsed);
          // A cached row can restore presence. A marked row needs the person's own PIN to name staff.
          if (!staff && !openedBySupport(parsed)) {
            setStaffState(prev => prev ?? {
              staffId: parsed.staff_id,
              name: (JSON.parse(localStorage.getItem('staff') || 'null')?.name) || 'Staff',
              role: parsed.role_type,
              branchId: parsed.branch_id,
              terminalId: parsed.terminal_id,
            });
          }
          // Validate against local DB to ensure the shift is still active (e.g., after Z report)
          (async () => {
            try {
              // Skip validation for simple PIN login (pseudo-session)
              if (parsed.staff_id === 'local-simple-pin') {
                console.debug('[ShiftContext] Skipping shift validation for simple PIN login');
                await attemptRestoreByTerminal();
                return;
              }

              const result = await bridge.shifts.getActive(parsed.staff_id);
              // Handle wrapped IPC response - extract data from { success, data } format
              const latest = result?.data ?? result;

              if (latest && latest.status === 'active') {
                setActiveShift(latest);
              } else {
                console.warn('[ShiftContext] No active shift by staffId; trying terminal fallback...');
                const ok = await attemptRestoreByTerminal();
                if (!ok) {
                  setActiveShift(null);
                  localStorage.removeItem('activeShift');
                }
              }
            } catch (e) {
              console.warn('[ShiftContext] Active shift validation failed:', e);
              // Try terminal fallback even if validation failed
              const ok = await attemptRestoreByTerminal();
              if (!ok) {
                setActiveShift(null);
                localStorage.removeItem('activeShift');
              }
            }
          })();
        }
        if (!parsed) {
          localStorage.removeItem('activeShift');
        }
      } else {
        // Nothing stored, try to restore by terminal when app starts
        (async () => {
          const ok = await attemptRestoreByTerminal();
          if (!ok) {
            // leave as null; restrictions will show until check-in
          }
        })();
      }
    } catch (e) {
      console.warn('[ShiftContext] Failed to restore activeShift from localStorage', e);
    }
  }, []);

  // Persist active shift so it survives app reload/login cycles until Z report/checkout
  useEffect(() => {
    try {
      if (activeShift && activeShift.status === 'active') {
        localStorage.setItem('activeShift', JSON.stringify(activeShift));
      } else {
        localStorage.removeItem('activeShift');
      }
    } catch (e) {
      console.warn('[ShiftContext] Failed to persist activeShift', e);
    }
  }, [activeShift]);


  // Refresh active shift when staff changes
  // Do NOT clear activeShift when staff is null; shifts persist across logout until Z Report.
  useEffect(() => {
    if (staff?.staffId) {
      refreshActiveShift();
    } else {
      // Leave activeShift as-is; restoration logic (localStorage/terminal fallback) handles state
      console.debug('[ShiftContext] staff missing; preserving activeShift until Z Report');
    }
  }, [staff?.staffId]);

  // Hardening: if staff exists but organization is missing, merge from shift/terminal context.
  useEffect(() => {
    let disposed = false;

    const hydrateMissingStaffOrganization = async () => {
      if (!staff || normalizeContextValue(staff.organizationId)) {
        return;
      }

      let resolvedOrganizationId =
        normalizeContextValue((activeShift as any)?.organization_id) ||
        normalizeContextValue(getCachedTerminalCredentials().organizationId);

      if (!resolvedOrganizationId) {
        try {
          const refreshed = await refreshTerminalCredentialCache();
          resolvedOrganizationId = normalizeContextValue(refreshed.organizationId);
        } catch (error) {
          console.warn('[ShiftContext] Failed to refresh terminal identity for org hydration:', error);
        }
      }

      if (!resolvedOrganizationId || disposed) {
        return;
      }

      const mergedStaff = {
        ...staff,
        organizationId: resolvedOrganizationId,
      };
      setStaffState(mergedStaff);
      localStorage.setItem('staff', JSON.stringify(mergedStaff));
    };

    void hydrateMissingStaffOrganization();
    return () => {
      disposed = true;
    };
  }, [activeShift, staff]);

  const refreshActiveShift = async (overrideStaffId?: string) => {
    const sid = overrideStaffId || staff?.staffId;
    if (!sid) {
      setActiveShift(null);
      return;
    }

    // Skip shift query for simple PIN login (it's a pseudo-session, not a real staff shift)
    if (sid === 'local-simple-pin') {
      console.debug('[ShiftContext] Skipping shift query for simple PIN login');
      // Try terminal-based restore in case there's an actual shift active
      await attemptRestoreByTerminal();
      return;
    }

    try {
      console.log('[ShiftContext] refreshActiveShift -> querying staffId:', sid);
      const result = await bridge.shifts.getActive(sid);
      console.log('[ShiftContext] refreshActiveShift -> result:', result);

      // Handle wrapped IPC response - extract data from { success, data } format
      const shift = result?.data ?? result;

      if (!shift || (result?.success === false)) {
        console.warn('[ShiftContext] Staff appears logged in but no active shift found for staffId:', sid);
        // Attempt fallback by terminal
        const ok = await attemptRestoreByTerminal();
        if (!ok) {
          console.warn('[ShiftContext] Terminal fallback failed; preserving existing activeShift if any');
        }
        return;
      }

      // Verify shift is active
      if (shift.status !== 'active') {
        console.warn('[ShiftContext] Shift found but not active:', shift.status);
        const ok = await attemptRestoreByTerminal();
        if (!ok) {
          console.warn('[ShiftContext] Terminal fallback failed; preserving existing activeShift if any');
        }
        return;
      }

      setActiveShift(shift);
    } catch (error) {
      console.error('Failed to fetch active shift:', error);
      // Try fallback before giving up
      const ok = await attemptRestoreByTerminal();
      if (!ok) setActiveShift(null);
    }
  };

  // Re-attempt restore when terminal settings are updated (they may arrive after app start)
  useEffect(() => {
    const handleTerminalSettingsUpdated = () => {
      if (!activeShift || activeShift.status !== 'active') {
        attemptRestoreByTerminal();
      }
    };
    onEvent('terminal-settings-updated', handleTerminalSettingsUpdated);
    return () => {
      offEvent('terminal-settings-updated', handleTerminalSettingsUpdated);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeShift?.id]);

  useEffect(() => {
    const handleSyncComplete = async () => {
      if (!activeShift || activeShift.status !== 'active') {
        return;
      }

      const currentSyncStatus = String(activeShift.sync_status ?? '').trim().toLowerCase();
      if (currentSyncStatus === 'synced') {
        return;
      }

      try {
        const result = await bridge.shifts.getById(activeShift.id);
        const refreshedShift = result?.data ?? result;
        if (refreshedShift && refreshedShift.status === 'active') {
          setActiveShift(refreshedShift);
          return;
        }
      } catch (error) {
        console.warn('[ShiftContext] Failed to refresh active shift on sync completion:', error);
      }

      await refreshActiveShift(activeShift.staff_id);
    };

    onEvent('sync:complete', handleSyncComplete);
    return () => {
      offEvent('sync:complete', handleSyncComplete);
    };
  }, [activeShift?.id, activeShift?.staff_id, activeShift?.status, activeShift?.sync_status]);


  const setStaff: ShiftContextType['setStaff'] = (newStaff, options) => {
    // The restored till login and the operator who continued a marked shift are separate.
    if (options?.restoringLogin && newStaff && !newStaff.databaseStaffId) {
      try {
        const storedStaff = normalizeStoredStaff(JSON.parse(localStorage.getItem('staff') || 'null'));
        const storedShift = normalizeStoredShift(JSON.parse(localStorage.getItem('activeShift') || 'null'));
        if (storedStaff?.signedInAt && storedShift && openedBySupport(storedShift) &&
            storedStaff.branchId === newStaff.branchId && storedStaff.terminalId === newStaff.terminalId &&
            storedShift.branch_id === newStaff.branchId && storedShift.terminal_id === newStaff.terminalId) {
          newStaff = storedStaff;
        }
      } catch { }
    }
    // Dedicated financial authority survives only an unchanged staff scope or the exact tuple of a
    // current usable, authorized native projection (same-cashier publication by the opening modal).
    if (!newStaff || !(isFinancialOpeningAuthorizedFor(newStaff) || sameStaffScope(staffRef.current, newStaff))) {
      invalidateFinancialOpening();
    }
    staffRef.current = newStaff;
    setStaffState(newStaff);
    if (newStaff) {
      localStorage.setItem('staff', JSON.stringify(newStaff));
    } else {
      localStorage.removeItem('staff');
    }
  };

  const clearShift = () => {
    invalidateFinancialOpening();
    staffRef.current = null;
    setStaffState(null);
    setActiveShift(null);
    localStorage.removeItem('staff');
    try { localStorage.removeItem('activeShift'); } catch { }
  };

  // Monitor terminal ID changes and clear shifts when it changes
  useEffect(() => {
    let disposed = false;

    const monitorTerminalSwitch = async () => {
      const cachedTerminalId = getCachedTerminalCredentials().terminalId || '';
      const refreshed = await refreshTerminalCredentialCache();
      const currentTerminalId = (refreshed.terminalId || cachedTerminalId || '').trim();
      if (disposed || !currentTerminalId) return;

      const lastTerminalId = localStorage.getItem('last_known_terminal_id');
      if (lastTerminalId && currentTerminalId !== lastTerminalId) {
        console.log('[ShiftContext] Terminal ID changed, clearing shifts', {
          from: lastTerminalId,
          to: currentTerminalId
        });
        clearShift();
      }

      localStorage.setItem('last_known_terminal_id', currentTerminalId);
    };

    void monitorTerminalSwitch();
    return () => { disposed = true; };
  }, []);

  // Dedicated financial authority follows the canonical native terminal scope, independent of
  // shift, user and realtime state. Only the latest read decides; an unchanged scope keeps it.
  useEffect(() => {
    let disposed = false;
    let latestRead = 0;
    let verified: TerminalScope | null = null;

    const verifyTerminalScope = () => {
      const read = ++latestRead;
      void readCanonicalTerminalScope(bridge).then((scope) => {
        if (disposed || read !== latestRead) return;
        if (!scope) {
          invalidateFinancialOpening();
          return;
        }
        const previous = verified;
        verified = scope;
        if (previous && (previous.organizationId !== scope.organizationId ||
            previous.branchId !== scope.branchId || previous.terminalId !== scope.terminalId)) {
          invalidateFinancialOpening();
        }
      });
    };

    const scopeEvents = ['terminal-settings-updated', 'terminal-config-updated', 'terminal-credentials-updated'];
    scopeEvents.forEach((event) => onEvent(event, verifyTerminalScope));
    verifyTerminalScope();
    return () => {
      disposed = true;
      scopeEvents.forEach((event) => offEvent(event, verifyTerminalScope));
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const isShiftActive = activeShift !== null && activeShift.status === 'active';

  return (
    <ShiftContext.Provider
      value={{
        staff,
        activeShift,
        isShiftActive,
        setStaff,
        refreshActiveShift,
        setActiveShiftImmediate: setActiveShift,
        clearShift
      }}
    >
      {children}
    </ShiftContext.Provider>
  );
}

export function useShift() {
  const context = useContext(ShiftContext);
  if (context === undefined) {
    throw new Error('useShift must be used within a ShiftProvider');
  }
  return context;
}

export function useOptionalShift() {
  return useContext(ShiftContext);
}
