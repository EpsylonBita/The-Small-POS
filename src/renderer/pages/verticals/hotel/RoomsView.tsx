import { SavedChargeRetry } from './SavedChargeRetry';
import { HotelCouponField } from './HotelCouponField';
import { HotelSettlementModal } from './HotelSettlementModal';
import { HotelVatField } from './HotelVatField';
import { hotelErrorCode, postHotelCharge, printHotelFolio, savedHotelCharges } from '../../../services/HotelSettlementService';
import { canChargeFolio, recordedFolioCurrency } from '../../../utils/folio-currency';
import { getStoreCurrency } from '../../../utils/store-currency';
/**
 * RoomsView - POS Room Status Grid (Redesigned)
 * 
 * Real-time room status management for hotel POS.
 * Features: Check-in, Reservations, Payment processing, Mobile responsive
 */

import React, { memo, useState, useEffect, useMemo, useRef, useId } from 'react';
import { LiquidGlassModal } from '../../../components/ui/pos-glass-components';
import { renderModalPortal } from '../../../utils/render-modal-portal';
import { useTranslation } from 'react-i18next';
import { AnimatePresence, motion, useReducedMotion } from 'framer-motion';
import toast from 'react-hot-toast';
import { useTheme } from '../../../contexts/theme-context';
import { useModules } from '../../../contexts/module-context';
import { useRooms } from '../../../hooks/useRooms';
import { formatCurrency } from '../../../utils/format';
import { useHotelClock } from '../../../hooks/useHotelClock';
import { roomWorkflowError } from '../../../utils/room-workflow';
import { reservationsService } from '../../../services/ReservationsService';
import { RoomCheckinModal, RoomReservationModal, RoomStaySelectorModal } from '../../../components/modals/RoomStayWorkflowModals';
import { posApiFetch, posApiPost } from '../../../utils/api-helpers';
import {
  parseFolioCheckoutOutstanding,
  type FolioChargeType,
  type FolioPaymentMethod,
} from '../../../utils/guest-billing';
import { 
  Bed, RefreshCw, Users, Wrench, Sparkles, Calendar, X, 
  // Hotel simulation #52: a neutral money icon, never «$» in a store that sells in euros.
  CreditCard, ReceiptText, Hash, User, Phone, Mail, Banknote,
} from 'lucide-react';
import {
  attachWorkspaceListFade, RoomBedIcon, WorkspaceOccupancy, WorkspaceChips, WorkspaceGroup, WorkspaceHeader, WorkspaceIconButton, WorkspaceSearch, WorkspaceSelect,
} from '../../../components/tables/TableWorkspace';
import type { Room, RoomStatus, RoomFilters } from '../../../services/RoomsService';
import { getRoomEffectiveStatus } from '../../../services/RoomsService';
import { FloatingActionButton } from '../../../components/ui/FloatingActionButton';
import { CentsMoneyInput } from '../../../components/ui/CentsMoneyInput';
import { getBridge, offEvent, onEvent } from '../../../../lib';
import {
  getCachedTerminalCredentials,
  refreshTerminalCredentialCache,
} from '../../../services/terminal-credentials';
import { pageMotionContainer, pageMotionItem } from '../../../components/ui/page-motion';

const statusConfig: Record<RoomStatus, { color: string; bgClass: string; icon: typeof Bed; label: string }> = {
  available: { color: 'text-emerald-700 dark:text-emerald-400', bgClass: 'bg-(--pos-s-surface-2) border-(--pos-s-border)', icon: Sparkles, label: 'Available' },
  occupied: { color: 'text-orange-700 dark:text-orange-400', bgClass: 'bg-(--pos-s-surface-2) border-(--pos-s-border)', icon: Users, label: 'Occupied' },
  cleaning: { color: 'text-amber-700 dark:text-amber-400', bgClass: 'bg-(--pos-s-surface-2) border-(--pos-s-border)', icon: Sparkles, label: 'Cleaning' },
  maintenance: { color: 'text-red-700 dark:text-red-400', bgClass: 'bg-(--pos-s-surface-2) border-(--pos-s-border)', icon: Wrench, label: 'Maintenance' },
  reserved: { color: 'text-yellow-700 dark:text-yellow-400', bgClass: 'bg-(--pos-s-surface-2) border-(--pos-s-border)', icon: Calendar, label: 'Reserved' },
};

type ModalType = 'none' | 'checkin' | 'reservation' | 'checkoutPayment' | 'charge' | 'action' | 'chooseCreate';

interface CheckoutPaymentData {
  couponId?: string;
  room: Room;
  folioId: string;
  amount: string;
  paymentMethod: FolioPaymentMethod;
  reference: string;
  notes: string;
}

interface FolioChargeData {
  clientRequestId: string;
  vatCategoryCode: string;
  room: Room;
  folioId: string;
  chargeType: FolioChargeType;
  description: string;
  amount: string;
  quantity: string;
  notes: string;
}

interface RoomCheckoutApiResponse {
  success: boolean;
  error?: string;
  code?: string;
  folioSkippedReason?: 'no_active_folio' | 'module_revoked' | null;
  alreadyConverged?: boolean;
  housekeepingTaskId?: string | null;
  housekeepingError?: string | null;
  completedReservationIds?: string[];
}

const getRoomGuestName = (room: Room): string | null =>
  room.activeFolio?.guestName || null;

// Locale-aware money formatting: delegates to the shared POS currency helper so
// Greek shows "145,00 €" instead of a hardcoded "$145.00".
const formatMoney = (amount: number, currency: string | null = getStoreCurrency()): string => formatCurrency(Number(amount) || 0, currency);

// Loose translate signature so the real i18next `t` is assignable without casts.
type RoomTranslateFn = (key: string, options?: Record<string, unknown>) => unknown;

// Localize known room-type slugs (standard/deluxe/suite/penthouse/accessible) via
// roomsView.roomTypes.*; genuinely custom room-type names with no mapping are kept
// verbatim so they never get clobbered or shown as a raw lowercase slug.
const translateRoomType = (t: RoomTranslateFn, roomType?: string | null): string => {
  const raw = (roomType ?? '').trim();
  if (!raw) return raw;
  const localized = t(`roomsView.roomTypes.${raw.toLowerCase()}`, { defaultValue: '' });
  return typeof localized === 'string' && localized ? localized : raw;
};

