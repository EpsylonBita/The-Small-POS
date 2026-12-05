/**
 * useAppointments Hook
 * 
 * React hook for managing appointments in the POS system (Salon Vertical).
 * Provides data fetching, mutations, and real-time updates.
 * 
 * Task 17.2: Create POS appointments interface
 */

import { useState, useEffect, useCallback, useMemo, useRef } from 'react';
import toast from 'react-hot-toast';
import { useTranslation } from 'react-i18next';
import {
  appointmentsService,
  Appointment,
  AppointmentFilters,
  AppointmentStats,
  AppointmentStatus,
} from '../services/AppointmentsService';
import { offEvent, onEvent } from '../../lib';

interface UseAppointmentsProps {
  branchId: string;
  organizationId: string;
  filters?: AppointmentFilters;
  enableRealtime?: boolean;
}

interface CreateAppointmentData {
  clientRequestId?: string;
  /** Salon #84: the schedule warning of this time was confirmed by this staff member. */
  scheduleOverride?: { confirmedByStaffId?: string | null };
  customerId?: string | null;
  customerName?: string;
  customerPhone?: string;
  staffId: string;
  serviceId: string;
  startTime: string;
  endTime: string;
  notes?: string;
  /** Shown on the card until the server lists the booking (the till's own copy carries no names). */
  staffName?: string;
  serviceName?: string;
}

interface UseAppointmentsReturn {
  // Data
  appointments: Appointment[];
  stats: AppointmentStats;
  staff: { id: string; name: string }[];
  isLoading: boolean;
  error: string | null;

  // Actions
  refetch: () => Promise<void>;
  createAppointment: (data: CreateAppointmentData) => Promise<Appointment | null>;
  updateStatus: (appointmentId: string, status: AppointmentStatus, cancellationReason?: string) => Promise<boolean>;
  checkIn: (appointmentId: string) => Promise<boolean>;
  complete: (appointmentId: string) => Promise<boolean>;

  // Filters
  setFilters: (filters: AppointmentFilters) => void;
}
const APPOINTMENTS_REFRESH_MIN_MS = 30000;
/** How long a booking made on this till is kept while the server does not list it yet. */
const PENDING_CREATED_KEEP_MS = 5 * 60_000;

type PendingCreated = { appointment: Appointment; createdAt: number };

/** True when a time string names its zone (`Z` or `±hh:mm`); the till's own bookings carry store wall time without one. */
const hasZone = (time: string): boolean => /(?:Z|[+-]\d{2}:?\d{2})$/i.test(time.trim());

/** Store day of a booking: the date part of a zone-less store wall time, else the local day of the instant. */
const bookingDay = (time: string): string => {
  if (!hasZone(time)) return time.slice(0, 10);
  const d = new Date(time);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
};

/** Same start, compared only like with like: two instants, or two zone-less store wall times. Never the PC's zone. */
const sameStart = (x: string, y: string): boolean => {
  if (hasZone(x) && hasZone(y)) return Date.parse(x) === Date.parse(y);
  if (!hasZone(x) && !hasZone(y)) return x.slice(0, 16) === y.slice(0, 16);
  return false;
};

/**
 * Salon simulation #70 (28/11/2026): a reload right after a create replaced the list with the
 * server's copy before the queued create reached it, and the booking vanished for ~13 s. Bookings
 * made here stay in the list until the server lists them, or for PENDING_CREATED_KEEP_MS at most.
 * The server lists one under its own UUID with the till's id as client_request_id, in UTC; the till's
 * copy has store wall time without a zone. The first version compared the two starts with Date.parse,
 * which reads a zone-less time in the PC's zone: on a PC outside the store's zone the booking showed
 * twice (seen on screen 29/11/2026).
 */