interface RoomsViewProps {
  /** Rendered inside the Orders hub: hides the internal FAB (the hub owns New Order). */
  embedded?: boolean;
  /**
   * Hub preset applied from the New Order -> Room flow:
   * - 'checkin' shows reserved rooms first and routes a room tap to the check-in path.
   * - 'reservation' shows available rooms first and routes a room tap to the reservation path.
   */
  hubPreset?: 'checkin' | 'reservation' | null;
  /** Bump to (re)apply hubPreset even when its value is unchanged between activations. */
  hubPresetSignal?: number;
}

export const RoomsView: React.FC<RoomsViewProps> = memo(({
  embedded = false,
  hubPreset = null,
  hubPresetSignal = 0,
}) => {
  const bridge = getBridge();
  const { t } = useTranslation();
  const reduceMotion = useReducedMotion();
  const revealMotion = {
    initial: reduceMotion ? false as const : { opacity: 0, height: 0, y: 12, overflow: 'hidden' },
    animate: { opacity: 1, height: 'auto', y: 0, overflow: 'visible' },
    exit: reduceMotion ? { opacity: 0 } : { opacity: 0, height: 0, overflow: 'hidden', transition: { overflow: { delay: 0, duration: 0 } } },
    transition: { duration: reduceMotion ? 0 : 0.24, ease: [0.2, 0.8, 0.2, 1] as const, overflow: { delay: reduceMotion ? 0 : 0.24, duration: 0 } },
  };

  const { resolvedTheme } = useTheme();
  const { organizationId, isModuleEnabled, finishOnly = [] } = useModules();
  const isDark = resolvedTheme === 'dark';
  // Self-gate (the room views used to check only guest_billing/reservations): an
  // organization without the module gets one clear line instead of a board that 403s.
  const finishingRooms = finishOnly.includes('rooms');
  const canStartStay = !finishingRooms && !finishOnly.includes('guest_billing');
  const hasRoomsModule = isModuleEnabled('rooms' as any) || finishingRooms;

  const [branchId, setBranchId] = useState<string | null>(null);
  const [localOrgId, setLocalOrgId] = useState<string | null>(null);
  
  // Filter states
  const [statusFilter, setStatusFilter] = useState<RoomStatus | 'all'>('all');
  const [floorFilter, setFloorFilter] = useState<number | 'all'>('all');
  const [searchTerm, setSearchTerm] = useState('');
  
  const roomListRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (roomListRef.current) roomListRef.current.scrollTop = 0;
  }, [statusFilter, floorFilter, searchTerm]);

  // Modal states
  const [modalType, setModalType] = useState<ModalType>('none');
  const [actionRoomId, setActionRoomId] = useState<string | null>(null);
  // Round 236: when driven from the Orders hub Room flow, a room tap routes straight to the
  // check-in / reservation path instead of the generic action sheet.
  const [hubMode, setHubMode] = useState<'checkin' | 'reservation' | null>(null);
  const [isOnline, setIsOnline] = useState(() =>
    typeof navigator === 'undefined' ? true : navigator.onLine,
  );
  
  const [checkinData, setCheckinData] = useState({ roomId: '' });
  const [reservationData, setReservationData] = useState({ roomId: '' });
  const { clock } = useHotelClock();
  const [settlementRequest, setSettlementRequest] = useState<{ folioId: string; amountCents: number; room: Room; couponId?: string } | null>(null);
  const [checkoutPaymentData, setCheckoutPaymentData] = useState<CheckoutPaymentData | null>(null);
  const [folioChargeData, setFolioChargeData] = useState<FolioChargeData | null>(null);

  const hasGuestBilling = isModuleEnabled('guest_billing' as any);
  const canAddCharge = hasGuestBilling && !finishingRooms;
  const hasReservations = isModuleEnabled('reservations' as any);

  useEffect(() => {
    if (typeof window === 'undefined') return;

    const updateNetworkState = () => setIsOnline(navigator.onLine);
    window.addEventListener('online', updateNetworkState);
    window.addEventListener('offline', updateNetworkState);

    return () => {
      window.removeEventListener('online', updateNetworkState);
      window.removeEventListener('offline', updateNetworkState);
    };
  }, []);

  useEffect(() => {
    let disposed = false;

    const hydrateTerminalIdentity = async () => {
      const cached = getCachedTerminalCredentials();
      if (!disposed) {
        setBranchId(cached.branchId || null);
        setLocalOrgId(cached.organizationId || null);
      }

      const refreshed = await refreshTerminalCredentialCache();
      if (!disposed) {
        setBranchId(refreshed.branchId || null);
        setLocalOrgId(refreshed.organizationId || null);
      }
    };

    const handleConfigUpdate = (data: { branch_id?: string; organization_id?: string }) => {
      if (disposed) return;
      if (typeof data?.branch_id === 'string' && data.branch_id.trim()) {
        setBranchId(data.branch_id.trim());
      }
      if (typeof data?.organization_id === 'string' && data.organization_id.trim()) {
        setLocalOrgId(data.organization_id.trim());
      }
    };

    hydrateTerminalIdentity();
    onEvent('terminal-config-updated', handleConfigUpdate);

    return () => {
      disposed = true;
      offEvent('terminal-config-updated', handleConfigUpdate);
    };
  }, [organizationId]);

  const effectiveOrgId = organizationId || localOrgId;

  // Memoize filters to prevent unnecessary re-renders
  const filters: RoomFilters = useMemo(() => ({
    statusFilter,
    floorFilter,
    searchTerm,
  }), [statusFilter, floorFilter, searchTerm]);

  const { rooms, allRooms, stats, floors, isLoading, refetch, updateStatus } = useRooms({
    branchId: branchId || '',
    organizationId: effectiveOrgId || '',
    filters,
    refreshOnReturn: !finishingRooms,
  });

  const actionRoom = allRooms.find(room => room.id === actionRoomId);

  // Each status chip counts the whole branch, not the filtered grid.
  const roomStatusCounts = useMemo(() => {
    const counts: Record<RoomStatus, number> = { available: 0, occupied: 0, cleaning: 0, maintenance: 0, reserved: 0 };
    for (const room of allRooms) counts[getRoomEffectiveStatus(room)] += 1;
    return counts;
  }, [allRooms]);

  // Handlers
  const handleRoomClick = (room: Room) => {
    // Hub presets (Round 236) route the tap directly into the requested flow, then disarm
    // (one-shot): once a room has been consumed, the next tap behaves normally again.
    if (hubMode === 'checkin') {
      setHubMode(null);
      openCheckinModal(room);
      return;
    }
    if (hubMode === 'reservation') {
      setHubMode(null);
      openReservationModal(room);
      return;
    }
    setActionRoomId(room.id);
    setModalType('action');
  };

  // Manually changing the status filter also cancels an armed hub preset: a staff-driven filter
  // change means they are browsing the grid, not following the New Order -> Room preset. The preset
  // effect sets statusFilter directly (not through here), so it does not clear hubMode itself.
  const handleManualStatusFilterChange = (next: RoomStatus | 'all') => {
    setHubMode(null);
    setStatusFilter(next);
  };

  const handleStatusChange = async (roomId: string, newStatus: RoomStatus) => {
    await updateStatus(roomId, newStatus);
  };

  const openCheckinModal = (room?: Room) => {
    setCheckinData({ roomId: room?.id || '' });
    setModalType('checkin');
  };
  const openReservationModal = (room?: Room) => {
    setReservationData({ roomId: room?.id || '' });
    setModalType('reservation');
  };

  // Round 236: apply the hub preset coming from New Order -> Room. A signal bump shows the
  // relevant rooms first (reserved for check-in, available for reservation) and arms hubMode
  // so the next room tap opens the matching flow.
  useEffect(() => {
    if (!hubPresetSignal || !hubPreset) return;
    setHubMode(hubPreset);
    setStatusFilter(hubPreset === 'checkin' ? 'reserved' : 'available');
  }, [hubPresetSignal, hubPreset]);

  const completeCheckoutLocally = async (room: Room): Promise<boolean> => {
    if (hasGuestBilling || getRoomEffectiveStatus(room) === 'occupied') {
      toast.error(t('roomsView.toasts.folioCheckoutOffline', { defaultValue: 'Folio checkout requires an online connection' }));
      return false;
    }

    if (hasReservations) {
      reservationsService.setContext(branchId || '', effectiveOrgId || '');
      const reservation = await reservationsService.getActiveRoomReservation(room.id, clock().date);
      if (reservation?.status === 'seated') {
        await reservationsService.updateStatus(reservation.id, 'completed');
        await refetch();
        return true;
      }
    }
    const updated = await updateStatus(room.id, 'cleaning');
    if (!updated) {
      throw new Error('Failed to update room status to cleaning');
    }

    setModalType('none');
    setActionRoomId(null);
    await refetch();
    toast.success(t('roomsView.toasts.checkoutQueued', { defaultValue: 'Checkout queued for sync' }));
    return true;
  };

  const submitRoomCheckout = async (room: Room): Promise<boolean> => {
    if (room.activeFolio && savedHotelCharges(room.activeFolio.id).length) {
      toast.error(t('hotelMoney.errors.CHARGE_REQUEST_CONFLICT'));
      return false;
    }
    if (!isOnline) {
      return completeCheckoutLocally(room);
    }

    const response = await posApiFetch<RoomCheckoutApiResponse>(
      `/pos/rooms/${encodeURIComponent(room.id)}/checkout`,
      {
        method: 'POST',
        body: JSON.stringify({
          checkOutDate: clock().date,
          resolution: 'close_paid',
        }),
      },
    );

    if (!response.success || response.data?.success === false) {
      const rawError = response.error || response.data?.error || 'Failed to complete checkout';
      const outstanding = parseFolioCheckoutOutstanding(rawError, response.status);
      if (outstanding.outstanding && room.activeFolio) {
        const amount = outstanding.balance ?? room.activeFolio.balance;
        setCheckoutPaymentData({
          room,
          folioId: room.activeFolio.id,
          amount: amount > 0 ? amount.toFixed(2) : '',
          paymentMethod: 'cash',
          reference: '',
          notes: `Checkout payment for room ${room.roomNumber}`,
        });
        setModalType('checkoutPayment');
        return false;
      }

      throw new Error(rawError);
    }

    const body = response.data;
    setModalType('none');
    setActionRoomId(null);
    setCheckoutPaymentData(null);
    await refetch();

    if (body?.housekeepingError) {
      toast.error(t('roomsView.toasts.checkoutHousekeepingFailed', { defaultValue: 'Checkout completed, but housekeeping task creation failed' }));
    }
    if (body?.folioSkippedReason === 'module_revoked') {
      toast(t('roomsView.toasts.folioSkipped', { defaultValue: 'Checkout completed; folio settlement was skipped because guest billing is not available' }));
    }
    toast.success(body?.alreadyConverged
      ? t('roomsView.toasts.checkoutAlreadyCompleted', { defaultValue: 'Checkout already completed' })
      : t('roomsView.toasts.checkoutCompleted', { defaultValue: 'Checkout completed' }));
    return true;
  };

  const handleCheckout = async () => {
    if (!actionRoom) return;

    try {
      if (!branchId || !effectiveOrgId) {
        toast.error(t('roomsView.toasts.missingContext', { defaultValue: 'Missing branch or organization context' }));
        return;
      }

      await submitRoomCheckout(actionRoom);
    } catch (error) {
      console.error('Failed to checkout room:', error);
      toast.error(roomWorkflowError(error, t));
    }
  };

  const handleCheckoutPayment = async () => {
    if (!checkoutPaymentData) return;
    const currency = recordedFolioCurrency(checkoutPaymentData.room.activeFolio?.currency);
    if (!currency) { toast.error(t('guestBilling.errors.currencyUnavailable')); return; }

    const amount = Number(checkoutPaymentData.amount);
    if (!Number.isFinite(amount) || amount <= 0) {
      toast.error(t('roomsView.toasts.invalidPaymentAmount', { defaultValue: 'Enter a valid payment amount' }));
      return;
    }

    setSettlementRequest({ folioId: checkoutPaymentData.folioId, couponId: checkoutPaymentData.couponId, amountCents: Math.round(amount * 100), room: checkoutPaymentData.room });
    setModalType('none');
  };

  const openFolioChargeModal = (room: Room) => {
    if (!room.activeFolio) {
      toast.error(t('roomsView.toasts.noActiveFolio', { defaultValue: 'No active folio is available for this room' }));
      return;
    }
    if (!isOnline) {
      toast.error(t('roomsView.toasts.chargeOffline', { defaultValue: 'Adding a folio charge requires an online connection' }));
      return;
    }

    setFolioChargeData({
      room,
      folioId: room.activeFolio.id,
      chargeType: 'other', clientRequestId: crypto.randomUUID(), vatCategoryCode: '',
      // Hotel simulation #55 (28/11/2026): the English «Room 101 charge» went onto the guest's bill
      // when the cashier kept it. Start empty, as Android does: the cashier names what is charged.
      description: '',
      amount: '',
      quantity: '1',
      notes: '',
    });
    setModalType('charge');
  };

  const handleAddFolioCharge = async () => {
    if (!folioChargeData) return;
    const currency = recordedFolioCurrency(folioChargeData.room.activeFolio?.currency);
    if (!currency) { toast.error(t('guestBilling.errors.currencyUnavailable')); return; }
    if (!canChargeFolio(currency, getStoreCurrency())) { toast.error(t('guestBilling.errors.currencyMismatch')); return; }

    const amount = Number(folioChargeData.amount);
    const quantity = Number(folioChargeData.quantity || '1');
    if (!folioChargeData.description.trim()) {
      toast.error(t('roomsView.toasts.chargeDescriptionRequired', { defaultValue: 'Enter a charge description' }));
      return;
    }
    if (!Number.isFinite(amount) || amount <= 0) {
      toast.error(t('roomsView.toasts.invalidChargeAmount', { defaultValue: 'Enter a valid charge amount' }));
      return;
    }
    if (!folioChargeData.vatCategoryCode) { toast.error(t('hotelMoney.chooseVat')); return; }
    if (!Number.isInteger(quantity) || quantity <= 0) {
      toast.error(t('roomsView.toasts.invalidQuantity', { defaultValue: 'Enter a valid quantity' }));
      return;
    }

    try {
      const response = await postHotelCharge<{ success?: boolean; error?: string }>(
        folioChargeData.folioId,
        {
          chargeType: folioChargeData.chargeType,
          clientRequestId: folioChargeData.clientRequestId, vatCategoryCode: folioChargeData.vatCategoryCode,
          currency,
          description: folioChargeData.description.trim(),
          amount,
          quantity,
          notes: folioChargeData.notes.trim() || undefined,
        },
      );

      if (!response.success || response.data?.success === false) {
        if (/MODULE_REQUIRED/.test(response.error || response.data?.error || response.code || '')) {
          toast.error(t('guestBilling.errors.moduleRequired'));
          return;
        }
        throw new Error(response.error || response.data?.error || 'Failed to post charge');
      }

      toast.success(t('roomsView.toasts.chargeAdded', { defaultValue: 'Charge added' }));
      setModalType('action');
      setFolioChargeData(null);
      await refetch();
    } catch (error) {
      console.error('Failed to add folio charge:', error);
      toast.error(t(`hotelMoney.errors.${hotelErrorCode(error)}`));
    }
  };

  const getStatusLabel = (status: RoomStatus) => {
    return t(`roomsView.status.${status}`, { defaultValue: statusConfig[status].label });
  };

  // Create/check-in/reservation selector options: derive from the full branch room set
  // (allRooms), filtered only by effective availability — NOT from the grid-filtered rooms,
  // so a staff search/status/floor filter on the grid never hides selectable rooms.



  if (!hasRoomsModule) {
    return (
      <div className={`p-6 text-sm ${isDark ? 'text-gray-300' : 'text-gray-600'}`} data-testid="rooms-module-required">
        {t('roomsView.moduleRequired')}
      </div>
    );
  }

  const floorPicker = floors.length > 1 && (
    <WorkspaceSelect
      label={t('roomsView.allFloors', { defaultValue: 'All Floors' })}
      value={String(floorFilter)}
      onChange={(value) => setFloorFilter(value === 'all' ? 'all' : Number(value))}
      options={[
        { value: 'all', label: t('roomsView.allFloors', { defaultValue: 'All Floors' }) },
        ...floors.map((floor) => ({ value: String(floor), label: t('roomsView.floor', { floor, defaultValue: 'Floor {{floor}}' }) })),
      ]}
    />
  );

  return (
    // Founder 31/10: the shared workspace -- title with plain figures, search and refresh on one row,
    // status chips with counts, the app's floor dropdown, floor groups and the same tile as a table.
    <motion.div initial="hidden" animate="show" variants={pageMotionContainer} data-page-part="canvas" className="table-workspace h-full" data-theme={isDark ? 'dark' : 'light'} data-rooms-workspace data-order-grid={embedded ? 'rooms' : undefined}>
      <div className="table-workspace-controls">
        <WorkspaceHeader
          heading={t('dashboard.tabs.rooms', { defaultValue: 'Rooms' })}
          stats={[
            { key: 'available', label: t('roomsView.stats.available', { defaultValue: 'Available' }), value: stats.availableRooms, sub: `/${stats.totalRooms}` },
            { key: 'occupied', label: t('roomsView.stats.occupied', { defaultValue: 'Occupied' }), value: stats.occupiedRooms },
            { key: 'cleaning', label: t('roomsView.stats.cleaning', { defaultValue: 'Cleaning' }), value: stats.cleaningRooms },
            { key: 'occupancy', label: t('roomsView.stats.occupancy', { defaultValue: 'Occupancy' }), value: embedded ? <WorkspaceOccupancy rate={stats.occupancyRate} /> : `${stats.occupancyRate}%` },
          ]}
        >
          <WorkspaceSearch value={searchTerm} onChange={setSearchTerm} placeholder={t('roomsView.searchPlaceholder', { defaultValue: 'Search room or guest...' })} />
          <WorkspaceIconButton label={t('common.refresh', { defaultValue: 'Refresh' })} onClick={() => refetch()}>
            <RefreshCw className={isLoading ? 'animate-spin' : undefined} />
          </WorkspaceIconButton>
          {embedded && floorPicker}
        </WorkspaceHeader>
        <div className="table-workspace-toolbar" data-rooms-filter-bar>
          <WorkspaceChips<RoomStatus | 'all'>
            label={t('dashboard.tabs.rooms', { defaultValue: 'Rooms' })}
            value={statusFilter}
            onChange={handleManualStatusFilterChange}
            items={[
              { key: 'all', label: t('roomsView.all', { defaultValue: 'All' }), count: allRooms.length },
              ...(Object.keys(statusConfig) as RoomStatus[]).map((status) => ({ key: status, label: getStatusLabel(status), count: roomStatusCounts[status] })),
            ]}
          />
          {!embedded && <><span className="table-workspace-spacer" aria-hidden="true" />{floorPicker}</>}
        </div>
      </div>

      {/* Loading State */}
      {isLoading && rooms.length === 0 && (
        <div className="flex flex-1 items-center justify-center" style={{ color: 'var(--table-muted)' }}>
          <RefreshCw className="w-6 h-6 animate-spin mr-2" />
          {t('roomsView.loading', { defaultValue: 'Loading rooms...' })}
        </div>
      )}

      {/* Rooms Grid, one group per floor */}
      {!isLoading && (
        <div className="mt-3 min-h-0 flex-1 overflow-hidden">
          {/* Round 236: when embedded in the Orders hub the native scrollbar stays hidden. */}
          <div ref={roomListRef} className={`table-workspace-scroll ${embedded ? 'scrollbar-hide' : ''}`}>
            <div ref={embedded ? attachWorkspaceListFade : undefined}>
              {floors.map(floor => {
                const floorRooms = rooms.filter(r => r.floor === floor);
                if (floorRooms.length === 0) return null;
                return (
                  <WorkspaceGroup key={floor} heading={t('roomsView.floor', { floor, defaultValue: 'Floor {{floor}}' })} count={floorRooms.length}>
                    <motion.div variants={pageMotionContainer} className="table-workspace-grid">
                      {floorRooms.map(room => (
                        <RoomCard key={room.id} embedded={embedded} room={room} onClick={() => handleRoomClick(room)} />
                      ))}
                    </motion.div>
                  </WorkspaceGroup>
                );
              })}

              {rooms.length === 0 && (
                <div data-order-tab-empty className="text-center py-12" style={{ color: 'var(--table-muted)' }}>
                  <Bed className="w-16 h-16 mx-auto mb-4 opacity-30" />
                  <p className="text-lg font-medium mb-2">{t('roomsView.noRooms', { defaultValue: 'No rooms found' })}</p>
                  <p className="text-sm">{t('roomsView.noRoomsHint', { defaultValue: 'Try adjusting your filters' })}</p>
                </div>
              )}
            </div>
          </div>
        </div>
      )}

      {/* Floating Action Button - offers a check-in/reservation choice when
          reservations are enabled, otherwise opens check-in directly so the
          accessible label always matches what the button actually does.
          Hidden when embedded in the Orders hub, which owns the New Order FAB. */}
      {!embedded && canStartStay && (
        <FloatingActionButton
          onClick={() => setModalType(hasReservations ? 'chooseCreate' : 'checkin')}
          aria-label={
            hasReservations
              ? t('roomsView.newCheckinOrReservation', { defaultValue: 'New Check-in or Reservation' })
              : t('roomsView.newCheckin', { defaultValue: 'New Check-in' })
          }
          className="bottom-20! sm:bottom-6!"
        />
      )}

      {/* Create choice - lets staff pick between a new check-in and a new
          reservation. Rendered through the shared Modal (app-level portal,
          z-[1200], backdrop blur). Only reachable when reservations exist. */}
      {canStartStay && modalType === 'chooseCreate' && hasReservations && (
        <Modal
          title={t('roomsView.newCheckinOrReservation', { defaultValue: 'New Check-in or Reservation' })}
          onClose={() => setModalType('none')}
          isDark={isDark}
        >
          <div className="grid grid-cols-1 gap-3">
            <ActionButton
              icon={<Users className="w-5 h-5" />}
              label={t('roomsView.newCheckin', { defaultValue: 'New Check-in' })}
              color="emerald"
              onClick={() => openCheckinModal()}
            />
            <ActionButton
              icon={<Calendar className="w-5 h-5" />}
              label={t('roomsView.newReservation', { defaultValue: 'New Reservation' })}
              color="amber"
              onClick={() => openReservationModal()}
            />
          </div>
        </Modal>
      )}

      {/* Room Action Modal */}
      {modalType === 'action' && actionRoom && (
        <LiquidGlassModal
          isOpen
          className="pos-service-window room-detail-window"
          title={t('roomsView.roomTitle', { number: actionRoom.roomNumber, defaultValue: 'Room {{number}}' })}
          onClose={() => { setModalType('none'); setActionRoomId(null); }}
          titleAccessory={
            <span className={`room-status-pill ${statusConfig[getRoomEffectiveStatus(actionRoom)].color}`} role="status">
              {getStatusLabel(getRoomEffectiveStatus(actionRoom))}
            </span>
          }
        >
          <div className="room-window-stack">
            <div className="pos-service-group room-detail-overview">
              <div className="room-detail-facts">
                <div className="room-detail-type">
                  <strong>{translateRoomType(t, actionRoom.roomType)}</strong>
                  <span className="liquid-glass-modal-text-muted">
                    <Users size={17} aria-hidden="true" />
                    {t('reservationForm.guestCount', { count: actionRoom.capacity, defaultValue: '{{count}} guests' })}
                  </span>
                </div>
                {actionRoom.ratePerNight != null && (
                  <div className="room-detail-rate">
                    <span className="liquid-glass-modal-text-muted">{t('roomsView.fields.ratePerNight', { defaultValue: 'Rate/Night' })}</span>
                    <strong>{formatMoney(actionRoom.ratePerNight)}</strong>
                  </div>
                )}
              </div>
              <AnimatePresence initial={false}>
                {getRoomGuestName(actionRoom) && (
                  <motion.div key="room-guest" {...revealMotion}>
                    <div className="room-detail-line">
                      <span className="liquid-glass-modal-text-muted">{t('roomsView.fields.guest', { defaultValue: 'Guest' })}</span>
                      <strong>{getRoomGuestName(actionRoom)}</strong>
                    </div>
                  </motion.div>
                )}
                {actionRoom.activeFolio && (
                  <motion.div key="room-folio" {...revealMotion}>
                    <div className="room-detail-line">
                      <span className="liquid-glass-modal-text-muted">{t('roomsView.fields.folioBalance', { defaultValue: 'Folio Balance' })}</span>
                      <strong>{formatMoney(actionRoom.activeFolio.balanceCents / 100, actionRoom.activeFolio.currency ?? null)}</strong>
                    </div>
                  </motion.div>
                )}
              </AnimatePresence>

              <div className="room-detail-actions">
                {canStartStay && getRoomEffectiveStatus(actionRoom) === 'available' && (
                  <>
                    <RoomAction icon={Users} label={t('roomsView.actions.checkin', { defaultValue: 'Check-in' })} primary onClick={() => openCheckinModal(actionRoom)} />
                    {hasReservations && (
                      <RoomAction icon={Calendar} label={t('roomsView.actions.reserve', { defaultValue: 'Reserve' })} onClick={() => openReservationModal(actionRoom)} />
                    )}
                  </>
                )}
                {getRoomEffectiveStatus(actionRoom) === 'occupied' && (
                  <>
                    <RoomAction icon={ReceiptText} label={t('roomsView.actions.checkout', { defaultValue: 'Checkout' })} primary onClick={handleCheckout} />
                    {actionRoom.activeFolio &&
                      <SavedChargeRetry folioId={actionRoom.activeFolio.id} refresh={refetch} />}
                    {canAddCharge && actionRoom.activeFolio && (
                      <RoomAction icon={Banknote} label={t('roomsView.actions.addCharge', { defaultValue: 'Add Charge' })} onClick={() => openFolioChargeModal(actionRoom)} />
                    )}
                  </>
                )}
                {canStartStay && getRoomEffectiveStatus(actionRoom) === 'reserved' && (
                  <RoomAction icon={Users} label={t('roomsView.actions.checkin', { defaultValue: 'Check-in' })} primary onClick={() => openCheckinModal(actionRoom)} />
                )}
              </div>
            </div>

            {!finishingRooms && <fieldset className="room-status-picker">
              <legend>{t('roomsView.changeStatus', { defaultValue: 'Change Status' })}</legend>
              <div className="room-status-track">
                {(Object.keys(statusConfig) as RoomStatus[]).map(status => {
                  const Icon = status === 'available' ? Bed : statusConfig[status].icon;
                  return (
                    <button
                      key={status}
                      type="button"
                      data-depth="off"
                      onClick={() => handleStatusChange(actionRoom.id, status)}
                      disabled={getRoomEffectiveStatus(actionRoom) === status}
                      aria-pressed={getRoomEffectiveStatus(actionRoom) === status}
                      className="room-status-segment"
                    >
                      <Icon size={19} aria-hidden="true" />
                      {getStatusLabel(status)}
                    </button>
                  );
                })}
              </div>
            </fieldset>}
          </div>
        </LiquidGlassModal>
      )}

      {settlementRequest && <HotelSettlementModal couponId={settlementRequest.couponId} folioId={settlementRequest.folioId} amountCents={settlementRequest.amountCents}
        onClose={() => { setSettlementRequest(null); void refetch(); }} onCollected={async () => {
          const room = settlementRequest.room; setSettlementRequest(null);
          try {
            await getBridge().sync.force();
            await submitRoomCheckout(room);
          } catch (error) { toast.error(roomWorkflowError(error, t)); await refetch(); }
        }} />}
      {modalType === 'checkoutPayment' && checkoutPaymentData && (
        <Modal
          title={t('roomsView.settleRoomTitle', { number: checkoutPaymentData.room.roomNumber, defaultValue: 'Settle Room {{number}}' })}
          onClose={() => setModalType('action')}
          isDark={isDark}
        >
          <div className="space-y-3">
            <div className="pos-glass-form-card">
              <div className="flex items-center justify-between">
                <span className={`text-sm liquid-glass-modal-text-muted`}>{t('roomsView.outstandingBalance', { defaultValue: 'Outstanding Balance' })}</span>
                <span className={`text-2xl font-bold liquid-glass-modal-text`}>
                  {formatMoney(Number(checkoutPaymentData.amount || 0), checkoutPaymentData.room.activeFolio?.currency ?? null)}
                </span>
              </div>
            </div>

            <InputField
              icon={<Banknote className="w-4 h-4" />}
              label={t('roomsView.paymentAmount', { defaultValue: 'Payment Amount' })}
              money
              value={checkoutPaymentData.amount}
              onChange={(value) => setCheckoutPaymentData(prev => prev ? { ...prev, amount: value } : prev)}
              isDark={isDark}
              required
            />
            <HotelCouponField amount={Number(checkoutPaymentData.amount)} branchId={branchId}
              onChange={couponId => setCheckoutPaymentData(prev => prev && { ...prev, couponId })} />

            <div className="flex gap-3 px-6 pb-5 pt-2">
              <button
                onClick={() => setModalType('action')}
                className="liquid-glass-modal-button min-h-11 flex-1 py-3 font-medium"
              >
                {t('common.actions.cancel', { defaultValue: 'Cancel' })}
              </button>
              <button
                onClick={handleCheckoutPayment}
                className="pos-raised pos-raised--yellow flex-1 py-3 rounded-xl font-medium bg-(--pos-s-yellow) text-black active:bg-yellow-500"
              >
                {t('roomsView.postPaymentCheckout', { defaultValue: 'Post Payment & Checkout' })}
              </button>
            </div>
          </div>
        </Modal>
      )}

      {canAddCharge && modalType === 'charge' && folioChargeData && (
        <Modal
          title={t('roomsView.addChargeTitle', { number: folioChargeData.room.roomNumber, defaultValue: 'Add Charge - Room {{number}}' })}
          onClose={() => setModalType('action')}
          isDark={isDark}
          size="lg"
        >
          <div className="space-y-3">
            <div className="pos-glass-form-card">
              <label className={`block text-sm font-semibold mb-1.5 liquid-glass-modal-text-muted`}>
                {t('roomsView.chargeType', { defaultValue: 'Charge Type' })}
              </label>
              <div className="grid grid-cols-3 gap-2">
                {(['other', 'room', 'food', 'beverage', 'service', 'tax'] as FolioChargeType[]).map(type => (
                  <button
                    key={type}
                    onClick={() => setFolioChargeData(prev => prev ? { ...prev, chargeType: type } : prev)}
                    className={`min-h-11 py-2.5 px-3 rounded-xl text-sm font-medium capitalize transition-all ${
                      folioChargeData.chargeType === type
                        ? 'bg-(--pos-s-sel-bg) text-(--pos-s-sel-fg) border-(--pos-s-sel-bg)'
                        : 'pos-glass-field'
                    }`}
                  >
                    {t(`roomsView.chargeTypes.${type}`, { defaultValue: type })}
                  </button>
                ))}
              </div>
            </div>

            <div className="pos-glass-form-card space-y-3">
              <HotelVatField value={folioChargeData.vatCategoryCode} onChange={vatCategoryCode => setFolioChargeData(prev => prev ? { ...prev, vatCategoryCode } : prev)} />
              <InputField
                icon={<ReceiptText className="w-4 h-4" />}
                label={t('roomsView.description', { defaultValue: 'Description' })}
                value={folioChargeData.description}
                onChange={(value) => setFolioChargeData(prev => prev ? { ...prev, description: value } : prev)}
                isDark={isDark}
                required
              />
            </div>

            <div className="pos-glass-form-card grid grid-cols-1 sm:grid-cols-2 gap-3">
              <InputField
                icon={<Banknote className="w-4 h-4" />}
                label={t('roomsView.amount', { defaultValue: 'Amount' })}
                money
                value={folioChargeData.amount}
                onChange={(value) => setFolioChargeData(prev => prev ? { ...prev, amount: value } : prev)}
                isDark={isDark}
                required
              />
              <InputField
                icon={<Hash className="w-4 h-4" />}
                label={t('roomsView.quantity', { defaultValue: 'Quantity' })}
                type="number"
                value={folioChargeData.quantity}
                onChange={(value) => setFolioChargeData(prev => prev ? { ...prev, quantity: value } : prev)}
                isDark={isDark}
                required
              />
            </div>

            <div className="pos-glass-form-card">
              <label className={`block text-sm font-semibold mb-1.5 liquid-glass-modal-text-muted`}>
                {t('roomsView.notes', { defaultValue: 'Notes' })}
              </label>
              <textarea
                value={folioChargeData.notes}
                onChange={(event) => setFolioChargeData(prev => prev ? { ...prev, notes: event.target.value } : prev)}
                rows={3}
                className={`liquid-glass-modal-input pos-glass-field min-h-11 w-full px-3 py-2.5 text-sm resize-none`}
              />
            </div>

            <div className="flex gap-3 px-6 pb-5 pt-2">
              <button
                onClick={() => setModalType('action')}
                className="liquid-glass-modal-button min-h-11 flex-1 py-3 font-medium"
              >
                {t('common.actions.cancel', { defaultValue: 'Cancel' })}
              </button>
              <button
                onClick={handleAddFolioCharge}
                className="pos-raised pos-raised--yellow flex-1 py-3 rounded-xl font-medium bg-(--pos-s-yellow) text-black active:bg-yellow-500"
              >
                {t('roomsView.actions.addCharge', { defaultValue: 'Add Charge' })}
              </button>
            </div>
          </div>
        </Modal>
      )}

      {canStartStay && (modalType === 'checkin' || modalType === 'reservation') && (() => {
        const selected = allRooms.find((item) => item.id === (modalType === 'checkin' ? checkinData.roomId : reservationData.roomId));
        const close = () => { setModalType('none'); setActionRoomId(null); };
        const props = { branchId: branchId || '', organizationId: effectiveOrgId || '', updateRoomStatus: updateStatus, refetchRooms: refetch, onClose: close, onCompleted: close };
        return selected
          ? modalType === 'checkin' ? <RoomCheckinModal key={selected.id} room={selected} {...props} /> : <RoomReservationModal key={selected.id} room={selected} {...props} />
          : <RoomStaySelectorModal isOpen variant={modalType} rooms={allRooms} onClose={close} onSelectRoom={(selectedRoom) => modalType === 'checkin' ? openCheckinModal(selectedRoom) : openReservationModal(selectedRoom)} />;
      })()}

    </motion.div>
  );
});

RoomsView.displayName = 'RoomsView';
export default RoomsView;


// Helper Components
// Founder 31/10: the same tile as a table -- a double bed with sparkles glowing in the status colour,
// the number, the room type and the status word on every room (it used to show only when it differed
// from the stored status). A guest and an open folio add their line underneath.
const RoomCard: React.FC<{ room: Room; embedded: boolean; onClick: () => void }> = ({ room, embedded, onClick }) => {
  const { t } = useTranslation();
  const effectiveStatus = getRoomEffectiveStatus(room);
  const statusLabel = t(`roomsView.status.${effectiveStatus}`, { defaultValue: statusConfig[effectiveStatus].label });
  const guestName = getRoomGuestName(room);
  return (
    <motion.button
      variants={pageMotionItem}
      type="button"
      onClick={onClick}
      className={embedded ? "table-workspace-card" : "table-workspace-card pos-glass-tap-card bg-[var(--modal-glass-card)]! border-[var(--modal-glass-card-border)]! rounded-[20px]! shadow-[var(--pos-s-depth-card)]! active:shadow-[var(--pos-s-depth-press)]!"}
      data-status={effectiveStatus}
      data-room-id={room.id}
      aria-label={`${room.roomNumber} · ${statusLabel}`}
    >
      <span className="table-workspace-tile">
        <RoomBedIcon />
        <span className="table-workspace-tile-info">
          <strong className="table-workspace-number">{room.roomNumber}</strong>
          <span className="table-workspace-meta">{translateRoomType(t, room.roomType)}</span>
          <span className="table-workspace-status"><i aria-hidden="true" />{statusLabel}</span>
        </span>
      </span>
      {(guestName || room.activeFolio) && (
        <span className="table-workspace-check">
          <span className="table-workspace-check-meta">
            {guestName && <span><Users aria-hidden="true" />{guestName}</span>}
            {room.activeFolio && (
              <span><Banknote aria-hidden="true" />{formatMoney(room.activeFolio.balanceCents / 100, room.activeFolio.currency ?? null)}</span>
            )}
          </span>
        </span>
      )}
    </motion.button>
  );
};