export function mergePendingCreated(
  fetched: Appointment[],
  pending: Map<string, PendingCreated>,
  filters: AppointmentFilters,
  now = Date.now(),
): Appointment[] {
  const merged = [...fetched];
  for (const [key, entry] of pending) {
    const a = entry.appointment;
    const tillIds = new Set([a.id, a.clientRequestId, key].filter((id): id is string => Boolean(id)));
    const listed = fetched.some(f => tillIds.has(f.id) || (Boolean(f.clientRequestId) && tillIds.has(f.clientRequestId as string))
      || (f.staffId === a.staffId && f.serviceId === a.serviceId && sameStart(f.startTime, a.startTime)));
    if (listed || now - entry.createdAt > PENDING_CREATED_KEEP_MS) { pending.delete(key); continue; }
    const day = bookingDay(a.startTime);
    if ((filters.dateFrom && day < filters.dateFrom) || (filters.dateTo && day > filters.dateTo)) continue;
    // The same staff and status filters the server applies (review 04/12/2026): a booking kept here never shows
    // in another staff member's schedule. It stays kept, so it shows again when the filter allows it.
    if (filters.staffFilter && filters.staffFilter !== 'all' && a.staffId !== filters.staffFilter) continue;
    if (filters.statusFilter && filters.statusFilter !== 'all' && a.status !== filters.statusFilter) continue;
    merged.push(a);
  }
  return merged.sort((x, y) => Date.parse(x.startTime) - Date.parse(y.startTime));
}