const Modal: React.FC<{
  title: string;
  onClose: () => void;
  isDark: boolean;
  size?: 'sm' | 'md' | 'lg';
  children: React.ReactNode;
}> = ({ title, onClose, isDark, size = 'md', children }) => {
  const sizeClasses = {
    sm: 'max-w-sm',
    md: 'max-w-md',
    lg: 'max-w-lg',
  };

  const dialogRef = useRef<HTMLDivElement>(null);
  const titleId = useId();

  // Escape closes the topmost RoomsView modal, matching the fixed table modals.
  // The Modal is only mounted while open, so no isOpen gate is needed. Only the
  // frontmost [role="dialog"] responds, so a child dialog above this one closes
  // first. Routes through onClose (which only closes) and never triggers a room
  // action/check-in/checkout - those live on buttons inside the modal body.
  useEffect(() => {
    const handleEscape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') {
        return;
      }
      const dialogs = Array.from(document.querySelectorAll('[role="dialog"]'));
      if (dialogs.length > 0 && dialogs[dialogs.length - 1] !== dialogRef.current) {
        return;
      }
      event.preventDefault();
      onClose();
    };
    document.addEventListener('keydown', handleEscape);
    return () => document.removeEventListener('keydown', handleEscape);
  }, [onClose]);

  return renderModalPortal(
    <div className="fixed inset-0 z-1200 flex items-center justify-center p-4">
      {/* Founder 01/11 («φτιάξε και αυτό που δεν είναι γυαλί»): the shared glass backdrop and shell, like every
          window; the header has no fill or blur of its own (a nested blur read as a white band), and only the
          body scrolls. */}
      <div className="liquid-glass-modal-backdrop absolute inset-0" onClick={onClose} />
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        className={`liquid-glass-modal-shell relative flex w-full ${sizeClasses[size]} max-h-[90vh] flex-col overflow-hidden text-(--pos-s-fg)`}
      >
        <div className="flex shrink-0 items-center justify-between p-4">
          <h2 id={titleId} className="text-lg font-bold text-(--pos-s-fg)">{title}</h2>
          <button
            onClick={onClose}
            className="liquid-glass-modal-close"
          >
            <X className="h-5 w-5" aria-hidden="true" />
          </button>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto p-4 scrollbar-hide">{children}</div>
      </div>
    </div>
  );
};