export function useAppointments({
  branchId,
  organizationId,
  filters: propFilters,
  enableRealtime = true,
}: UseAppointmentsProps): UseAppointmentsReturn {
  const { t } = useTranslation();
  const [appointments, setAppointments] = useState<Appointment[]>([]);
  const [isLoading, setIsLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [filters, setFilters] = useState<AppointmentFilters>(propFilters || {});
  const pendingCreatedRef = useRef<Map<string, PendingCreated>>(new Map());

  // Sync filters when prop changes
  useEffect(() => {
    if (propFilters) {
      setFilters(propFilters);
    }
  }, [propFilters]);

  // Set context when branch/org changes
  useEffect(() => {
    if (branchId && organizationId) {
      appointmentsService.setContext(branchId, organizationId);
    }
  }, [branchId, organizationId]);

  // Fetch appointments
  const fetchAppointments = useCallback(async () => {
    if (!branchId || branchId.trim() === '') {
      setIsLoading(false);
      return;
    }

    setIsLoading(true);
    setError(null);

    try {
      console.log('[useAppointments] Fetching with branchId:', branchId, 'filters:', filters);
      const data = await appointmentsService.fetchAppointments(filters);
      console.log('[useAppointments] Fetched appointments:', data.length);
      setAppointments(mergePendingCreated(data, pendingCreatedRef.current, filters));
    } catch (err) {
      const message = err instanceof Error ? err.message : 'Failed to fetch appointments';
      setError(message);
      console.error('Error fetching appointments:', err);
    } finally {
      setIsLoading(false);
    }
  }, [branchId, filters]);

  // Initial fetch and refetch on filter changes
  useEffect(() => {
    fetchAppointments();
  }, [fetchAppointments]);

  // Event-driven refresh with a minimum cadence, always using CURRENT date filters.
  // (replaces the old unfiltered subscription flow which could leak out-of-range data)
  const filtersRef = useRef(filters);
  filtersRef.current = filters;

  useEffect(() => {
    if (!enableRealtime || !branchId || branchId.trim() === '') return;

    let disposed = false;
    let pendingTimer: ReturnType<typeof setTimeout> | null = null;
    let lastRefreshAt = Date.now();

    const refreshWithCurrentFilters = async () => {
      try {
        const data = await appointmentsService.fetchAppointments(filtersRef.current);
        if (!disposed) {
          setAppointments(mergePendingCreated(data, pendingCreatedRef.current, filtersRef.current));
        }
      } catch (err) {
        console.error('[useAppointments] Event-driven refresh error:', err);
      }
    };

    const scheduleRefresh = (delayMs = 250) => {
      if (disposed || pendingTimer) return;
      pendingTimer = setTimeout(() => {
        pendingTimer = null;
        lastRefreshAt = Date.now();
        void refreshWithCurrentFilters();
      }, delayMs);
    };

    const handleSyncStatus = () => {
      const now = Date.now();
      if (now - lastRefreshAt < APPOINTMENTS_REFRESH_MIN_MS) {
        return;
      }
      scheduleRefresh(300);
    };

    const handleSyncComplete = () => {
      scheduleRefresh(150);
    };

    onEvent('sync:status', handleSyncStatus);
    onEvent('sync:complete', handleSyncComplete);

    return () => {
      disposed = true;
      if (pendingTimer) clearTimeout(pendingTimer);
      offEvent('sync:status', handleSyncStatus);
      offEvent('sync:complete', handleSyncComplete);
    };
  }, [branchId, enableRealtime]);

  // Calculate stats
  const stats = useMemo(() => {
    return appointmentsService.calculateStats(appointments);
  }, [appointments]);

  // Get unique staff
  const staff = useMemo(() => {
    return appointmentsService.getUniqueStaff(appointments);
  }, [appointments]);

  // Create new appointment
  const createAppointment = useCallback(async (data: CreateAppointmentData): Promise<Appointment | null> => {
    try {
      const created = await appointmentsService.createAppointment(data);
      // The till's own copy has no names: show what the reception chose until the server lists it.
      const newAppointment: Appointment = {
        ...created,
        clientRequestId: created.clientRequestId ?? data.clientRequestId ?? null,
        staffName: created.staffName ?? data.staffName ?? null,
        serviceName: created.serviceName ?? data.serviceName ?? null,
      };
      pendingCreatedRef.current.set(newAppointment.id, { appointment: newAppointment, createdAt: Date.now() });
      
      // Add to local state
      setAppointments((prev) => 
        [...prev, newAppointment].sort(
          (a, b) => new Date(a.startTime).getTime() - new Date(b.startTime).getTime()
        )
      );
      
      toast.success(t('appointmentsView.toasts.created', { defaultValue: 'Appointment created successfully' }));
      return newAppointment;
    } catch (err) {
      // Staff never see the internal English error text (salon simulation #71).
      console.error('[useAppointments] createFailed:', err);
      const message = t('appointmentsView.toasts.createFailed', { defaultValue: 'Failed to create appointment' });
      toast.error(message);
      return null;
    }
  }, [t]);

  // Update appointment status
  const updateStatus = useCallback(async (
    appointmentId: string,
    status: AppointmentStatus,
    cancellationReason?: string,
  ): Promise<boolean> => {
    try {
      const updated = await appointmentsService.updateStatus(appointmentId, status, cancellationReason || undefined);
      
      // Update local state
      setAppointments((prev) =>
        prev.map((a) => (a.id === appointmentId ? updated : a))
      );
      
      // Explicit per-status keys (never raw enum text); the English
      // "Appointment <status>" stays only as the defaultValue safety net.
      toast.success(t(`appointmentsView.toasts.status.${status}`, { defaultValue: `Appointment ${status.replace('_', ' ')}` }));
      return true;
    } catch (err) {
      // Staff never see the internal English error text (salon simulation #71).
      console.error('[useAppointments] updateStatusFailed:', err);
      const message = t('appointmentsView.toasts.updateStatusFailed', { defaultValue: 'Failed to update status' });
      toast.error(message);
      return false;
    }
  }, [t]);

  // Check-in appointment
  const checkIn = useCallback(async (appointmentId: string): Promise<boolean> => {
    try {
      const updated = await appointmentsService.checkIn(appointmentId);
      
      setAppointments((prev) =>
        prev.map((a) => (a.id === appointmentId ? updated : a))
      );
      
      toast.success(t('appointmentsView.toasts.checkedIn', { defaultValue: 'Customer checked in' }));
      return true;
    } catch (err) {
      // Staff never see the internal English error text (salon simulation #71).
      console.error('[useAppointments] checkInFailed:', err);
      const message = t('appointmentsView.toasts.checkInFailed', { defaultValue: 'Failed to check in' });
      toast.error(message);
      return false;
    }
  }, [t]);

  // Complete appointment
  const complete = useCallback(async (appointmentId: string): Promise<boolean> => {
    try {
      const updated = await appointmentsService.complete(appointmentId);
      
      setAppointments((prev) =>
        prev.map((a) => (a.id === appointmentId ? updated : a))
      );
      
      toast.success(t('appointmentsView.toasts.completed', { defaultValue: 'Appointment completed' }));
      return true;
    } catch (err) {
      // Staff never see the internal English error text (salon simulation #71).
      console.error('[useAppointments] completeFailed:', err);
      const message = t('appointmentsView.toasts.completeFailed', { defaultValue: 'Failed to complete' });
      toast.error(message);
      return false;
    }
  }, [t]);

  return {
    appointments,
    stats,
    staff,
    isLoading,
    error,
    refetch: fetchAppointments,
    createAppointment,
    updateStatus,
    checkIn,
    complete,
    setFilters,
  };
}

export default useAppointments;