const RoomAction: React.FC<{
  icon: typeof Bed;
  label: string;
  primary?: boolean;
  onClick: () => void;
}> = ({ icon: Icon, label, primary, onClick }) => (
  <button
    type="button"
    onClick={onClick}
    className={primary ? 'pos-service-action pos-service-primary' : 'pos-service-action'}
  >
    <Icon size={19} aria-hidden="true" />
    {label}
  </button>
);

const ActionButton: React.FC<{
  icon: React.ReactNode;
  label: string;
  color: string;
  onClick: () => void;
  className?: string;
}> = ({ icon, label, color, onClick, className }) => {
  const colorClasses: Record<string, string> = {
    emerald: 'liquid-glass-modal-text',
    amber: 'liquid-glass-modal-text',
  };
  
  return (
    <button
      onClick={onClick}
      className={`pos-glass-tap-card flex min-h-11 items-center justify-center gap-2 py-3 px-4 font-medium ${colorClasses[color]} ${className || ''}`}
    >
      {icon}
      <span>{label}</span>
    </button>
  );
};

const InputField: React.FC<{
  icon: React.ReactNode;
  label: string;
  value: string;
  onChange: (v: string) => void;
  isDark: boolean;
  type?: string;
  /** Money field: digit entry in cents, the value kept as a plain decimal string. */
  money?: boolean;
  required?: boolean;
}> = ({ icon, label, value, onChange, isDark, type = 'text', money = false, required }) => {
  const fieldClassName = 'liquid-glass-modal-input pos-glass-field min-h-11 w-full pl-9 pr-3 py-2.5 text-sm';
  return (
    <div>
      <label className={`block text-sm font-semibold mb-1.5 liquid-glass-modal-text-muted`}>
        {label} {required && <span className="text-red-500">*</span>}
      </label>
      <div className="relative">
        <span className={`absolute left-3 top-1/2 -translate-y-1/2 liquid-glass-modal-text-muted`}>
          {icon}
        </span>
        {money ? (
          <CentsMoneyInput aria-label={label} value={value} onValueChange={onChange} className={fieldClassName} />
        ) : (
          <input
            type={type}
            value={value}
            onChange={(e) => onChange(e.target.value)}
            className={fieldClassName}
          />
        )}
      </div>
    </div>
  );
};
